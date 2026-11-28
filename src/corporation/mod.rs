//! Corporation workspace domain (card #649): grant-fenced
//! authority, exact-decimal money, and Equinox fuel clocks.
//!
//! The governing contracts are `docs/specs/corporation-module.md`
//! (§4.4 fuel, §4.5 wallet arithmetic, §5.2 endpoints/scopes,
//! §5.3 offline lease + revocation) and its architecture sibling.
//! This module is pure plus repository access: widgets render its
//! results and contain no permission, fuel, or accounting
//! formulas. Every private read is owned by the ACTIVE character
//! and its current grant generation; another character's grant
//! or cache never unlocks a panel.

pub mod authority;
pub mod fuel_clocks;

use serde::{Deserialize, Serialize};

use crate::config::EveConfig;
use crate::esi::models::*;

/// ISK in integer minor units (hundredths). Corporation money is
/// `i128` end-to-end (corporation-module.md §4.5): the ESI JSON
/// numeric lexeme is parsed losslessly into hundredths (see
/// [`parse_isk_minor_lexeme`]), summed exactly, and formatted
/// only at display. No `f32`/`f64` ever carries a balance.
pub type IskMinor = i128;

/// Maximum accepted magnitude, in minor units, for one parsed
/// ESI amount (10^18 ISK). Anything above it is a malformed
/// payload, never a value to clamp silently.
pub const MAX_ISK_MINOR: IskMinor = 100_000_000_000_000_000_000;

/// Parse one ESI decimal-money lexeme into hundredths, lossless.
///
/// Accepts the JSON number grammar (`-? int frac? exp?`). The
/// coefficient is bounded BEFORE expansion: at most 38 digits,
/// absolute exponent at most 30, scaled magnitude at most
/// [`MAX_ISK_MINOR`]; anything else is `None`, so a hostile
/// `1e999999999` is a typed invalid payload, not an allocation.
/// Beyond two decimals the remainder rounds half away from
/// zero (spec §4.5 display rule, applied once at ingestion).
pub fn parse_isk_minor_lexeme(lexeme: &str) -> Option<IskMinor> {
    let text = lexeme.trim();
    if text.is_empty() || text.len() > 64 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let negative = bytes.first() == Some(&b'-');
    if negative || bytes.first() == Some(&b'+') {
        index += 1;
    }
    let mut coefficient: i128 = 0;
    let mut coefficient_digits = 0usize;
    let mut exponent: i32 = 0;
    let mut saw_digit = false;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        saw_digit = true;
        coefficient_digits += 1;
        if coefficient_digits > 38 {
            return None;
        }
        coefficient = coefficient
            .checked_mul(10)?
            .checked_add(i128::from(bytes[index] - b'0'))?;
        index += 1;
    }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        let frac_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            saw_digit = true;
            coefficient_digits += 1;
            if coefficient_digits > 38 {
                return None;
            }
            coefficient = coefficient
                .checked_mul(10)?
                .checked_add(i128::from(bytes[index] - b'0'))?;
            exponent -= 1;
            index += 1;
        }
        if index == frac_start {
            return None;
        }
    }
    if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
        index += 1;
        let exp_negative = index < bytes.len() && bytes[index] == b'-';
        if index < bytes.len() && (bytes[index] == b'-' || bytes[index] == b'+') {
            index += 1;
        }
        let mut exp_value: i32 = 0;
        let mut exp_digits = 0usize;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            exp_digits += 1;
            if exp_digits > 3 {
                return None;
            }
            exp_value = exp_value * 10 + i32::from(bytes[index] - b'0');
            index += 1;
        }
        if exp_digits == 0 || exp_value > 30 {
            return None;
        }
        exponent += if exp_negative { -exp_value } else { exp_value };
    }
    if !saw_digit || index != bytes.len() {
        return None;
    }
    // Value = coefficient * 10^exponent ISK; minor = value * 100.
    let shift = exponent + 2;
    let minor = if shift >= 0 {
        let mut scaled = coefficient;
        for _ in 0..shift {
            scaled = scaled.checked_mul(10)?;
        }
        scaled
    } else {
        // Divide with half-away-from-zero on the remainder.
        let mut divisor: i128 = 1;
        for _ in 0..(-shift) {
            divisor = divisor.checked_mul(10)?;
        }
        let quotient = coefficient / divisor;
        let remainder = coefficient % divisor;
        if remainder * 2 >= divisor {
            quotient + 1
        } else {
            quotient
        }
    };
    if minor > MAX_ISK_MINOR {
        return None;
    }
    Some(if negative { -minor } else { minor })
}

