//! On-demand clipboard actions live only for the current character and system.
use crate::daemon::clipboard::{
    classify_with_resolver, clipboard_text_hash, within_limits, ClipboardGuard, ClipboardKind,
    LocalPilotState, TriggerSource,
};
use crate::daemon::hotkey::HotkeyChord;
use crate::exploration::notebook::ParsedScanRow;
use crate::names::{FittingTypes, NameResolver};

use super::state::AppState;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClipboardShortcut {
    Off,
    #[default]
    Control,
    Command,
}

impl ClipboardShortcut {
    pub fn chord(self) -> Option<HotkeyChord> {
        match self {
            Self::Off => None,
            Self::Control => Some(HotkeyChord::clipboard_triage()),
            Self::Command => Some(HotkeyChord::clipboard_triage_alternate()),
        }
    }
}

#[derive(Debug, Default)]
pub struct TriageState {
    system: Option<i64>,
    local: LocalPilotState,
    pub on_demand: bool,
    pub message: Option<String>,
    pub pending_scan: Option<(i64, Vec<ParsedScanRow>)>,
}

impl AppState {
    pub fn clear_private_drafts(&mut self) {
        self.variants = Default::default();
        self.station = Default::default();
        self.shopping = Default::default();
        self.triage = Default::default();
        self.clipboard_suggestion = None;
        self.clipboard_last_hash = 0;
    }

    fn pilot_system(&self) -> Option<i64> {
        self.character_details
            .as_ready()
            .and_then(|d| d.location.as_ref().ok())
            .map(|l| l.solar_system_id)
            .filter(|id| *id > 0)
    }

    pub fn scope_local_pilots(&mut self) {
        let system = self.pilot_system();
        if self.triage.system != system {
            self.triage.system = system;
            self.triage.local.clear();
            if matches!(
                self.clipboard_suggestion,
                Some(ClipboardKind::LocalPilots(_))
            ) {
                self.clipboard_suggestion = None;
            }
        }
    }

    /// The guarded closure includes opening the OS handle. A user press
    /// always re-evaluates the current content, even after a passive poll.
    pub fn triage_clipboard(
        &mut self,
        source: TriggerSource,
        resolver: &NameResolver,
        types: &FittingTypes,
        read: impl FnOnce() -> Option<String>,
    ) {
        let guard = ClipboardGuard {
            demo: self.demo,
            clipboard_opt_in: self.clipboard_opt_in,
        };
        if !guard.may_read(source) {
            return;
        }
        let Some(text) = read() else {
            return;
        };
        if !within_limits(&text) {
            return;
        }
        let hash = clipboard_text_hash(&text);
        let explicit = source == TriggerSource::OnDemandHotkey;
        if !explicit && self.clipboard_last_hash == hash {
            return;
        }
        self.clipboard_last_hash = hash;
        self.scope_local_pilots();
        let kind = classify_with_resolver(&text, source, types, &mut self.triage.local, resolver);
        if kind == ClipboardKind::Ignored {
            return;
        }
        self.triage.message = None;
        if let ClipboardKind::ProbeScan(scan) = &kind {
            if explicit {
                // A passive suggestion can never write a notebook row.
                self.triage.message = Some(
                    if let (Some(_), Some(system)) = (self.active_character_id, self.pilot_system())
                    {
                        let rows = scan.rows();
                        let known = self.exploration_signatures_system_id == Some(system);
                        let previous: std::collections::HashSet<_> = self
                            .exploration_signatures
                            .iter()
                            .map(|s| s.signature_id.as_str())
                            .collect();
                        let new = rows
                            .iter()
                            .filter(|s| !previous.contains(s.signature_id.as_str()))
                            .count();
                        self.triage.pending_scan = Some((system, rows.to_vec()));
                        if known {
                            let missing = previous.len() - (rows.len() - new);
                            format!("Sync queued · {new} new · {missing} absent")
                        } else {
                            "Sync queued for current system".into()
                        }
                    } else {
                        "Select a character with a known current system to sync".into()
                    },
                );
            }
        }
        if let ClipboardKind::Inventory(items) = &kind {
            self.triage.message = Some(self.shopping.loot_summary(items, types));
        }
        self.triage.on_demand = explicit;
        self.show_hud_clipboard_toast(&kind, self.now_utc());
        self.clipboard_suggestion = Some(kind);
    }

