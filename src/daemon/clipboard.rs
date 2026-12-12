//! Clipboard read policy and in-memory classification of EVE text.

use super::clipboard_triage::{directional_scan, probe_scan, DirectionalScan, ProbeScan};
pub use super::clipboard_triage::{LocalPilotDelta, LocalPilotState};
use crate::exploration::notebook::{MAX_PASTE_BYTES, MAX_PASTE_ROWS};

use super::shopping::{parse_shopping, recognized_header, RowStatus, ShoppingItem, TableFormat};
use crate::fitting::dna::parse_dna;
use crate::fitting::eft::{parse_eft, EftImportOutcome, ImportFormat, ImportedFitting};
use crate::names::fitting_types::{FittingTypes, NameLookup};
use crate::names::NameResolver;

/// EVE asteroid/ore category in the bundled catalogue (the survey
/// scanner's first column must resolve to a row in this category).
const CATEGORY_ASTEROID: i64 = 25;
/// A validated suggestion. Private names, fit names, and arbitrary copied text
/// stay out of the payload. `Ignored` carries nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum ClipboardKind {
    EftFit { ship: String },
    ShipDna { ship: String },
    SurveyScan { rows: usize },
    DirectionalScan(DirectionalScan),
    LocalPilots(LocalPilotDelta),
    ProbeScan(ProbeScan),
    Inventory(Vec<ShoppingItem>),
    Ignored,
}

impl ClipboardKind {
    pub fn variant_name(&self) -> &'static str {
        match self {
            Self::EftFit { .. } => "EftFit",
            Self::ShipDna { .. } => "ShipDna",
            Self::SurveyScan { .. } => "SurveyScan",
            Self::DirectionalScan(_) => "DirectionalScan",
            Self::LocalPilots(_) => "LocalPilots",
            Self::ProbeScan(_) => "ProbeScan",
            Self::Inventory(_) => "Inventory",
            Self::Ignored => "Ignored",
        }
    }
}

/// Hash-only dedupe key for clipboard text: the raw text is never
/// stored, logged, or persisted beyond the classify call.
pub fn clipboard_text_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerSource {
    PassivePoll,
    OnDemandHotkey,
    ExplicitIntelPaste,
}

/// Pure policy for reading the operating system clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardGuard {
    pub demo: bool,
    pub clipboard_opt_in: bool,
}

impl ClipboardGuard {
    pub fn may_poll(self) -> bool {
        self.may_read(TriggerSource::PassivePoll)
    }

    pub fn may_read(self, trigger: TriggerSource) -> bool {
        !self.demo
            && match trigger {
                TriggerSource::PassivePoll => self.clipboard_opt_in,
                TriggerSource::OnDemandHotkey => true,
                TriggerSource::ExplicitIntelPaste => false,
            }
    }
}

/// Run one guarded clipboard read through `read` and classify it
/// against the bundled catalogue.
///
/// When the guard denies polling, `read` is never called (zero
/// reads). `Ignored` results collapse to `None`: dropped, never
/// persisted. A recognized kind surfaces only as a typed suggestion;
/// this function never mutates any active fit.
pub fn poll_clipboard_once(
    guard: ClipboardGuard,
    types: &FittingTypes,
    read: impl FnOnce() -> Option<String>,
) -> Option<ClipboardKind> {
    read_clipboard_once(
        guard,
        TriggerSource::PassivePoll,
        types,
        &mut LocalPilotState::default(),
        read,
    )
}

/// The hotkey may perform one read while polling is disabled. A paste already
/// supplies its text and goes directly to `classify_triggered`.
pub fn read_clipboard_once(
    guard: ClipboardGuard,
    trigger: TriggerSource,
    types: &FittingTypes,
    local: &mut LocalPilotState,
    read: impl FnOnce() -> Option<String>,
) -> Option<ClipboardKind> {
    if !guard.may_read(trigger) {
        tracing::debug!(
            trigger = ?trigger,
            "[DAEMON] clipboard read skipped demo={} opt_in={}",
            guard.demo,
            guard.clipboard_opt_in
        );
        return None;
    }
    let text = read()?;
    match classify_triggered(&text, trigger, types, local) {
        ClipboardKind::Ignored => None,
        kind => Some(kind),
    }
}

