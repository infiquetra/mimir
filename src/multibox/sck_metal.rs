//! Texture lifetime and frame policy shared by ScreenCaptureKit and synthetic previews.

use super::TccStatus;
use std::{collections::HashMap, sync::Arc};

pub fn frame_rate(requested: u32) -> u32 {
    match requested {
        5 | 15 | 30 => requested,
        _ => 15,
    }
}

/// Keep the previous and current texture for each window. Submitted draws
/// own an independent Arc until the queue signals completion.
pub struct Leases<T>(HashMap<u32, [Option<Arc<T>>; 2]>);

impl<T> Default for Leases<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T> Leases<T> {
    pub fn publish(&mut self, id: u32, frame: T) {
        let pair = self.0.entry(id).or_default();
        pair[1] = pair[0].replace(Arc::new(frame));
    }
    pub fn current(&self, id: u32) -> Option<&Arc<T>> {
        self.0.get(&id)?.first()?.as_ref()
    }
    pub fn retain(&mut self, mut keep: impl FnMut(u32) -> bool) {
        self.0.retain(|id, _| keep(*id));
    }
    pub fn authorize(&mut self, status: TccStatus, demo: bool) {
        if !matches!(
            (status, demo),
            (TccStatus::Demo, true) | (TccStatus::Granted, false)
        ) {
            self.0.clear();
        }
    }
}

#[cfg(target_os = "macos")]
mod metal;
#[cfg(target_os = "macos")]
pub(super) use metal::{Canvas, Fixture, Importer, Preview};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multibox_eula_only_supported_frame_rates_and_full_window() {
        for fps in [5, 15, 30] {
            assert_eq!(frame_rate(fps), fps);
        }
        for invalid in [0, 4, 16, 60, u32::MAX] {
            assert_eq!(frame_rate(invalid), 15);
        }
        let capture = include_str!("capture.rs")
            .split("#[cfg(test)]\nmod tests")
            .next()
            .unwrap();
        assert!(capture.contains("initWithDesktopIndependentWindow"));
        for forbidden in [
            "setSourceRect",
            "setDestinationRect",
            "LockBaseAddress",
            "getBytes",
        ] {
            assert!(!capture.contains(forbidden));
        }
    }

    #[test]
    fn multibox_eula_lease_survives_resize_and_exit_until_submission_retires() {
        let mut slots = Leases::default();
        slots.publish(1, (160, 90));
        let submitted = slots.current(1).unwrap().clone();
        let old = Arc::downgrade(&submitted);
        slots.publish(1, (320, 180));
        assert_eq!(**slots.current(1).unwrap(), (320, 180));
        assert_eq!(old.strong_count(), 2);
        slots.publish(1, (240, 135));
        assert_eq!(old.strong_count(), 1);
        slots.retain(|_| false);
        assert!(slots.current(1).is_none());
        assert_eq!(*submitted, (160, 90));
        drop(submitted);
        assert!(old.upgrade().is_none());
    }

    #[test]
    fn multibox_eula_neither_missing_permission_can_keep_live_frames() {
        let mut slots = Leases::default();
        for status in [
            TccStatus::ScreenRecordingDenied,
            TccStatus::AccessibilityDenied,
            TccStatus::Unavailable,
            TccStatus::Demo,
        ] {
            slots.publish(9, 10);
            slots.authorize(status, false);
            assert!(slots.current(9).is_none());
        }
        slots.publish(9, 1);
        slots.authorize(TccStatus::Demo, true);
        assert!(slots.current(9).is_some());
    }
}
