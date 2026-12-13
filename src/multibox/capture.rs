//! Live macOS previews only. Demo mode supplies its own synthetic textures.
//! The render loop polls for metadata and consumes at most one frame per client.

#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_core_graphics::CGPreflightScreenCaptureAccess;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{kCVPixelFormatType_32BGRA, CVPixelBufferGetIOSurface};
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_io_surface::IOSurfaceRef;
use objc2_screen_capture_kit::{
    SCContentFilter, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamErrorCode, SCStreamErrorDomain, SCStreamFrameInfoStatus,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};

use super::{TccStatus, WindowInfo};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

/// Neither check prompts the user or requests additional access.
pub fn preflight() -> TccStatus {
    if cfg!(test) {
        return TccStatus::Unavailable;
    }
    // SAFETY: AXIsProcessTrusted takes no arguments and returns a Darwin Boolean.
    preflight_status(CGPreflightScreenCaptureAccess(), unsafe {
        AXIsProcessTrusted() != 0
    })
}

fn preflight_status(screen: bool, accessibility: bool) -> TccStatus {
    if !screen {
        TccStatus::ScreenRecordingDenied
    } else if !accessibility {
        TccStatus::AccessibilityDenied
    } else {
        TccStatus::Granted
    }
}

fn failure(error: &NSError) -> TccStatus {
    // SAFETY: ScreenCaptureKit exports this immutable error domain on macOS 12.3+.
    if &*error.domain() == unsafe { SCStreamErrorDomain }
        && matches!(
            SCStreamErrorCode(error.code()),
            SCStreamErrorCode::UserDeclined | SCStreamErrorCode::UserStopped
        )
    {
        TccStatus::ScreenRecordingDenied
    } else {
        TccStatus::Unavailable
    }
}

fn client(bundle: &str, app: &str, visible: bool, layer: isize) -> bool {
    visible
        && layer == 0
        && (bundle.eq_ignore_ascii_case("com.ccpgames.eveonline")
            || app.eq_ignore_ascii_case("exefile"))
}

fn pilot(title: &str) -> Option<&str> {
    let name = title.strip_prefix("EVE - ")?;
    (!name.chars().any(char::is_control) && !name.trim().is_empty()).then(|| name.trim())
}

fn dimensions(width: u32, w: f64, h: f64) -> Option<(usize, usize)> {
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    // Reject unreasonable metadata instead of allocating an unbounded surface.
    let height = (width as f64 * h / w).round() as usize;
    ((1..=4096).contains(&width) && (1..=4096).contains(&height))
        .then_some((width as usize, height))
}

fn rate(fps: u32) -> i32 {
    super::sck_metal::frame_rate(fps) as i32
}

/// Retain the sample itself until the renderer's last command has finished.
/// A reference to the surface alone doesn't prevent reuse of the sample buffer.
pub struct Frame {
    _sample: CFRetained<CMSampleBuffer>,
    surface: CFRetained<IOSurfaceRef>,
}

// SAFETY: Only complete, immutable screen samples enter this lease. No code
// accesses the sample after publication except for its thread-safe CFRelease.
// IOSurface supports cross-thread sharing, and the producer cannot recycle
// its backing buffer while the retained sample is still in use.
unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}

impl Frame {
    pub fn surface(&self) -> &IOSurfaceRef {
        &self.surface
    }

    fn from_sample(sample: &CMSampleBuffer) -> Option<Self> {
        // SAFETY: Called only for a complete ScreenCaptureKit screen sample,
        // whose image buffer is a CVPixelBuffer. No pixel memory is mapped.
        if !unsafe { sample.data_is_ready() } {
            return None;
        }
        let image = unsafe { sample.image_buffer()? };
        let surface = CVPixelBufferGetIOSurface(Some(&image))?;
        if surface.pixel_format() != kCVPixelFormatType_32BGRA
            || surface.plane_count() != 0
            || surface.width() == 0
            || surface.height() == 0
        {
            return None;
        }
        Some(Self {
            _sample: sample.retain(),
            surface,
        })
    }
}