/// Parse an ISK amount from a `serde_json::Number`, preserving
/// the source lexeme (requires `arbitrary_precision`).
pub fn isk_minor_from_number(number: &serde_json::Number) -> Option<IskMinor> {
    parse_isk_minor_lexeme(number.to_string().as_str())
}

/// Thousands-group a digit string (no sign, no fraction).
fn group_digits(digits: &str) -> String {
    let mut grouped = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    grouped
}

/// Format minor units for display: two decimals, thousands
/// separators, sign preserved (`-1,234.05 ISK`). Display only;
/// all arithmetic stays in [`IskMinor`].
pub fn format_isk_minor(minor: IskMinor) -> String {
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    let whole = group_digits(&(abs / 100).to_string());
    format!("{sign}{whole}.{:02} ISK", abs % 100)
}

/// Parse an ESI RFC 3339 instant into unix seconds.
pub fn parse_esi_instant(text: &str) -> Option<i64> {
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(parsed.timestamp());
    }
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%SZ")
        .ok()
        .map(|naive| naive.and_utc().timestamp())
}

/// Format a signed countdown as `12d 04:31:05`, `04:31:05`, or
/// `-02:00:00` once passed. Pure; the UI adds the label.
pub fn format_countdown(seconds_remaining: i64) -> String {
    let sign = if seconds_remaining < 0 { "-" } else { "" };
    let abs = seconds_remaining.unsigned_abs();
    let days = abs / 86_400;
    let hours = (abs % 86_400) / 3_600;
    let minutes = (abs % 3_600) / 60;
    let seconds = abs % 60;
    if days > 0 {
        format!("{sign}{days}d {hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{sign}{hours:02}:{minutes:02}:{seconds:02}")
    }
}

/// One independently gated corporation capability: exactly one
/// panel, one ESI scope, one step-up group (spec §5.2). Order
/// matches `EveConfig::CORPORATION_STEPUP_GROUPS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CorpCapability {
    OwnRoles,
    OwnTitles,
    Standings,
    Membership,
    Tracking,
    CorpTitles,
    Divisions,
    CorpAssets,
    CorpStructures,
    CorpWallets,
}

impl CorpCapability {
    pub const ALL: [CorpCapability; 10] = [
        CorpCapability::OwnRoles,
        CorpCapability::OwnTitles,
        CorpCapability::Standings,
        CorpCapability::Membership,
        CorpCapability::Tracking,
        CorpCapability::CorpTitles,
        CorpCapability::Divisions,
        CorpCapability::CorpAssets,
        CorpCapability::CorpStructures,
        CorpCapability::CorpWallets,
    ];

