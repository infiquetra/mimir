//! Daemon modules: EVE log tailing and clipboard classification.
//!
//! In the app a dedicated worker thread owns the log watcher and
//! forwards lines as `BackendMsg::LogEvent` (see `src/app/shell.rs`);
//! these modules themselves never read `AppState`, never open the
//! live database, and never spawn tasks. Clipboard contents are
//! classified in memory only, validated against the bundled
//! `FittingTypes` catalogue. `Ignored` text is dropped immediately
//! and is never logged or persisted at any level; daemon logs carry
//! counts and enum variants only.

pub mod clipboard;
pub mod clipboard_triage;
pub mod fsevents_logs;
pub mod hotkey;
pub mod shopping;
pub mod utf16_chatlog;

pub use clipboard::{
    classify_triggered, classify_validated, clipboard_text_hash, poll_clipboard_once,
    read_clipboard_once, within_limits, ClipboardGuard, ClipboardKind, LocalPilotDelta,
    LocalPilotState, TriggerSource,
};
pub use fsevents_logs::{
    default_eve_logs_dir, DaemonStatus, LogEvent, LogEventKind, LogSource, LogTailer, LogWatcher,
};

#[cfg(test)]
mod privacy_and_demo {
    use std::cell::Cell;
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    use super::clipboard::{
        classify_triggered, poll_clipboard_once, read_clipboard_once, ClipboardGuard,
        ClipboardKind, LocalPilotState, TriggerSource,
    };
    use crate::names::fitting_types::FittingTypes;

    fn fixture_types() -> FittingTypes {
        FittingTypes::from_json(
            r#"{"types":[
                {"typeId":587,"typeName":"Rifter","categoryId":6,"slotEffects":[]}]}"#,
        )
        .expect("fixture catalogue")
    }

    #[test]
    fn demo_mode_means_zero_clipboard_reads() {
        let types = fixture_types();
        let reads = Cell::new(0usize);
        let guard = ClipboardGuard {
            demo: true,
            clipboard_opt_in: true,
        };
        let out = poll_clipboard_once(guard, &types, || {
            reads.set(reads.get() + 1);
            Some("[Rifter, Fit]".to_string())
        });
        assert_eq!(out, None);
        assert_eq!(reads.get(), 0, "demo must perform zero clipboard reads");
    }

    #[test]
    fn opt_out_means_zero_clipboard_reads() {
        let types = fixture_types();
        for guard in [
            ClipboardGuard {
                demo: false,
                clipboard_opt_in: false,
            },
            ClipboardGuard {
                demo: true,
                clipboard_opt_in: false,
            },
        ] {
            let reads = Cell::new(0usize);
            let out = poll_clipboard_once(guard, &types, || {
                reads.set(reads.get() + 1);
                Some("arbitrary private text".to_string())
            });
            assert_eq!(out, None);
            assert_eq!(reads.get(), 0);
        }
    }

    #[test]
    fn ignored_text_is_not_persisted_or_returned() {
        let types = fixture_types();
        let guard = ClipboardGuard {
            demo: false,
            clipboard_opt_in: true,
        };
        let out = poll_clipboard_once(guard, &types, || {
            Some("totally unrelated paste".to_string())
        });
        assert_eq!(
            out, None,
            "Ignored strings are dropped in memory, never persisted"
        );
        // Recognized text surfaces only the typed kind for a future
        // toast CTA; it never overwrites an active fit by itself.
        let recognized = poll_clipboard_once(guard, &types, || Some("[Rifter, Fit]\n".to_string()));
        assert!(matches!(recognized, Some(ClipboardKind::EftFit { .. })));
    }

    #[test]
    fn daemon_guard_requires_both_live_and_opt_in() {
        assert!(!ClipboardGuard {
            demo: true,
            clipboard_opt_in: true
        }
        .may_poll());
        assert!(!ClipboardGuard {
            demo: false,
            clipboard_opt_in: false
        }
        .may_poll());
        assert!(ClipboardGuard {
            demo: false,
            clipboard_opt_in: true
        }
        .may_poll());
    }

    #[test]
    fn shopping_interchange_clipboard_reads_require_live_mode_and_permission_or_hotkey() {
        let types = fixture_types();
        let mut local = LocalPilotState::default();
        for demo in [true, false] {
            for clipboard_opt_in in [true, false] {
                let guard = ClipboardGuard {
                    demo,
                    clipboard_opt_in,
                };
                for (trigger, allowed) in [
                    (TriggerSource::PassivePoll, !demo && clipboard_opt_in),
                    (TriggerSource::OnDemandHotkey, !demo),
                    (TriggerSource::ExplicitIntelPaste, false),
                ] {
                    let reads = Cell::new(0);
                    let result = read_clipboard_once(guard, trigger, &types, &mut local, || {
                        reads.set(reads.get() + 1);
                        Some("[Rifter, Fit]".into())
                    });
                    assert_eq!(reads.get(), u8::from(allowed));
                    assert_eq!(result.is_some(), allowed);
                }
            }
        }
    }

    #[derive(Clone, Default)]
    struct ClipboardLogs(Arc<Mutex<Vec<u8>>>);

    impl Write for ClipboardLogs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn shopping_interchange_private_clipboard_text_is_ignored_and_unlogged() {
        let types = fixture_types();
        let mut local = LocalPilotState::default();
        let logs = ClipboardLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer({
                let logs = logs.clone();
                move || logs.clone()
            })
            .finish();
        let payloads = [
            "Bearer secret-canary-key",
            "https://example.test/private-canary",
            "{\"private-json\": true}",
            "this is private prose\nthat should stay private",
            "ABC-123\tprivate group",
        ];
        // Keep another test thread from disabling these callsites for this subscriber.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        tracing::subscriber::with_default(subscriber, || {
            for trigger in [
                TriggerSource::PassivePoll,
                TriggerSource::OnDemandHotkey,
                TriggerSource::ExplicitIntelPaste,
            ] {
                for payload in payloads {
                    assert_eq!(
                        classify_triggered(payload, trigger, &types, &mut local),
                        ClipboardKind::Ignored
                    );
                }
            }
        });
        let captured = logs.0.lock().unwrap();
        let captured = std::str::from_utf8(&captured).unwrap();
        assert!(captured.contains("variant=Ignored"));
        for private in [
            "secret-canary-key",
            "private-canary",
            "private-json",
            "private prose",
            "ABC-123",
            "private group",
        ] {
            assert!(!captured.contains(private));
        }
    }
}