fn frame_status(sample: &CMSampleBuffer) -> Option<SCFrameStatus> {
    // SAFETY: Core Media supplies an array of per-sample dictionaries. The
    // ScreenCaptureKit status key is an NSString bridged to CFString. Check
    // the value's dynamic type before treating it as a frame status.
    unsafe {
        if !sample.is_valid() {
            return None;
        }
        let attachments = sample.sample_attachments_array(false)?;
        let info = attachments
            .cast_unchecked::<CFDictionary<CFString, CFType>>()
            .get(0)?;
        let raw = info.get(SCStreamFrameInfoStatus.as_ref())?;
        raw.downcast_ref::<CFNumber>()?
            .as_isize()
            .map(SCFrameStatus)
    }
}

/// One mailbox per stream, never shared with a replacement stream. Closing
/// it drops the queued sample and rejects even an already-dispatched callback.
struct Mailbox<T> {
    latest: Option<T>,
    started: bool,
    closed: Option<TccStatus>,
}

impl<T> Mailbox<T> {
    fn new() -> Self {
        Self {
            latest: None,
            started: false,
            closed: None,
        }
    }

    fn close(&mut self, reason: TccStatus) {
        // A stopped sample may arrive before the delegate reports "Stop
        // Sharing". Never hide that explicit decision behind a generic error.
        if self.closed.is_none() || reason == TccStatus::ScreenRecordingDenied {
            self.closed = Some(reason);
        }
        self.latest = None;
    }

    /// If shutdown won the race with start, the completion callback owns stop.
    fn did_start(&mut self) -> bool {
        self.started = self.closed.is_none();
        !self.started
    }

    fn publish(&mut self, status: Option<SCFrameStatus>, frame: impl FnOnce() -> Option<T>) {
        if self.closed.is_some() {
            return;
        }
        match status {
            Some(SCFrameStatus::Idle | SCFrameStatus::Started) => {}
            Some(SCFrameStatus::Complete) => {
                self.latest = frame();
                if self.latest.is_none() {
                    self.close(TccStatus::Unavailable);
                }
            }
            _ => self.close(TccStatus::Unavailable),
        }
    }
}

define_class!(
    // SAFETY: NSObject has no additional subclass requirements. Both
    // protocols can call from other queues, so all state is synchronized.
    #[unsafe(super = NSObject)]
    #[name = "VardisMultiboxCaptureOutput"]
    #[ivars = Mutex<Mailbox<Frame>>]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn on_sample(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen {
                self.mailbox().publish(frame_status(sample), || Frame::from_sample(sample));
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            self.mailbox().close(failure(error));
        }
    }
);

impl Output {
    fn mailbox(&self) -> MutexGuard<'_, Mailbox<Frame>> {
        self.ivars()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

struct Candidate {
    info: WindowInfo,
    window: Retained<SCWindow>,
    w: f64,
    h: f64,
}

// SAFETY: SCWindow is a retained, read-only snapshot (not an NSWindow).
// It moves once from the discovery callback to the polling thread and is
// used there only to construct a desktop-independent content filter.
unsafe impl Send for Candidate {}

impl Candidate {
    fn new(window: Retained<SCWindow>) -> Option<Self> {
        // SAFETY: The framework owns these immutable metadata properties.
        // Ignore other applications before copying any window title.
        unsafe {
            let app = window.owningApplication()?;
            if !client(
                &app.bundleIdentifier().to_string(),
                &app.applicationName().to_string(),
                window.isOnScreen(),
                window.windowLayer(),
            ) {
                return None;
            }
            let title = window.title()?.to_string();
            pilot(&title)?;
            let pid = u32::try_from(app.processID()).ok()?;
            let window_id = window.windowID();
            if pid == 0 || window_id == 0 {
                return None;
            }
            let size = window.frame().size;
            Some(Self {
                info: WindowInfo {
                    pid,
                    window_id,
                    title,
                },
                window,
                w: size.width,
                h: size.height,
            })
        }
    }
}

type Discovery = mpsc::Receiver<Result<Vec<Candidate>, TccStatus>>;

fn discover() -> Discovery {
    let (tx, rx) = mpsc::sync_channel(1);
    let callback = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: The completion callback lends nullable objects for this
            // invocation. Only retained EVE windows cross the channel.
            let result = unsafe {
                if let Some(error) = error.as_ref() {
                    Err(failure(error))
                } else if let Some(content) = content.as_ref() {
                    let windows = content.windows();
                    let mut found: Vec<_> = (0..windows.count())
                        .filter_map(|i| Candidate::new(windows.objectAtIndex(i)))
                        .collect();
                    found.sort_by_key(|c| (c.info.pid, c.info.window_id));
                    found.dedup_by_key(|c| c.info.pid);
                    Ok(found)
                } else {
                    Err(TccStatus::Unavailable)
                }
            };
            let _ = tx.try_send(result);
        },
    );
    // SAFETY: ScreenCaptureKit copies the escaping block. No desktop windows
    // or minimized windows are requested. A dropped receiver discards late results.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &callback,
        );
    }
    rx
}