    /// Stable storage key in `corp_cache.capability` /
    /// `corp_revocations.capability`.
    pub fn storage_key(&self) -> &'static str {
        match self {
            CorpCapability::OwnRoles => "own_roles",
            CorpCapability::OwnTitles => "own_titles",
            CorpCapability::Standings => "standings",
            CorpCapability::Membership => "membership",
            CorpCapability::Tracking => "tracking",
            CorpCapability::CorpTitles => "corp_titles",
            CorpCapability::Divisions => "divisions",
            CorpCapability::CorpAssets => "corp_assets",
            CorpCapability::CorpStructures => "corp_structures",
            CorpCapability::CorpWallets => "corp_wallets",
        }
    }

    pub fn from_storage_key(key: &str) -> Option<CorpCapability> {
        CorpCapability::ALL
            .into_iter()
            .find(|capability| capability.storage_key() == key)
    }

    /// Human panel title. Sentence case (UI skill).
    pub fn label(&self) -> &'static str {
        match self {
            CorpCapability::OwnRoles => "My roles",
            CorpCapability::OwnTitles => "My titles",
            CorpCapability::Standings => "My NPC standings",
            CorpCapability::Membership => "Member roster",
            CorpCapability::Tracking => "Member activity",
            CorpCapability::CorpTitles => "Corporation titles",
            CorpCapability::Divisions => "Division names",
            CorpCapability::CorpAssets => "Corporation assets",
            CorpCapability::CorpStructures => "Structures and fuel",
            CorpCapability::CorpWallets => "Division wallets",
        }
    }

    /// The single ESI scope this panel requires.
    pub fn scope(&self) -> &'static str {
        self.stepup_scopes()[0]
    }

    /// The single-scope step-up group for this panel. The match
    /// is exhaustive so a new capability cannot silently borrow
    /// another panel's group.
    pub fn stepup_scopes(&self) -> &'static [&'static str] {
        match self {
            CorpCapability::OwnRoles => EveConfig::CORP_OWN_ROLES_SCOPES,
            CorpCapability::OwnTitles => EveConfig::CORP_OWN_TITLES_SCOPES,
            CorpCapability::Standings => EveConfig::CORP_STANDINGS_SCOPES,
            CorpCapability::Membership => EveConfig::CORP_MEMBERSHIP_SCOPES,
            CorpCapability::Tracking => EveConfig::CORP_TRACKING_SCOPES,
            CorpCapability::CorpTitles => EveConfig::CORP_TITLES_SCOPES,
            CorpCapability::Divisions => EveConfig::CORP_DIVISIONS_SCOPES,
            CorpCapability::CorpAssets => EveConfig::CORP_ASSETS_SCOPES,
            CorpCapability::CorpStructures => EveConfig::CORP_STRUCTURES_SCOPES,
            CorpCapability::CorpWallets => EveConfig::CORP_WALLETS_SCOPES,
        }
    }

    /// Whether the capability needs a resolved corporation id
    /// (management endpoints) rather than only the character id
    /// (self endpoints). NPC/closed restrictions apply to the
    /// management set only (design §3.3).
    pub fn needs_corporation(&self) -> bool {
        match self {
            CorpCapability::OwnRoles | CorpCapability::OwnTitles | CorpCapability::Standings => {
                false
            }
            CorpCapability::Membership
            | CorpCapability::Tracking
            | CorpCapability::CorpTitles
            | CorpCapability::Divisions
            | CorpCapability::CorpAssets
            | CorpCapability::CorpStructures
            | CorpCapability::CorpWallets => true,
        }
    }
}

/// One division wallet balance in exact minor units (1–7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpWalletDivisionBalance {
    pub division: u8,
    pub balance_minor: IskMinor,
}

/// Reduce raw ESI division balances to exact minor units.
/// Divisions outside 1–7 or conflicting duplicates fail the
/// whole publication (`None`); identical duplicates coalesce
/// (spec §4.5). A division absent from an otherwise valid
/// response stays absent here — unknown, never zero.
pub fn reduce_wallet_balances(raw: &[CorpWalletBalance]) -> Option<Vec<CorpWalletDivisionBalance>> {
    let mut by_division: [Option<IskMinor>; 8] = [None; 8];
    for row in raw {
        let division = usize::try_from(row.division).ok()?;
        if !(1..=7).contains(&division) {
            return None;
        }
        let minor = isk_minor_from_number(&row.balance)?;
        match by_division[division] {
            Some(existing) if existing != minor => return None,
            _ => by_division[division] = Some(minor),
        }
    }
    let balances: Vec<CorpWalletDivisionBalance> = (1..=7u8)
        .filter_map(|division| {
            by_division[usize::from(division)].map(|balance_minor| CorpWalletDivisionBalance {
                division,
                balance_minor,
            })
        })
        .collect();
    Some(balances)
}

/// Exact sum of the known division balances. `complete` is true
/// only with all seven divisions from one response; callers
/// label anything else a known-balances subtotal (spec R24).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalletTotal {
    pub minor: IskMinor,
    pub known_divisions: u8,
    pub complete: bool,
}

pub fn wallet_total(balances: &[CorpWalletDivisionBalance]) -> WalletTotal {
    let minor: IskMinor = balances.iter().map(|row| row.balance_minor).sum();
    let known = balances.len() as u8;
    WalletTotal {
        minor,
        known_divisions: known,
        complete: known == 7,
    }
}

/// Journal inflow/outflow/net in exact minor units (spec §4.5).
/// `None` amounts count as unknown, never zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JournalTotals {
    pub inflow_minor: IskMinor,
    pub outflow_minor: IskMinor,
    pub net_minor: IskMinor,
    pub unknown_amounts: usize,
}