/// Check the byte limit first, then count at most one row beyond the cap.
/// This check allocates nothing and includes blank rows in the limit.
pub fn within_limits(text: &str) -> bool {
    text.len() <= MAX_PASTE_BYTES && text.lines().take(MAX_PASTE_ROWS + 1).count() <= MAX_PASTE_ROWS
}

fn is_survey_number(field: &str) -> bool {
    let mut cleaned = field.trim();
    for suffix in ["m³", "m3", "km", "m"] {
        if let Some(rest) = cleaned.strip_suffix(suffix) {
            cleaned = rest.trim();
            break;
        }
    }
    let cleaned: String = cleaned.replace([',', ' '], "");
    !cleaned.is_empty()
        && cleaned.chars().all(|c| c.is_ascii_digit() || c == '.')
        && cleaned.chars().any(|c| c.is_ascii_digit())
        && cleaned.matches('.').count() <= 1
}

fn classify_survey_validated(text: &str, types: &FittingTypes) -> Option<usize> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    for line in &lines {
        let cols: Vec<&str> = line.split('\t').collect();
        // Survey format: name, quantity, then volume/distance columns.
        if cols.len() < 3 {
            return None;
        }
        let name = cols[0].trim();
        if name.is_empty() {
            return None;
        }
        // First column must be a known asteroid/ore (category 25)
        // resolved from bundled data via FittingTypes.
        match types.lookup_quiet(name) {
            NameLookup::Found(row) if row.category_id == CATEGORY_ASTEROID => {}
            _ => return None,
        }
        // Quantity column must be numeric.
        if !is_survey_number(cols[1]) {
            return None;
        }
        // At least one further column (volume / distance) numeric.
        if !cols[2..].iter().any(|col| is_survey_number(col)) {
            return None;
        }
    }
    Some(lines.len())
}

fn kind_from_import(fitting: &ImportedFitting) -> ClipboardKind {
    // Hull was already resolved to category 6 by the importer; the
    // name carried forward is the catalogue-canonical hull name.
    debug_assert!(!fitting.ship_name.is_empty());
    match fitting.format {
        ImportFormat::Dna => ClipboardKind::ShipDna {
            ship: fitting.ship_name.clone(),
        },
        _ => ClipboardKind::EftFit {
            ship: fitting.ship_name.clone(),
        },
    }
}

/// Classify passive clipboard text without tracking Local pilots.
pub fn classify_validated(text: &str, types: &FittingTypes) -> ClipboardKind {
    classify_triggered(
        text,
        TriggerSource::PassivePoll,
        types,
        &mut LocalPilotState::default(),
    )
}

/// Classify a single input against the catalogue and update the Local baseline
/// only for a recognized pilot list from an explicit trigger.
pub fn classify_triggered(
    text: &str,
    trigger: TriggerSource,
    types: &FittingTypes,
    local: &mut LocalPilotState,
) -> ClipboardKind {
    classify_with_resolver(text, trigger, types, local, &NameResolver::default())
}

pub fn classify_with_resolver(
    text: &str,
    trigger: TriggerSource,
    types: &FittingTypes,
    local: &mut LocalPilotState,
    resolver: &NameResolver,
) -> ClipboardKind {
    let kind = if within_limits(text) {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        classify_validated_inner(text, trigger, types, local, resolver)
    } else {
        ClipboardKind::Ignored
    };
    tracing::debug!(
        trigger = ?trigger,
        "[DAEMON] clipboard classify variant={}",
        kind.variant_name()
    );
    kind
}

