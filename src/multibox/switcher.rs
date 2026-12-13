//! A user action can raise one verified EVE window. Never retry another client.

fn process_id(pid: u32) -> Option<i32> {
    i32::try_from(pid).ok().filter(|&pid| pid > 0)
}

/// The caller supplies the current live clients, in pilot order. An exited
/// current client resets the cursor to the first (previous: last) live slot.
pub fn cycle(pids: &[u32], current: Option<u32>, previous: bool) -> Option<u32> {
    let mut live = Vec::new();
    for &pid in pids {
        if process_id(pid).is_some() && !live.contains(&pid) {
            live.push(pid);
        }
    }
    if previous {
        live.reverse();
    }
    let target = live
        .iter()
        .position(|&pid| Some(pid) == current)
        .and_then(|index| live.get(index + 1))
        .or_else(|| live.first());
    tracing::debug!(
        previous,
        found = target.is_some(),
        "[DAEMON] selected multibox cycle target"
    );
    target.copied()
}

trait WindowRaiseAdapter {
    fn raise(&mut self, pid: i32, pilot: &str) -> bool;
}

fn activate_single_client(adapter: &mut impl WindowRaiseAdapter, pid: u32, pilot: &str) -> bool {
    let Some(pid) = process_id(pid) else {
        return false;
    };
    if pilot.is_empty() || pilot.trim() != pilot || pilot.chars().any(char::is_control) {
        return false;
    }
    adapter.raise(pid, pilot)
}

struct Platform;

#[cfg(any(not(target_os = "macos"), test))]
impl WindowRaiseAdapter for Platform {
    fn raise(&mut self, _: i32, _: &str) -> bool {
        false
    }
}

/// Called for an explicit live-mode tile click or hotkey only.
pub fn activate(pid: u32, pilot: &str) -> bool {
    let activated = activate_single_client(&mut Platform, pid, pilot);
    tracing::debug!(activated, "[DAEMON] requested multibox window activation");
    activated
}

#[cfg(any(target_os = "macos", test))]
fn eve_process(bundle: Option<&str>, executable: Option<&str>) -> bool {
    bundle == Some("com.ccpgames.eveonline") || executable == Some("exefile")
}

#[cfg(any(target_os = "macos", test))]
fn pilot_window<T>(
    pid: i32,
    pilot: &str,
    windows: impl IntoIterator<Item = (T, i32, String)>,
) -> Option<T> {
    let expected = format!("EVE - {pilot}");
    let mut matching = windows
        .into_iter()
        .filter(|(_, owner, title)| *owner == pid && *title == expected);
    let (window, _, _) = matching.next()?;
    matching.next().is_none().then_some(window)
}