    /// The focused Intel control receives the paste event itself. It never
    /// opens the OS clipboard, retains raw names, or sends them to a service.
    pub fn paste_local(&mut self, text: &str) {
        if self.demo || !within_limits(text) {
            return;
        }
        self.scope_local_pilots();
        if let Some(delta) = self.triage.local.update(text, true) {
            self.triage.on_demand = true;
            self.triage.message = None;
            self.clipboard_suggestion = Some(ClipboardKind::LocalPilots(delta));
            tracing::debug!("[DAEMON] compared an explicit Local paste");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::state::{CharacterDetailData, LoadState};
    use crate::esi::models::CharacterLocation;
    use std::cell::Cell;

    #[test]
    fn shopping_interchange_review_rebuilds_only_canonical_items_and_protects_a_draft() {
        let mut state = AppState::new(false);
        let types = FittingTypes::shared_bundled().unwrap();
        let resolver = NameResolver::new();
        state.triage_clipboard(TriggerSource::OnDemandHotkey, &resolver, &types, || {
            Some("Tritanium\t7\tPilot One\nTritanium\t5\tPilot Two".into())
        });
        assert!(state.shopping.draft.is_empty());
        let Some(ClipboardKind::Inventory(items)) = state.clipboard_suggestion else {
            panic!("expected inventory");
        };
        state.shopping.review_inventory(&items, &resolver, &types);
        assert_eq!(state.shopping.draft, "Tritanium x12\n");
        assert_eq!(
            state.shopping.preview.as_ref().unwrap().items[0].quantity,
            12
        );
        state.shopping.draft = "work in progress".into();
        state.shopping.review_inventory(&items, &resolver, &types);
        assert_eq!(state.shopping.draft, "work in progress");
    }

    #[test]
    fn hud_pill_repeated_passive_clipboard_samples_do_not_extend_the_card() {
        let mut state = AppState::new(false);
        let resolver = NameResolver::new();
        let types = FittingTypes::shared_bundled().unwrap();
        let read = || Some("ABC-123\tCosmic Signature".to_string());
        state.clipboard_opt_in = true;
        state.triage_clipboard(TriggerSource::PassivePoll, &resolver, &types, read);
        let now = state.now_utc();
        let deadline = state.hud.active_toast_deadline(now).expect("new card");
        state.hud.expire_clipboard_toast(deadline);
        state.triage_clipboard(TriggerSource::PassivePoll, &resolver, &types, read);
        assert!(state.hud.active_toast_deadline(state.now_utc()).is_none());
        state.triage_clipboard(TriggerSource::OnDemandHotkey, &resolver, &types, read);
        assert!(state.hud.active_toast_deadline(state.now_utc()).is_some());
    }

    #[test]
    fn shopping_interchange_read_policy_and_probe_import_are_enforced_in_app() {
        let mut state = AppState::new(true);
        let reads = Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some("ABC-123\tCosmic Signature".to_string())
        };
        let types = FittingTypes::shared_bundled().unwrap();
        let resolver = NameResolver::new();
        state.triage_clipboard(TriggerSource::OnDemandHotkey, &resolver, &types, read);
        state.demo = false;
        state.triage_clipboard(TriggerSource::PassivePoll, &resolver, &types, read);
        assert_eq!(reads.get(), 0);
        state.active_character_id = Some(1);
        state.character_details = LoadState::Ready(CharacterDetailData {
            location: Ok(CharacterLocation {
                solar_system_id: 123,
                ..Default::default()
            }),
            attributes: Ok(Default::default()),
            implants: Ok(vec![]),
            clones: Ok(Default::default()),
            standings: Ok(vec![]),
            ship: Ok(Default::default()),
            online: Ok(Default::default()),
        });
        state.clipboard_opt_in = true;
        state.triage_clipboard(TriggerSource::PassivePoll, &resolver, &types, read);
        assert!(state.triage.pending_scan.is_none());
        state.clipboard_opt_in = false;
        state.triage_clipboard(TriggerSource::OnDemandHotkey, &resolver, &types, read);
        assert_eq!(reads.get(), 2);
        assert_eq!(
            state.triage.pending_scan.as_ref().unwrap().1[0].signature_id,
            "ABC-123"
        );
        state.shopping.draft = "private draft".into();
        state.reset_for_mode_switch();
        assert!(state.triage.pending_scan.is_none());
        assert!(state.shopping.draft.is_empty());
    }
}