#[derive(PartialEq)]
struct Settings {
    width: usize,
    height: usize,
    fps: i32,
}

struct Stream {
    info: WindowInfo,
    settings: Settings,
    stream: Retained<SCStream>,
    output: Retained<Output>,
}

impl Stream {
    fn start(client: &Candidate, settings: Settings) -> Result<Self, TccStatus> {
        let this = Output::alloc().set_ivars(Mutex::new(Mailbox::new()));
        // SAFETY: NSObject's designated initializer, after initializing ivars.
        let output: Retained<Output> = unsafe { msg_send![super(this), init] };
        let queue = DispatchQueue::new("Vardis.multibox.frames", DispatchQueueAttr::SERIAL);
        // SAFETY: These selectors are available on macOS 13. One independent
        // window and the default full source region are the only input. The
        // output stays alive for the asynchronous start, callbacks and stop.
        let stream = unsafe {
            let filter = SCContentFilter::initWithDesktopIndependentWindow(
                SCContentFilter::alloc(),
                &client.window,
            );
            let config = SCStreamConfiguration::new();
            config.setWidth(settings.width);
            config.setHeight(settings.height);
            config.setScalesToFit(true);
            config.setMinimumFrameInterval(CMTime::new(1, settings.fps));
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setCapturesAudio(false);
            config.setShowsCursor(false);
            // Two renderer leases, one pending frame, and producer headroom.
            config.setQueueDepth(5);
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(ProtocolObject::from_ref(&*output)),
            );
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| failure(&e))?;
            stream
        };
        let pending = stream.clone();
        let sink = output.clone();
        let started = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: The completion handler lends its optional error.
            if let Some(error) = unsafe { error.as_ref() } {
                sink.mailbox().close(failure(error));
            } else if sink.mailbox().did_start() {
                stop(&pending, &sink);
            }
        });
        tracing::debug!("[UI] Starting full-window multibox preview");
        // SAFETY: ScreenCaptureKit copies the escaping completion block.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        Ok(Self {
            info: client.info.clone(),
            settings,
            stream,
            output,
        })
    }
}

fn stop(stream: &Retained<SCStream>, output: &Retained<Output>) {
    let lease = (stream.clone(), output.clone());
    let stopped = RcBlock::new(move |error: *mut NSError| {
        let _keep_alive = &lease;
        tracing::debug!(
            success = error.is_null(),
            "[UI] Multibox preview stop completed"
        );
    });
    // SAFETY: Keep stream and delegate alive through the last asynchronous
    // callback. The mailbox was closed before requesting stop.
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&stopped)) };
}

impl Drop for Stream {
    fn drop(&mut self) {
        let mut mailbox = self.output.mailbox();
        mailbox.close(TccStatus::Unavailable);
        let started = mailbox.started;
        drop(mailbox);
        if started {
            stop(&self.stream, &self.output);
        }
    }
}

const DISCOVERY_INTERVAL: Duration = Duration::from_millis(500);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct Captures {
    clients: Vec<Candidate>,
    streams: HashMap<u32, Stream>,
    pending: Option<Discovery>,
    requested: Option<Instant>,
    failed: Option<TccStatus>,
}

impl Captures {
    /// Call once per preview frame, only while live previews are enabled.
    /// The predicate receives a bare pilot name. Metadata includes disabled
    /// pilots so their text-only tiles remain available.
    pub fn poll(
        &mut self,
        fps: u32,
        width: u32,
        enabled: impl Fn(&str) -> bool,
    ) -> (TccStatus, Vec<WindowInfo>) {
        let status = preflight();
        if status != TccStatus::Granted {
            *self = Self::default();
            return (status, Vec::new());
        }
        // Respect an explicit "Stop Sharing" even if preflight stays granted.
        // Re-enabling the strip creates a new Captures instance.
        if self.failed == Some(TccStatus::ScreenRecordingDenied) {
            return (TccStatus::ScreenRecordingDenied, Vec::new());
        }
        if let Err(status) = self.refresh(fps, width, enabled) {
            if self.failed != Some(status) {
                tracing::debug!(?status, "[UI] Multibox preview unavailable");
            }
            self.clients.clear();
            self.streams.clear();
            self.failed = Some(status);
            return (status, Vec::new());
        }
        let windows = self.clients.iter().map(|c| c.info.clone()).collect();
        (self.failed.unwrap_or(TccStatus::Granted), windows)
    }

