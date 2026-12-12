//! Validated in-memory scan summaries. Clipboard display names never survive classification.

use std::collections::{hash_map::RandomState, BTreeMap, HashSet};
use std::fmt;
use std::hash::BuildHasher;

use crate::exploration::notebook::{parse_probe_scan, ParsedScanRow, SignatureType};
use crate::mining::survey_scanner::{distance_to_km, parse_localized_number};
use crate::names::fitting_types::{normalize_type_name, FittingType, FittingTypes};
use crate::names::NameResolver;

const CATEGORY_SHIP: i64 = 6;
const ON_GRID_KM: f64 = 10_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HullClass {
    Capital,
    Subcapital,
    Logistics,
    Recon,
    Interdictor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectionalHull {
    pub name: String,
    pub class: HullClass,
    pub on_grid: usize,
    pub off_grid: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DirectionalScan {
    /// Number of ships on and off grid. Other contacts are counted separately.
    pub on_grid: usize,
    pub off_grid: usize,
    pub other_contacts: usize,
    /// Sum of the catalogue base masses across ships, absent if a hull mass is unavailable.
    pub estimated_mass_kg: Option<f64>,
    pub hulls: Vec<DirectionalHull>,
}

fn hull_class(hull: &FittingType) -> HullClass {
    if let Some(group_id) = hull.group_id {
        return match group_id {
            30 | 485 | 513 | 547 | 659 | 883 | 902 | 1538 | 4594 | 5120 => HullClass::Capital,
            832 | 1527 => HullClass::Logistics,
            833 | 906 => HullClass::Recon,
            541 | 894 => HullClass::Interdictor,
            _ => HullClass::Subcapital,
        };
    }

    // The fitting extract omits hull group IDs. These are its ship types
    // from the specialized invGroups above, joined through the tracked
    // static-data sources at scripts/sde/invTypes.csv.bz2 and invGroups.csv.bz2.
    match hull.type_id {
        671 | 3514 | 3764 | 11567 | 19720 | 19722 | 19724 | 19726 | 20183 | 20185 | 20187
        | 20189 | 22852 | 23757 | 23773 | 23911 | 23913 | 23915 | 23917 | 23919 | 24483 | 28352
        | 28844 | 28846 | 28848 | 28850 | 34328 | 37604 | 37605 | 37606 | 37607 | 42124 | 42125
        | 42126 | 42241 | 42242 | 42243 | 45645 | 45647 | 45649 | 52907 | 73787 | 73790 | 73792
        | 73793 | 77281 | 77283 | 77284 | 77288 | 78576 | 81040 | 87381 => HullClass::Capital,
        11978 | 11985 | 11987 | 11989 | 32790 | 37457 | 37458 | 37459 | 37460 | 42245 | 49713 => {
            HullClass::Logistics
        }
        11957 | 11959 | 11961 | 11963 | 11965 | 11969 | 11971 | 20125 | 33395 | 33675 | 44995
        | 45531 | 48635 | 85229 => HullClass::Recon,
        11995 | 12013 | 12017 | 12021 | 22452 | 22456 | 22460 | 22464 | 35781 | 60764 => {
            HullClass::Interdictor
        }
        _ => HullClass::Subcapital,
    }
}

fn distance_on_grid(field: &str) -> Option<bool> {
    let field = field.trim();
    if field == "-" {
        return Some(false);
    }
    let (unit, number) = ["AU", "km", "m"]
        .into_iter()
        .find_map(|unit| field.strip_suffix(unit).map(|number| (unit, number.trim())))?;
    if !valid_grouped_number(number) {
        return None;
    }
    let value = parse_localized_number(number)?;
    Some(unit != "AU" && distance_to_km(value, Some(unit)) <= ON_GRID_KM)
}

fn valid_grouped_number(number: &str) -> bool {
    fn digits(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
    }

    let whole = if let Some((whole, decimal)) = number.split_once('.') {
        if !digits(decimal) {
            return false;
        }
        whole
    } else {
        number
    };
    if digits(whole) {
        return true;
    }
    let mut groups = whole.split([',', ' ', '\u{a0}']);
    groups
        .next()
        .is_some_and(|first| digits(first) && first.len() <= 3)
        && groups.all(|group| digits(group) && group.len() == 3)
}

pub(super) fn directional_scan(
    text: &str,
    types: &FittingTypes,
    resolver: &NameResolver,
) -> Option<DirectionalScan> {
    let mut hulls = BTreeMap::new();
    let mut on_grid = 0;
    let mut off_grid = 0;
    let mut other_contacts = 0;
    let mut estimated_mass_kg = Some(0.0);
    for line in nonblank_lines(text) {
        let mut cells = line.split('\t').map(str::trim);
        let type_id = cells.next()?.parse().ok()?;
        let display_name = cells.next()?;
        let type_name = cells.next()?;
        let nearby = distance_on_grid(cells.next()?)?;
        if display_name.is_empty() || cells.next().is_some() {
            return None;
        }
        let row = types.lookup_by_id(type_id);
        let expected = row
            .map(|r| r.name.as_str())
            .or_else(|| resolver.static_inventory_name(type_id))?;
        if normalize_type_name(type_name) != normalize_type_name(expected) {
            return None;
        }
        let Some(row) = row.filter(|r| r.category_id == CATEGORY_SHIP) else {
            other_contacts += 1;
            continue;
        };
        let hull = hulls.entry(&row.name).or_insert_with(|| DirectionalHull {
            name: row.name.clone(),
            class: hull_class(row),
            on_grid: 0,
            off_grid: 0,
        });
        if nearby {
            on_grid += 1;
            hull.on_grid += 1;
        } else {
            off_grid += 1;
            hull.off_grid += 1;
        }
        estimated_mass_kg = estimated_mass_kg
            .zip(row.mass.filter(|mass| mass.is_finite() && *mass > 0.0))
            .map(|(total, mass)| total + mass)
            .filter(|total| total.is_finite());
    }
    (on_grid + off_grid + other_contacts > 0).then(|| DirectionalScan {
        on_grid,
        off_grid,
        other_contacts,
        estimated_mass_kg,
        hulls: hulls.into_values().collect(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalPilotDelta {
    pub pilots: usize,
    pub joined: usize,
    pub left: usize,
}

/// A keyed set of pilot-name hashes for the active character and solar system.
/// The application clears this baseline when that context changes.
#[derive(Default)]
pub struct LocalPilotState {
    hasher: RandomState,
    previous: HashSet<u64>,
}

impl fmt::Debug for LocalPilotState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalPilotState").finish_non_exhaustive()
    }
}

impl LocalPilotState {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn update(&mut self, text: &str, explicit_paste: bool) -> Option<LocalPilotDelta> {
        let mut pilots = HashSet::new();
        for line in nonblank_lines(text) {
            let name = line.trim();
            if !pilot_name(name, explicit_paste) {
                return None;
            }
            pilots.insert(self.hasher.hash_one(name.to_ascii_lowercase()));
        }
        // A bare word on the general hotkey is too ambiguous to start a baseline.
        if pilots.is_empty() || (!explicit_paste && pilots.len() == 1 && self.previous.is_empty()) {
            return None;
        }
        let delta = LocalPilotDelta {
            pilots: pilots.len(),
            joined: pilots.difference(&self.previous).count(),
            left: self.previous.difference(&pilots).count(),
        };
        self.previous = pilots;
        Some(delta)
    }
}

fn pilot_name(name: &str, explicit_paste: bool) -> bool {
    (3..=37).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && !name
            .split_once(' ')
            .is_some_and(|(first, _)| first.eq_ignore_ascii_case("Bearer"))
        && name.matches(' ').count() <= 2
        && name.split(' ').all(|word| {
            word.starts_with(|c: char| {
                (explicit_paste && c.is_ascii_alphanumeric()) || c.is_ascii_uppercase()
            }) && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '\'' | '-'))
        })
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProbeScan {
    rows: Vec<ParsedScanRow>,
}

impl ProbeScan {
    pub fn rows(&self) -> &[ParsedScanRow] {
        &self.rows
    }
}

pub(super) fn probe_scan(text: &str) -> Option<ProbeScan> {
    let mut has_signatures = false;
    for (index, line) in nonblank_lines(text).enumerate() {
        let mut cells = line.split('\t').map(str::trim);
        let code = cells.next()?;
        let group = cells.next()?;
        if index == 0 && code.eq_ignore_ascii_case("ID") && group.eq_ignore_ascii_case("Group") {
            if cells.count() > 4 {
                return None;
            }
            continue;
        }
        if !group.eq_ignore_ascii_case("Cosmic Signature")
            && !group.eq_ignore_ascii_case("Cosmic Anomaly")
        {
            return None;
        }
        if let Some(signal) = cells.nth(2).filter(|cell| !cell.is_empty()) {
            let percent = signal
                .strip_suffix('%')
                .unwrap_or(signal)
                .trim()
                .parse::<f64>()
                .ok()?;
            if !(0.0..=100.0).contains(&percent) {
                return None;
            }
        }
        if let Some(distance) = cells.next().filter(|cell| !cell.is_empty()) {
            distance_on_grid(distance)?;
        }
        if cells.next().is_some() {
            return None;
        }
        has_signatures = true;
    }
    if !has_signatures {
        return None;
    }
    let mut parsed = parse_probe_scan(text).ok()?;
    if !parsed.diagnostics.is_empty() {
        return None;
    }
    let mut signature_ids = HashSet::new();
    for row in &mut parsed.rows {
        if !signature_ids.insert(row.signature_id.as_str()) {
            return None;
        }
        row.group = if row.group.eq_ignore_ascii_case("Cosmic Signature") {
            "Cosmic Signature".into()
        } else {
            "Cosmic Anomaly".into()
        };
        row.type_label = match row.signature_type {
            SignatureType::Unknown => "",
            SignatureType::Wormhole => "Wormhole",
            SignatureType::Data => "Data Site",
            SignatureType::Relic => "Relic Site",
            SignatureType::Gas => "Gas Site",
            SignatureType::Combat => "Combat Site",
            SignatureType::Ore => "Ore Site",
        }
        .into();
        row.name = None;
    }
    Some(ProbeScan { rows: parsed.rows })
}

fn nonblank_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::clipboard::{classify_triggered, ClipboardKind, TriggerSource};

    #[test]
    fn shopping_interchange_directional_scan_checks_types_and_sums_catalogue_mass() {
        let types = FittingTypes::shared_bundled().unwrap();
        let text = concat!(
            "587\tprivate name\tRifter\t10,000 km\n",
            "587\tprivate name\tRifter\t10,000,001 m\n",
            "11987\tprivate name\tGuardian\t2.5 AU\n",
            "11957\tprivate name\tFalcon\t-\n",
            "22456\tprivate name\tSabre\t500 m\n",
            "23757\tprivate name\tArchon\t-\n",
            "486\tprivate name\t200mm AutoCannon I\t-\n",
        );
        let scan = directional_scan(text, &types, &NameResolver::new())
            .expect("valid static-data-backed scan");
        assert_eq!(
            (scan.on_grid, scan.off_grid, scan.other_contacts),
            (2, 4, 1)
        );
        let expected_mass = [587, 587, 11987, 11957, 22456, 23757]
            .iter()
            .map(|id| types.lookup_by_id(*id).unwrap().mass.unwrap())
            .sum();
        assert_eq!(scan.estimated_mass_kg, Some(expected_mass));
        assert_eq!(
            scan.hulls.iter().map(|hull| hull.class).collect::<Vec<_>>(),
            vec![
                HullClass::Capital,
                HullClass::Recon,
                HullClass::Logistics,
                HullClass::Subcapital,
                HullClass::Interdictor,
            ]
        );
        assert!(!format!("{scan:?}").contains("private name"));

        let mut local = LocalPilotState::default();
        for invalid in [
            "587\tPrivate Name\tVexor\t1 km",
            "999999999\tPrivate Name\tRifter\t1 km",
            "587\tPrivate Name\tRifter\t1 parsec",
            "587\tPrivate Name\tRifter\tNaN km",
            "587\tPrivate Name\tRifter\t1,2,3 km",
            "587\tPrivate Name\tRifter\t-1 km",
            "587\tPrivate Name\tRifter\t1 km\t",
        ] {
            assert_eq!(
                classify_triggered(invalid, TriggerSource::PassivePoll, &types, &mut local),
                ClipboardKind::Ignored
            );
        }
    }

    #[test]
    fn shopping_interchange_local_changes_require_an_explicit_trigger() {
        let types = FittingTypes::default();
        let mut local = LocalPilotState::default();
        let baseline = "Pilot One\nPilot Two\nPilot Two";
        assert_eq!(
            classify_triggered(baseline, TriggerSource::PassivePoll, &types, &mut local),
            ClipboardKind::Ignored
        );
        assert_eq!(
            classify_triggered(baseline, TriggerSource::OnDemandHotkey, &types, &mut local),
            ClipboardKind::LocalPilots(LocalPilotDelta {
                pilots: 2,
                joined: 2,
                left: 0
            })
        );
        let next = "pilot two\r\npilot three";
        assert_eq!(
            classify_triggered(next, TriggerSource::ExplicitIntelPaste, &types, &mut local),
            ClipboardKind::LocalPilots(LocalPilotDelta {
                pilots: 2,
                joined: 1,
                left: 1
            })
        );
        assert_eq!(
            classify_triggered(
                "Pilot Two",
                TriggerSource::OnDemandHotkey,
                &types,
                &mut local
            ),
            ClipboardKind::LocalPilots(LocalPilotDelta {
                pilots: 1,
                joined: 0,
                left: 1
            })
        );
        local.clear();
        assert_eq!(
            classify_triggered(
                "Pilot Two",
                TriggerSource::OnDemandHotkey,
                &types,
                &mut local
            ),
            ClipboardKind::Ignored
        );
    }

    #[test]
    fn shopping_interchange_probe_scan_retains_only_validated_fields() {
        let types = FittingTypes::default();
        let mut local = LocalPilotState::default();
        let text = concat!(
            "\u{feff}ID\tGroup\tType\tName\tSignal Strength\tDistance\r\n",
            "abc-123\tcosmic signature\twormhole\tprivate text\t85.4%\t1.5 AU\r\n",
            "xyz-987\tCosmic Anomaly\r\n",
            "def-456\tCosmic Signature\tprivate type\tprivate name\t\t\r\n",
        );
        let ClipboardKind::ProbeScan(scan) =
            classify_triggered(text, TriggerSource::PassivePoll, &types, &mut local)
        else {
            panic!("valid Probe Scanner table was not recognized");
        };
        assert_eq!(scan.rows().len(), 3);
        assert_eq!(scan.rows()[0].signature_id, "ABC-123");
        assert_eq!(scan.rows()[0].group, "Cosmic Signature");
        assert_eq!(scan.rows()[0].signature_type, SignatureType::Wormhole);
        assert_eq!(scan.rows()[0].signal_percent, Some(85.4));
        assert!(scan.rows().iter().all(|row| row.name.is_none()));
        assert!(!format!("{scan:?}").contains("private"));

        for invalid in [
            "ABC-123\tCosmic Signature\tWormhole\t\t101%",
            "ABC-123\tCosmic Signature\tWormhole\t\tInf",
            "ABC-123\tCosmic Signature\tWormhole\t\t80%\tbogus distance",
            "ABC-123\tCosmic Signature\tWormhole\t\t80%\t1 km\t",
            "ABC-123\tCosmic Signature\nabc-123\tCosmic Signature",
            "ABC-123\tCosmic Signature\nINVALID\tCosmic Signature",
            "ABC-123\tsecret group",
        ] {
            assert_eq!(
                classify_triggered(invalid, TriggerSource::PassivePoll, &types, &mut local),
                ClipboardKind::Ignored
            );
        }
    }
}