pub fn journal_totals(amounts: impl Iterator<Item = Option<IskMinor>>) -> JournalTotals {
    let mut totals = JournalTotals::default();
    for amount in amounts {
        match amount {
            Some(value) if value > 0 => totals.inflow_minor += value,
            Some(value) if value < 0 => totals.outflow_minor += -value,
            Some(_) => {}
            None => totals.unknown_amounts += 1,
        }
    }
    totals.net_minor = totals.inflow_minor - totals.outflow_minor;
    totals
}

/// One panel's fetched payload, serialized verbatim into
/// `corp_cache.payload_json`. Money variants carry reduced
/// minor units only — raw ESI doubles never reach the cache.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PanelPayload {
    OwnRoles(CharacterRoles),
    OwnTitles(Vec<CharacterTitleRef>),
    Standings(Vec<Standing>),
    Membership(Vec<i64>),
    Tracking(Vec<CorpMemberTracking>),
    CorpTitles(Vec<CorpTitle>),
    Divisions(CorpDivisions),
    CorpAssets(Vec<AssetItem>),
    CorpStructures(Vec<CorpStructure>),
    CorpWallets(Vec<CorpWalletDivisionBalance>),
}

impl PanelPayload {
    /// The capability this payload belongs to. Exhaustive so a
    /// payload can never be stamped under the wrong key.
    pub fn capability(&self) -> CorpCapability {
        match self {
            PanelPayload::OwnRoles(_) => CorpCapability::OwnRoles,
            PanelPayload::OwnTitles(_) => CorpCapability::OwnTitles,
            PanelPayload::Standings(_) => CorpCapability::Standings,
            PanelPayload::Membership(_) => CorpCapability::Membership,
            PanelPayload::Tracking(_) => CorpCapability::Tracking,
            PanelPayload::CorpTitles(_) => CorpCapability::CorpTitles,
            PanelPayload::Divisions(_) => CorpCapability::Divisions,
            PanelPayload::CorpAssets(_) => CorpCapability::CorpAssets,
            PanelPayload::CorpStructures(_) => CorpCapability::CorpStructures,
            PanelPayload::CorpWallets(_) => CorpCapability::CorpWallets,
        }
    }

    /// Serialize for the fenced cache. `None` only on a
    /// serializer failure, which callers treat as a failed
    /// publication (no lease renewal).
    pub fn to_cache_json(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }

    /// Deserialize a cached payload. `None` on any shape drift:
    /// corrupt authority-adjacent data locks rather than
    /// authorizes (design §2.3).
    pub fn from_cache_json(text: &str) -> Option<PanelPayload> {
        serde_json::from_str(text).ok()
    }
}

/// One panel's rendered state: its access decision plus, when
/// allowed, the payload with dated provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct CorpPanelState {
    pub capability: CorpCapability,
    pub access: authority::AccessDecision,
    pub payload: Option<PanelPayload>,
    /// Unix seconds the payload was fetched (0 when none).
    pub fetched_at: i64,
    /// True when the payload came from the offline cache under
    /// a still-valid lease rather than a fresh fetch.
    pub from_cache: bool,
    /// Non-access fetch failure text for the panel (already
    /// free of raw EVE ids by the error types' contract).
    pub error: Option<String>,
}

impl CorpPanelState {
    pub fn locked(capability: CorpCapability, access: authority::AccessDecision) -> Self {
        Self {
            capability,
            access,
            payload: None,
            fetched_at: 0,
            from_cache: false,
            error: None,
        }
    }
}

/// Format a stored unix-seconds observation instant as a
/// dated UTC label (`2026-11-28 12:00 UTC`) for provenance
/// lines. Deterministic in demo mode because callers pass
/// anchor-derived instants. Out-of-range values render as
/// "unknown" rather than a fabricated date.
pub fn format_observed_at(unix_seconds: i64) -> String {
    match chrono::DateTime::<chrono::Utc>::from_timestamp(unix_seconds, 0) {
        Some(instant) if unix_seconds > 0 => instant.format("%Y-%m-%d %H:%M UTC").to_string(),
        _ => "unknown".to_string(),
    }
}