    fn refresh(
        &mut self,
        fps: u32,
        width: u32,
        enabled: impl Fn(&str) -> bool,
    ) -> Result<(), TccStatus> {
        let failure = self
            .streams
            .values()
            .filter_map(|stream| stream.output.mailbox().closed)
            .max_by_key(|status| *status == TccStatus::ScreenRecordingDenied);
        if let Some(error) = failure {
            // An older discovery must not restart the closed stream.
            self.pending = None;
            return Err(error);
        }

        let elapsed = self.requested.map(|t| t.elapsed()).unwrap_or(Duration::MAX);
        self.receive_discovery(elapsed)?;
        // Stop on the next tick when a process exits, independently of
        // the (slower) asynchronous shareable-window enumeration.
        self.clients
            .retain(|client| super::native::running(client.info.pid));
        self.streams
            .retain(|pid, _| self.clients.iter().any(|c| c.info.pid == *pid));
        if self.pending.is_none() && elapsed >= DISCOVERY_INTERVAL {
            self.requested = Some(Instant::now());
            self.pending = Some(discover());
        }

        for client in &self.clients {
            let pid = client.info.pid;
            let size = dimensions(width, client.w, client.h)
                .filter(|_| pilot(&client.info.title).is_some_and(&enabled));
            let Some((width, height)) = size else {
                self.streams.remove(&pid);
                continue;
            };
            let settings = Settings {
                width,
                height,
                fps: rate(fps),
            };
            if self
                .streams
                .get(&pid)
                .is_some_and(|s| s.settings == settings)
            {
                continue;
            }
            self.streams.remove(&pid);
            self.streams.insert(pid, Stream::start(client, settings)?);
        }
        Ok(())
    }

    fn receive_discovery(&mut self, elapsed: Duration) -> Result<(), TccStatus> {
        let Some(pending) = &self.pending else {
            return Ok(());
        };
        let result = pending.try_recv();
        // A hung request stays outstanding, preventing overlapping scans.
        // Suppress stale previews and discard even a successful late result.
        if !matches!(result, Err(mpsc::TryRecvError::Empty)) {
            self.pending = None;
        }
        let clients = match result {
            Ok(Err(error)) => return Err(error),
            _ if elapsed >= DISCOVERY_TIMEOUT => return Err(TccStatus::Unavailable),
            Err(mpsc::TryRecvError::Disconnected) => return Err(TccStatus::Unavailable),
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Ok(Ok(clients)) => clients,
        };
        // A PID alone cannot identify a replacement window.
        self.streams
            .retain(|_, stream| clients.iter().any(|client| client.info == stream.info));
        self.clients = clients;
        self.failed = None;
        Ok(())
    }