#[cfg(all(target_os = "macos", not(test)))]
mod native {
    use super::*;
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    use objc2_core_foundation::{CFArray, CFGetTypeID, CFRetained, CFString, CFType, CFTypeID};
    use std::ptr::{self, NonNull};

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXUIElementCreateApplication(pid: i32) -> *mut CFType;
        fn AXUIElementGetTypeID() -> CFTypeID;
        fn AXUIElementGetPid(element: &CFType, pid: &mut i32) -> i32;
        fn AXUIElementSetMessagingTimeout(element: &CFType, seconds: f32) -> i32;
        fn AXUIElementCopyAttributeValue(
            element: &CFType,
            attribute: &CFString,
            value: &mut *mut CFType,
        ) -> i32;
        fn AXUIElementPerformAction(element: &CFType, action: &CFString) -> i32;
    }

    fn attribute(element: &CFType, name: &str) -> Option<CFRetained<CFType>> {
        let mut value = ptr::null_mut();
        // SAFETY: Check the object type before calling Accessibility. The
        // Copy rule transfers one retain count on success.
        unsafe {
            if CFGetTypeID(Some(element)) != AXUIElementGetTypeID()
                || AXUIElementSetMessagingTimeout(element, 0.15) != 0
                || AXUIElementCopyAttributeValue(element, &CFString::from_str(name), &mut value)
                    != 0
            {
                return None;
            }
            Some(CFRetained::from_raw(NonNull::new(value)?))
        }
    }

    fn title(window: &CFType) -> Option<String> {
        Some(
            attribute(window, "AXTitle")?
                .downcast::<CFString>()
                .ok()?
                .to_string(),
        )
    }

    fn target_window(pid: i32, pilot: &str) -> Option<CFRetained<CFType>> {
        // SAFETY: A successful Create returns a retained application element.
        let app = unsafe { CFRetained::from_raw(NonNull::new(AXUIElementCreateApplication(pid))?) };
        let windows = attribute(&app, "AXWindows")?.downcast::<CFArray>().ok()?;
        // SAFETY: AXWindows returns a CFArray of retained Accessibility objects.
        // Check each object's dynamic type in attribute before using it.
        let windows = unsafe { windows.cast_unchecked::<CFType>() };
        let mut candidates = Vec::new();
        for window in windows {
            let name = title(&window)?;
            let mut owner = 0;
            // SAFETY: The title read validated this retained window's type.
            if unsafe { AXUIElementGetPid(&window, &mut owner) } != 0 {
                return None;
            }
            candidates.push((window, owner, name));
        }
        pilot_window(pid, pilot, candidates)
    }

    fn raise(pid: i32, pilot: &str) -> Option<bool> {
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        let bundle = app.bundleIdentifier().map(|id| id.to_string());
        let executable = app
            .executableURL()
            .and_then(|url| url.lastPathComponent())
            .map(|name| name.to_string());
        if app.isTerminated()
            || app.processIdentifier() != pid
            || !eve_process(bundle.as_deref(), executable.as_deref())
        {
            return None;
        }
        let window = target_window(pid, pilot)?;
        // Check the actual application instance after the Accessibility calls.
        // A process ID alone can be reused after a client exits.
        if title(&window)? != format!("EVE - {pilot}")
            || NSRunningApplication::runningApplicationWithProcessIdentifier(pid)? != app
            || app.isTerminated()
        {
            return None;
        }
        // SAFETY: kAXRaiseAction is CFSTR("AXRaise"). Only the retained,
        // uniquely matching window is addressed, even if the action fails.
        if unsafe { AXUIElementPerformAction(&window, &CFString::from_str("AXRaise")) } != 0
            || app.isTerminated()
        {
            return None;
        }
        Some(app.activateWithOptions(NSApplicationActivationOptions::empty()))
    }

    impl WindowRaiseAdapter for Platform {
        fn raise(&mut self, pid: i32, pilot: &str) -> bool {
            raise(pid, pilot).unwrap_or(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeRaise {
        requests: Vec<(i32, String)>,
        succeeded: bool,
    }

    impl WindowRaiseAdapter for FakeRaise {
        fn raise(&mut self, pid: i32, pilot: &str) -> bool {
            self.requests.push((pid, pilot.to_owned()));
            self.succeeded
        }
    }

    #[test]
    fn multibox_eula_activation_targets_one_client_even_when_raise_fails() {
        for succeeded in [true, false] {
            let mut adapter = FakeRaise {
                succeeded,
                ..Default::default()
            };
            let pid = cycle(&[101, 102, 103], Some(101), false).unwrap();
            assert_eq!(
                activate_single_client(&mut adapter, pid, "Pilot Two"),
                succeeded
            );
            assert_eq!(adapter.requests, [(102, "Pilot Two".to_owned())]);
        }
    }

    #[test]
    fn multibox_eula_invalid_targets_never_reach_the_adapter() {
        let mut adapter = FakeRaise::default();
        for (pid, pilot) in [
            (0, "A"),
            (u32::MAX, "A"),
            (101, ""),
            (101, " A"),
            (101, "A\nB"),
        ] {
            assert!(!activate_single_client(&mut adapter, pid, pilot));
        }
        assert!(adapter.requests.is_empty());
        assert!(!activate(101, "A")); // Headless tests never invoke native activation.
    }

    #[test]
    fn multibox_eula_cycle_skips_exits_invalid_and_duplicate_pids_in_pilot_order() {
        let live = [103, 0, 101, 103, u32::MAX, 104];
        assert_eq!(cycle(&live, Some(103), false), Some(101));
        assert_eq!(cycle(&live, Some(101), false), Some(104));
        assert_eq!(cycle(&live, Some(104), false), Some(103));
        assert_eq!(cycle(&live, Some(103), true), Some(104));
        assert_eq!(cycle(&live, Some(101), true), Some(103));
        assert_eq!(cycle(&live, Some(102), false), Some(103));
        assert_eq!(cycle(&live, Some(102), true), Some(104));
        assert_eq!(cycle(&live, None, true), Some(104));
        assert_eq!(cycle(&[103], Some(103), true), Some(103));
        assert_eq!(cycle(&[0, u32::MAX], None, false), None);
        assert_eq!(cycle(&[], Some(102), true), None);
    }

    #[test]
    fn multibox_eula_only_exact_eve_app_and_one_current_pilot_window_match() {
        assert!(eve_process(Some("com.ccpgames.eveonline"), None));
        assert!(eve_process(None, Some("exefile")));
        assert!(!eve_process(
            Some("com.ccpgames.eveonline.launcher"),
            Some("exefile2")
        ));
        assert!(!eve_process(None, None));
        let matching = (1, 102, "EVE - Pilot Two".to_owned());
        let stale = (2, 102, "EVE - Pilot Two Alt".to_owned());
        let other = (3, 103, "EVE - Pilot Two".to_owned());
        assert_eq!(
            pilot_window(102, "Pilot Two", [stale.clone(), other.clone()]),
            None
        );
        assert_eq!(
            pilot_window(102, "Pilot Two", [stale, matching.clone(), other]),
            Some(1)
        );
        assert_eq!(
            pilot_window(102, "Pilot Two", [matching.clone(), matching]),
            None
        );
    }

    #[test]
    fn multibox_eula_no_synthetic_input_symbols_in_product_sources() {
        fn check(dir: &std::path::Path) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    check(&path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    for symbol in [
                        concat!("CGEvent", "Post"),
                        concat!("AXUIElement", "PostKeyboardEvent"),
                    ] {
                        assert!(!source.contains(symbol), "{symbol} in {}", path.display());
                    }
                }
            }
        }
        check(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    }
}