fn classify_validated_inner(
    text: &str,
    trigger: TriggerSource,
    types: &FittingTypes,
    local: &mut LocalPilotState,
    resolver: &NameResolver,
) -> ClipboardKind {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ClipboardKind::Ignored;
    }
    if trimmed.contains('\t') {
        if let Some(scan) = directional_scan(text, types, resolver) {
            return ClipboardKind::DirectionalScan(scan);
        }
        if let Some(scan) = probe_scan(text) {
            return ClipboardKind::ProbeScan(scan);
        }
        if let Some(rows) = classify_survey_validated(trimmed, types) {
            return ClipboardKind::SurveyScan { rows };
        }
        return inventory(text, TableFormat::Tsv, types, resolver);
    }
    // EFT: first non-blank line starts with '['. Accept only when
    // the real EFT importer resolves the hull to a known ship.
    let first = trimmed.lines().next().unwrap_or("").trim();
    if first.starts_with('[') {
        return match parse_eft(trimmed, types) {
            // An EFT header with no fit name is not a recognized fit.
            EftImportOutcome::Imported(fitting) if !fitting.name.trim().is_empty() => {
                kind_from_import(&fitting)
            }
            _ => ClipboardKind::Ignored,
        };
    }
    if text.contains(',') {
        return inventory(text, TableFormat::Csv, types, resolver);
    }
    if text.contains(" x") {
        return inventory(text, TableFormat::Multibuy, types, resolver);
    }
    // DNA: optional `fitting:` prefix, then the real DNA importer.
    // Accept only when it resolves the ship type id to a known ship.
    let dna_text = trimmed.strip_prefix("fitting:").unwrap_or(trimmed);
    if dna_text.contains(':') {
        // Strict for a suggestion: every segment must resolve (no
        // issues) and at least one fitted item must be present, so
        // colon-separated everyday strings cannot validate on the
        // hull alone while their other segments fail.
        if let EftImportOutcome::Imported(fitting) = parse_dna(dna_text, types) {
            if fitting.report.issues.is_empty() && fitting.report.imported_lines > 0 {
                return kind_from_import(&fitting);
            }
        }
        return ClipboardKind::Ignored;
    }
    match trigger {
        TriggerSource::PassivePoll => ClipboardKind::Ignored,
        TriggerSource::OnDemandHotkey | TriggerSource::ExplicitIntelPaste => local
            .update(trimmed, trigger == TriggerSource::ExplicitIntelPaste)
            .map_or(ClipboardKind::Ignored, ClipboardKind::LocalPilots),
    }
}