    pub fn take_frame(&mut self, pid: u32) -> Option<Frame> {
        self.streams.get(&pid)?.output.mailbox().latest.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multibox_eula_discovery_rejects_stale_and_denied_snapshots() {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut captures = Captures {
            pending: Some(rx),
            ..Captures::default()
        };
        assert_eq!(captures.receive_discovery(Duration::ZERO), Ok(()));
        assert_eq!(
            captures.receive_discovery(DISCOVERY_TIMEOUT),
            Err(TccStatus::Unavailable)
        );
        assert!(captures.pending.is_some());
        tx.try_send(Ok(Vec::new())).unwrap();
        assert_eq!(
            captures.receive_discovery(DISCOVERY_TIMEOUT),
            Err(TccStatus::Unavailable)
        );
        assert!(captures.pending.is_none());
        let (tx, rx) = mpsc::sync_channel(1);
        captures.pending = Some(rx);
        tx.try_send(Err(TccStatus::ScreenRecordingDenied)).unwrap();
        assert_eq!(
            captures.receive_discovery(Duration::ZERO),
            Err(TccStatus::ScreenRecordingDenied)
        );
        assert!(captures.pending.is_none());
    }

    #[test]
    fn multibox_eula_latest_complete_screen_frame_only() {
        let mut slot = Mailbox::new();
        slot.publish(Some(SCFrameStatus::Started), || panic!());
        slot.publish(Some(SCFrameStatus::Complete), || Some(1));
        slot.publish(Some(SCFrameStatus::Complete), || Some(2));
        slot.publish(Some(SCFrameStatus::Idle), || panic!());
        assert_eq!(slot.latest.take(), Some(2));
        assert!(slot.latest.is_none());
        slot.publish(Some(SCFrameStatus::Complete), || None);
        assert_eq!(slot.closed, Some(TccStatus::Unavailable));
        fn renderer_lease<T: Send + Sync>() {}
        renderer_lease::<Frame>();
    }

    #[test]
    fn multibox_eula_shutdown_during_start_or_after_frame_rejects_late_samples() {
        let mut cancelled = Mailbox::<()>::new();
        cancelled.close(TccStatus::AccessibilityDenied);
        assert!(cancelled.did_start());
        assert!(!cancelled.started);
        cancelled.publish(Some(SCFrameStatus::Complete), || panic!());
        for status in [
            None,
            Some(SCFrameStatus::Blank),
            Some(SCFrameStatus::Suspended),
            Some(SCFrameStatus::Stopped),
        ] {
            let mut slot = Mailbox::new();
            assert!(!slot.did_start());
            slot.publish(Some(SCFrameStatus::Complete), || Some(1));
            slot.publish(status, || panic!());
            assert!(slot.latest.is_none());
            assert_eq!(slot.closed, Some(TccStatus::Unavailable));
            slot.publish(Some(SCFrameStatus::Complete), || panic!());
            slot.close(TccStatus::ScreenRecordingDenied);
            slot.close(TccStatus::Unavailable);
            assert_eq!(slot.closed, Some(TccStatus::ScreenRecordingDenied));
        }
    }

    #[test]
    fn multibox_eula_capture_requires_both_permissions() {
        assert_eq!(preflight_status(true, true), TccStatus::Granted);
        assert_eq!(
            preflight_status(false, true),
            TccStatus::ScreenRecordingDenied
        );
        assert_eq!(
            preflight_status(false, false),
            TccStatus::ScreenRecordingDenied
        );
        assert_eq!(
            preflight_status(true, false),
            TccStatus::AccessibilityDenied
        );
    }

    #[test]
    fn multibox_eula_only_visible_eve_clients_with_pilot_titles() {
        let id = "com.ccpgames.eveonline";
        assert!(client(id, "EVE", true, 0));
        assert!(client("", "exefile", true, 0));
        assert!(!client("com.other", "EVE", true, 0));
        assert!(!client(
            "com.ccpgames.eveonline.extra",
            "exefile helper",
            true,
            0
        ));
        assert!(!client(id, "EVE", false, 0));
        assert!(!client(id, "EVE", true, 1));
        assert_eq!(pilot("EVE - Test Pilot"), Some("Test Pilot"));
        for title in [
            "Test Pilot",
            "EVE -  ",
            "other EVE - Test",
            "EVE - Test\nPilot",
        ] {
            assert_eq!(pilot(title), None);
        }
    }

    #[test]
    fn multibox_eula_whole_window_pacing_and_resize() {
        assert_eq!([5, 15, 30].map(rate), [5, 15, 30]);
        assert_eq!(rate(144), 15);
        assert_eq!(dimensions(320, 1920.0, 1080.0), Some((320, 180)));
        assert_eq!(dimensions(320, 1024.0, 768.0), Some((320, 240)));
        assert_eq!(dimensions(320, 0.0, 768.0), None);
        assert_eq!(dimensions(320, 1024.0, f64::NAN), None);
    }

    #[test]
    fn multibox_eula_single_window_filter_has_no_crop_or_pixel_access() {
        let code = include_str!("capture.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(code.contains("initWithDesktopIndependentWindow"));
        for prohibited in [
            "initWithDisplay",
            "setSourceRect",
            "setDestinationRect",
            "base_address(",
            "LockBaseAddress",
            "GetBaseAddress",
        ] {
            assert!(!code.contains(prohibited), "{prohibited}");
        }
    }
}