/// The whole workspace for one character: ten panels in
/// `CorpCapability::ALL` order. `character_id` stamps ownership
/// so the shell can drop a late landing whole on a switch.
#[derive(Debug, Clone, PartialEq)]
pub struct CorpWorkspaceData {
    pub character_id: i64,
    pub panels: Vec<CorpPanelState>,
    /// Observed Orbital Skyhooks (Equinox reagent silos),
    /// rendered by their dedicated card and never as fueled
    /// structures. Empty until a sovereignty data source (or
    /// the demo fixture) supplies observations.
    pub skyhooks: Vec<fuel_clocks::SkyhookObservation>,
}

impl CorpWorkspaceData {
    pub fn panel(&self, capability: CorpCapability) -> Option<&CorpPanelState> {
        self.panels
            .iter()
            .find(|panel| panel.capability == capability)
    }

    /// Earliest offline-lease expiry across panels that hold a
    /// payload, in unix seconds (`None` when nothing is loaded).
    pub fn earliest_lease_expiry(&self) -> Option<i64> {
        self.panels
            .iter()
            .filter_map(|panel| panel.access.lease_expires_at())
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isk_minor_parse_is_lossless_at_trillion_scale() {
        // 123,456,789,012,345.67 needs 17 significant digits; an
        // f64 intermediate (ulp 0.0156 at 1.2e14) cannot hold the
        // cents. The lexeme path must be exact: 0.00 drift.
        assert_eq!(
            parse_isk_minor_lexeme("123456789012345.67"),
            Some(12_345_678_901_234_567)
        );
        assert_eq!(
            parse_isk_minor_lexeme("1000000000000.01"),
            Some(100_000_000_000_001)
        );
        assert_eq!(parse_isk_minor_lexeme("-0.01"), Some(-1));
        assert_eq!(parse_isk_minor_lexeme("0"), Some(0));
        assert_eq!(parse_isk_minor_lexeme("1e6"), Some(100_000_000));
        // Half away from zero beyond two decimals.
        assert_eq!(parse_isk_minor_lexeme("0.005"), Some(1));
        assert_eq!(parse_isk_minor_lexeme("2.675"), Some(268));
        assert_eq!(parse_isk_minor_lexeme("-0.005"), Some(-1));
        // Hostile shapes are invalid, never clamped or expanded.
        assert_eq!(parse_isk_minor_lexeme("1e999999999"), None);
        assert_eq!(parse_isk_minor_lexeme("1e31"), None);
        assert_eq!(parse_isk_minor_lexeme("12.34.56"), None);
        assert_eq!(parse_isk_minor_lexeme("abc"), None);
        assert_eq!(parse_isk_minor_lexeme(""), None);
        assert_eq!(parse_isk_minor_lexeme("1e999"), None);
    }

    #[test]
    fn isk_minor_format_preserves_sign_and_cents() {
        assert_eq!(format_isk_minor(0), "0.00 ISK");
        assert_eq!(format_isk_minor(-1), "-0.01 ISK");
        assert_eq!(format_isk_minor(123_405), "1,234.05 ISK");
        assert_eq!(
            format_isk_minor(12_345_678_901_234_567),
            "123,456,789,012,345.67 ISK"
        );
    }

    #[test]
    fn wallet_reduction_rejects_conflicts_and_keeps_absent_unknown() {
        let number = |text: &str| text.parse::<serde_json::Number>().expect("number");
        let raw = vec![
            CorpWalletBalance {
                division: 1,
                balance: number("100.00"),
            },
            CorpWalletBalance {
                division: 1,
                balance: number("100.00"),
            },
            CorpWalletBalance {
                division: 3,
                balance: number("-50.25"),
            },
        ];
        let reduced = reduce_wallet_balances(&raw).expect("valid response reduces");
        assert_eq!(reduced.len(), 2, "identical duplicate coalesces");
        let total = wallet_total(&reduced);
        assert_eq!(total.minor, 4_975);
        assert_eq!(total.known_divisions, 2);
        assert!(!total.complete, "5 divisions absent stays partial");

        let conflict = vec![
            CorpWalletBalance {
                division: 2,
                balance: number("1.00"),
            },
            CorpWalletBalance {
                division: 2,
                balance: number("2.00"),
            },
        ];
        assert_eq!(reduce_wallet_balances(&conflict), None);
        let out_of_range = vec![CorpWalletBalance {
            division: 8,
            balance: number("1.00"),
        }];
        assert_eq!(reduce_wallet_balances(&out_of_range), None);
    }

    #[test]
    fn journal_totals_keep_nulls_unknown_not_zero() {
        let totals = journal_totals(vec![Some(1_000), Some(-250), None, Some(0)].into_iter());
        assert_eq!(totals.inflow_minor, 1_000);
        assert_eq!(totals.outflow_minor, 250);
        assert_eq!(totals.net_minor, 750);
        assert_eq!(totals.unknown_amounts, 1);
    }

    #[test]
    fn observed_at_format_is_dated_utc() {
        // 2026-11-28 12:00:00 UTC (the demo anchor instant).
        assert_eq!(format_observed_at(1_795_867_200), "2026-11-28 12:00 UTC");
        assert_eq!(format_observed_at(0), "unknown");
        assert_eq!(format_observed_at(-1), "unknown");
    }

    #[test]
    fn countdown_format_days_and_passed() {
        assert_eq!(format_countdown(90_061), "1d 01:01:01");
        assert_eq!(format_countdown(3_661), "01:01:01");
        assert_eq!(format_countdown(-3_600), "-01:00:00");
        assert_eq!(format_countdown(0), "00:00:00");
    }
}

/// Step-up scope contract (issue AC3): each of the ten
/// corporation scopes gates its own panel, none widens
/// `FIRST_AUTH_SCOPES`, and no group borrows another's scope.
#[cfg(test)]
mod stepup_scopes {
    use std::collections::HashSet;