/// Unlike an explicit preview, a suggestion must account for the entire
/// input without retaining original lines, names of pilots, or locations.
fn inventory(
    text: &str,
    format: TableFormat,
    types: &FittingTypes,
    resolver: &NameResolver,
) -> ClipboardKind {
    let mapping = recognized_header(text, format).unwrap_or_default();
    let Ok(preview) = parse_shopping(text, format, mapping, |name| {
        resolver.inventory_type(name, types)
    }) else {
        return ClipboardKind::Ignored;
    };
    if preview.items.is_empty()
        || preview.rows.iter().any(|row| match row.status {
            RowStatus::Unresolved => true,
            RowStatus::Ignored(reason) => !reason.is_blank_or_recognized_header(),
            _ => false,
        })
    {
        return ClipboardKind::Ignored;
    }
    ClipboardKind::Inventory(preview.items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_types() -> FittingTypes {
        FittingTypes::from_json(
            r#"{"types":[
                {"typeId":587,"typeName":"Rifter","categoryId":6,"slotEffects":[]},
                {"typeId":626,"typeName":"Vexor","categoryId":6,"slotEffects":[]},
                {"typeId":2001,"typeName":"Test High Module","categoryId":7,"slotEffects":[12]},
                {"typeId":1230,"typeName":"Veldspar","categoryId":25,"slotEffects":[]},
                {"typeId":1228,"typeName":"Scordite","categoryId":25,"slotEffects":[]},
                {"typeId":1224,"typeName":"Pyroxeres","categoryId":25,"slotEffects":[]}]}"#,
        )
        .expect("fixture catalogue")
    }

    #[test]
    fn shopping_interchange_inventory_discards_private_columns_and_rejects_mixed_text() {
        let types = fixture_types();
        for input in [
            "Vexor\t5\tPrivate Pilot\nVexor\t4",
            "Quantity,Item\n9,Vexor",
            "Vexor x9",
        ] {
            let result = classify_validated(input, &types);
            assert!(!format!("{result:?}").contains("Private Pilot"));
            let ClipboardKind::Inventory(items) = result else {
                panic!("expected inventory");
            };
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].quantity, 9);
        }
        assert_eq!(
            classify_validated("Vexor\t5\nUnknown\t4", &types),
            ClipboardKind::Ignored
        );
    }

    #[test]
    fn shopping_interchange_mixed_scan_validates_nonships_only_against_static_inventory() {
        let types = fixture_types();
        let mut resolver = NameResolver::new();
        resolver.install_static(
            [
                (41, "Stargate"),
                (42, "Station"),
                (43, "Wormhole"),
                (44, "Wreck"),
            ]
            .map(|(id, name)| (id, name.to_owned()))
            .into(),
            Default::default(),
        );
        resolver.insert_with_category(45, "Pilot".into(), "character".into());
        let classify = |text| {
            classify_with_resolver(
                text,
                TriggerSource::PassivePoll,
                &types,
                &mut LocalPilotState::default(),
                &resolver,
            )
        };
        let mixed = "587\tScout\tRifter\t2 km\n41\tGate\tSTARGATE\t5 AU\n42\tDock\tStation\t-\n43\tHole\tWormhole\t100 m\n44\tDebris\tWreck\t2 km\n626\tWing\tVexor\t1 AU";
        let ClipboardKind::DirectionalScan(scan) = classify(mixed) else {
            panic!("expected a mixed directional scan");
        };
        assert_eq!(
            (scan.on_grid, scan.off_grid, scan.other_contacts),
            (1, 1, 4)
        );
        assert_eq!(scan.hulls.len(), 2);
        for invalid in ["41\tGate\tWreck\t1 km", "45\tShip\tPilot\t1 km"] {
            assert_eq!(classify(invalid), ClipboardKind::Ignored);
        }
    }

    #[test]
    fn shopping_interchange_recognizes_valid_scan_tables() {
        let types = fixture_types();
        assert_eq!(
            classify_validated("587\tPrivate Ship Name\tRifter\t1 km", &types).variant_name(),
            "DirectionalScan"
        );
        assert_eq!(
            classify_validated("abc-123\tCosmic Signature\tWormhole", &types).variant_name(),
            "ProbeScan"
        );
    }

    #[test]
    fn shopping_interchange_ignores_oversized_fits() {
        let types = fixture_types();
        assert!(within_limits(&"\n".repeat(MAX_PASTE_ROWS)));
        assert!(!within_limits(&"\n".repeat(MAX_PASTE_ROWS + 1)));
        assert!(within_limits(&"é".repeat(MAX_PASTE_BYTES / 2)));
        assert!(!within_limits(&"é".repeat(MAX_PASTE_BYTES / 2 + 1)));
        let too_many_rows = format!("[Rifter, Fit]\n{}", "\n".repeat(5_000));
        let too_many_bytes = format!("[Rifter, Fit]\n{}", " ".repeat(512 * 1024));
        for paste in [too_many_rows, too_many_bytes] {
            assert_eq!(classify_validated(&paste, &types), ClipboardKind::Ignored);
        }
    }

    #[test]
    fn validated_fixtures_have_full_precision() {
        let types = fixture_types();
        let cases: Vec<(&str, ClipboardKind)> = vec![
            (
                "[Rifter, Brawl]\n200mm AutoCannon I\n[Empty Low slot]\n",
                ClipboardKind::EftFit {
                    ship: "Rifter".into(),
                },
            ),
            (
                "[Vexor, Drone Boat]\n",
                ClipboardKind::EftFit {
                    ship: "Vexor".into(),
                },
            ),
            (
                "\t[Rifter, Brawl]\t\n",
                ClipboardKind::EftFit {
                    ship: "Rifter".into(),
                },
            ),
            (
                "fitting:587:2001;1::",
                ClipboardKind::ShipDna {
                    ship: "Rifter".into(),
                },
            ),
            (
                "587:2001;1::",
                ClipboardKind::ShipDna {
                    ship: "Rifter".into(),
                },
            ),
            (
                "Veldspar\t10000\t1000 m3\t5 km\nScordite\t5000\t750 m3\t7 km\n",
                ClipboardKind::SurveyScan { rows: 2 },
            ),
            (
                "Pyroxeres\t12,345\t1,234.5 m3\t10 km",
                ClipboardKind::SurveyScan { rows: 1 },
            ),
            // Negatives: everyday text must be Ignored (P1-2).
            ("10:15:30", ClipboardKind::Ignored),
            ("8080:80", ClipboardKind::Ignored),
            ("[1, 2, 3]", ClipboardKind::Ignored),
            ("[\"a\", \"b\"]", ClipboardKind::Ignored),
            ("[Alice, Bob]", ClipboardKind::Ignored),
            ("Rent\t1200\t2026", ClipboardKind::Ignored),
            ("SSN\t123\t45", ClipboardKind::Ignored),
            ("hello world, just chatting", ClipboardKind::Ignored),
            ("[Empty Low slot]", ClipboardKind::Ignored),
            ("[Rifter]", ClipboardKind::Ignored),
            ("[Rifter, ]", ClipboardKind::Ignored),
            ("https://example.com/fit/587:11577", ClipboardKind::Ignored),
            ("fitting:abc:11577::", ClipboardKind::Ignored),
            ("587:notanumber::", ClipboardKind::Ignored),
            ("Veldspar,10000,1000", ClipboardKind::Ignored),
            ("12:30:45 timestamp text", ClipboardKind::Ignored),
            ("", ClipboardKind::Ignored),
            ("{\"fit\": 587}", ClipboardKind::Ignored),
            ("name\tvalue\nfoo\tbar", ClipboardKind::Ignored),
            // Unknown hull / unknown ore never validate.
            ("[NoSuchShip, Fit]\n", ClipboardKind::Ignored),
            ("999999:2001;1::", ClipboardKind::Ignored),
            ("Unobtainium\t100\t10 m3\t1 km", ClipboardKind::Ignored),
        ];
        assert!(cases.len() >= 12);
        for (input, expected) in cases {
            assert_eq!(
                classify_validated(input, &types),
                expected,
                "input variant mismatch"
            );
        }
    }

    #[test]
    fn eft_carries_only_sde_resolved_hull_name() {
        let types = fixture_types();
        // The user's fit name ("Secret Brawl Name") must not survive.
        let kind = classify_validated("[Rifter, Secret Brawl Name]\n", &types);
        assert_eq!(
            kind,
            ClipboardKind::EftFit {
                ship: "Rifter".into()
            }
        );
        assert!(!format!("{kind:?}").contains("Secret"));
    }

    #[test]
    fn survey_requires_known_ore_and_numeric_columns() {
        let types = fixture_types();
        assert_eq!(
            classify_validated("a,b,c\n1,2,3", &types),
            ClipboardKind::Ignored
        );
        assert!(matches!(
            classify_validated("Veldspar\t100\t10 m3\t1 km", &types),
            ClipboardKind::SurveyScan { rows: 1 }
        ));
        // One bad row poisons the whole paste.
        assert_eq!(
            classify_validated("Veldspar\t100\t10 m3\t1 km\nRent\t5\t6\t7", &types),
            ClipboardKind::Ignored
        );
    }

    #[test]
    fn bundled_catalogue_recognizes_real_rifter_and_veldspar() {
        let types = FittingTypes::load_bundled().expect("bundled catalogue loads");
        assert_eq!(
            classify_validated("[Rifter, Brawl]\n", &types),
            ClipboardKind::EftFit {
                ship: "Rifter".into()
            }
        );
        assert!(matches!(
            classify_validated("587:486;1::", &types),
            ClipboardKind::ShipDna { .. }
        ));
        assert!(matches!(
            classify_validated("Veldspar\t10000\t1000 m3\t5 km", &types),
            ClipboardKind::SurveyScan { rows: 1 }
        ));
        for negative in [
            "10:15:30",
            "8080:80",
            "[1, 2, 3]",
            "[\"a\", \"b\"]",
            "[Alice, Bob]",
            "Rent\t1200\t2026",
            "SSN\t123\t45",
        ] {
            assert_eq!(
                classify_validated(negative, &types),
                ClipboardKind::Ignored,
                "bundled negative must be Ignored"
            );
        }
    }
}
