//! Immediate local notices. Run both operations on a worker. Only an explicit
//! user action may call `request_permission`. The caller owns redaction.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Permission granted or request accepted. Presentation is up to the OS.
    Accepted,
    Denied,
    Unavailable,
}

#[cfg(not(target_os = "macos"))]
pub fn request_permission() -> Outcome {
    Outcome::Unavailable
}

#[cfg(not(target_os = "macos"))]
pub fn post(_body: &str, _valid: impl FnOnce() -> bool) -> Outcome {
    Outcome::Unavailable
}

#[cfg(target_os = "macos")]
pub use macos::{post, request_permission};

#[cfg(any(target_os = "macos", test))]
fn alert_permission(status: isize, alerts: isize) -> Outcome {
    // UNAuthorizationStatus and UNNotificationSetting are both NSInteger.
    const DENIED: isize = 1;
    const AUTHORIZED: isize = 2;
    const DISABLED: isize = 1;
    const ENABLED: isize = 2;
    match (status, alerts) {
        (DENIED, _) | (AUTHORIZED, DISABLED) => Outcome::Denied,
        (AUTHORIZED, ENABLED) => Outcome::Accepted,
        _ => Outcome::Unavailable,
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{alert_permission, Outcome};
    use block2::RcBlock;
    use objc2::{
        class, msg_send,
        rc::{autoreleasepool, Retained},
        runtime::{AnyObject, Bool},
    };
    use objc2_foundation::{NSBundle, NSError, NSString};
    use std::{sync::mpsc, time::Duration};

    #[link(name = "UserNotifications", kind = "framework")]
    unsafe extern "C" {
        static UNErrorDomain: &'static NSString;
    }

    const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5);
    const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);

    fn with_center(action: impl FnOnce(&AnyObject) -> Outcome) -> Outcome {
        if crate::app::tray::runtime_headless() {
            return Outcome::Unavailable;
        }
        autoreleasepool(|_| {
            // currentNotificationCenter can raise for an unbundled executable.
            let bundle = NSBundle::mainBundle();
            if !bundle.bundlePath().hasSuffix(&NSString::from_str(".app"))
                || bundle.bundleIdentifier().is_none_or(|id| id.is_empty())
            {
                return Outcome::Unavailable;
            }
            // SAFETY: The framework returns its shared UNUserNotificationCenter.
            let center: Retained<AnyObject> =
                unsafe { msg_send![class!(UNUserNotificationCenter), currentNotificationCenter] };
            action(&center)
        })
    }

    fn result(error: Option<&NSError>) -> Outcome {
        const NOTIFICATIONS_NOT_ALLOWED: isize = 1;
        match error {
            None => Outcome::Accepted,
            // SAFETY: UserNotifications exports this immutable error domain.
            Some(e)
                if e.code() == NOTIFICATIONS_NOT_ALLOWED
                    && &*e.domain() == unsafe { UNErrorDomain } =>
            {
                Outcome::Denied
            }
            Some(_) => Outcome::Unavailable,
        }
    }

    pub fn request_permission() -> Outcome {
        with_center(|center| {
            const ALERT: usize = 1 << 2;
            let (tx, rx) = mpsc::channel();
            let reply = RcBlock::new(move |granted: Bool, error: *mut NSError| {
                // SAFETY: The completion block borrows the nullable NSError.
                let outcome = match result(unsafe { error.as_ref() }) {
                    Outcome::Accepted if !granted.as_bool() => Outcome::Denied,
                    other => other,
                };
                let _ = tx.send(outcome);
            });
            // SAFETY: Alert only, no sound or badge. The center copies the
            // (BOOL, NSError *) block and its owned, thread-safe sender.
            let _: () = unsafe {
                msg_send![center, requestAuthorizationWithOptions: ALERT, completionHandler: &*reply]
            };
            let outcome = rx
                .recv_timeout(PROMPT_TIMEOUT)
                .unwrap_or(Outcome::Unavailable);
            tracing::debug!(?outcome, "[UI] deadline alert permission request finished");
            outcome
        })
    }

    fn permission(center: &AnyObject) -> Outcome {
        let (tx, rx) = mpsc::channel();
        let reply = RcBlock::new(move |settings: *mut AnyObject| {
            // SAFETY: The block borrows UNNotificationSettings for this call.
            let outcome = unsafe {
                settings.as_ref().map_or(Outcome::Unavailable, |settings| {
                    alert_permission(
                        msg_send![settings, authorizationStatus],
                        msg_send![settings, alertSetting],
                    )
                })
            };
            let _ = tx.send(outcome);
        });
        // SAFETY: The center copies the (UNNotificationSettings *) block.
        let _: () =
            unsafe { msg_send![center, getNotificationSettingsWithCompletionHandler: &*reply] };
        rx.recv_timeout(CALLBACK_TIMEOUT)
            .unwrap_or(Outcome::Unavailable)
    }

    pub fn post(body: &str, valid: impl FnOnce() -> bool) -> Outcome {
        with_center(|center| {
            // Only this worker can submit. A late settings callback has no
            // request or body and cannot post after the worker times out.
            let status = permission(center);
            if status != Outcome::Accepted {
                return status;
            }
            let identifier =
                NSString::from_str(&format!("deadline-{:032x}", rand::random::<u128>()));
            let (tx, rx) = mpsc::channel();
            let reply = RcBlock::new(move |error: *mut NSError| {
                // SAFETY: The completion block borrows the nullable NSError.
                let _ = tx.send(result(unsafe { error.as_ref() }));
            });
            // SAFETY: UNMutableNotificationContent copies both strings. A nil
            // UNNotificationTrigger requests immediate delivery. The center
            // copies the request and the (NSError *) completion block.
            unsafe {
                let content: Retained<AnyObject> =
                    msg_send![class!(UNMutableNotificationContent), new];
                let _: () = msg_send![&*content, setTitle: &*NSString::from_str("Vardis")];
                let _: () = msg_send![&*content, setBody: &*NSString::from_str(body)];
                let request: Retained<AnyObject> = msg_send![class!(UNNotificationRequest),
                    requestWithIdentifier: &*identifier, content: &*content, trigger: None::<&AnyObject>
                ];
                if !valid() {
                    return Outcome::Unavailable;
                };
                let _: () = msg_send![center, addNotificationRequest: &*request, withCompletionHandler: &*reply];
            }
            rx.recv_timeout(CALLBACK_TIMEOUT)
                .unwrap_or(Outcome::Unavailable)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_digest_headless_notifications_are_unavailable() {
        assert_eq!(request_permission(), Outcome::Unavailable);
        assert_eq!(post("Reminder", || true), Outcome::Unavailable);
    }

    #[test]
    fn deadline_digest_alerts_require_explicit_current_permission() {
        assert_eq!(alert_permission(2, 2), Outcome::Accepted);
        assert_eq!(alert_permission(1, 2), Outcome::Denied);
        assert_eq!(alert_permission(2, 1), Outcome::Denied);
        assert_eq!(alert_permission(0, 2), Outcome::Unavailable);
        assert_eq!(alert_permission(2, 0), Outcome::Unavailable);
    }
}