    use super::*;
    use crate::config::EveConfig;

    #[test]
    fn ten_single_scope_groups_cover_ten_panels_exactly() {
        assert_eq!(EveConfig::CORPORATION_STEPUP_GROUPS.len(), 10);
        assert_eq!(CorpCapability::ALL.len(), 10);
        for (capability, group) in CorpCapability::ALL
            .into_iter()
            .zip(EveConfig::CORPORATION_STEPUP_GROUPS.iter())
        {
            assert_eq!(
                group.len(),
                1,
                "{} is a single-scope group",
                capability.label()
            );
            assert_eq!(
                capability.stepup_scopes(),
                *group,
                "{} maps to its configured group in order",
                capability.label()
            );
            assert_eq!(capability.scope(), group[0]);
        }
    }

    #[test]
    fn all_ten_scopes_are_disjoint_from_first_auth_and_each_other() {
        let first_auth: HashSet<&str> = EveConfig::FIRST_AUTH_SCOPES.iter().copied().collect();
        let flattened: Vec<&str> = EveConfig::CORPORATION_STEPUP_GROUPS
            .iter()
            .flat_map(|group| group.iter().copied())
            .collect();
        assert_eq!(flattened.len(), 10, "exactly ten scope strings");
        let unique: HashSet<&str> = flattened.iter().copied().collect();
        assert_eq!(unique.len(), 10, "no two panels share a scope string");
        for scope in &flattened {
            assert!(
                !first_auth.contains(scope),
                "corporation scope {scope} must never join first-auth"
            );
            assert!(
                scope.starts_with("esi-") && scope.ends_with(".v1"),
                "scope {scope} follows ESI spelling"
            );
        }
        // The exact ten strings from corporation-module.md §5.2.
        let expected: HashSet<&str> = [
            "esi-characters.read_corporation_roles.v1",
            "esi-characters.read_titles.v1",
            "esi-characters.read_standings.v1",
            "esi-corporations.read_corporation_membership.v1",
            "esi-corporations.track_members.v1",
            "esi-corporations.read_titles.v1",
            "esi-corporations.read_divisions.v1",
            "esi-assets.read_corporation_assets.v1",
            "esi-corporations.read_structures.v1",
            "esi-wallet.read_corporation_wallets.v1",
        ]
        .into_iter()
        .collect();
        assert_eq!(unique, expected);
    }

    #[test]
    fn every_capability_has_a_distinct_storage_key() {
        let keys: HashSet<&str> = CorpCapability::ALL
            .into_iter()
            .map(|capability| capability.storage_key())
            .collect();
        assert_eq!(keys.len(), 10);
        for capability in CorpCapability::ALL {
            assert_eq!(
                CorpCapability::from_storage_key(capability.storage_key()),
                Some(capability),
                "storage key round-trips for {}",
                capability.label()
            );
        }
        assert_eq!(CorpCapability::from_storage_key("director_all"), None);
    }
}
