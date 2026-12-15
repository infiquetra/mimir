//! Serde models for the Phase-1 ESI endpoint set. Field sets mirror the
//! Flutter models in `lib/core/network/esi_client.dart`; unknown ESI fields
//! are ignored. Older endpoint models default fields for partial payloads.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// The source module and attribute values returned for a rolled item.
/// Creator and mutation metadata and dogma effects are outside this model.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "DynamicItemFields")]
pub struct DynamicItem {
    source_type_id: i64,
    dogma_attributes: Vec<DynamicItemAttribute>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct DynamicItemAttribute {
    pub attribute_id: i64,
    pub value: f64,
}

#[derive(Deserialize)]
struct DynamicItemFields {
    source_type_id: i64,
    dogma_attributes: Vec<DynamicItemAttribute>,
}

impl TryFrom<DynamicItemFields> for DynamicItem {
    type Error = &'static str;

    fn try_from(fields: DynamicItemFields) -> Result<Self, Self::Error> {
        if fields.source_type_id <= 0 || fields.dogma_attributes.is_empty() {
            return Err("invalid dynamic item source type");
        }
        let mut attributes = HashSet::new();
        for attribute in &fields.dogma_attributes {
            if attribute.attribute_id <= 0 || !attribute.value.is_finite() {
                return Err("invalid dynamic item attribute");
            }
            if !attributes.insert(attribute.attribute_id) {
                return Err("duplicate dynamic item attribute");
            }
        }
        Ok(Self {
            source_type_id: fields.source_type_id,
            dogma_attributes: fields.dogma_attributes,
        })
    }
}

impl DynamicItem {
    pub fn source_type_id(&self) -> i64 {
        self.source_type_id
    }

    pub fn dogma_attributes(&self) -> &[DynamicItemAttribute] {
        &self.dogma_attributes
    }
}

impl fmt::Debug for DynamicItem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DynamicItem")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterPublicInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub corporation_id: i64,
    #[serde(default)]
    pub alliance_id: Option<i64>,
    #[serde(default)]
    pub birthday: String,
    #[serde(default)]
    pub bloodline_id: i64,
    #[serde(default)]
    pub race_id: i64,
    #[serde(default)]
    pub security_status: f64,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub faction_id: Option<i64>,
    #[serde(default)]
    pub gender: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Skill {
    #[serde(default)]
    pub skill_id: i64,
    #[serde(default)]
    pub active_skill_level: i32,
    #[serde(default)]
    pub trained_skill_level: i32,
    #[serde(default)]
    pub skillpoints_in_skill: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterSkills {
    #[serde(default)]
    pub skills: Vec<Skill>,
    #[serde(default)]
    pub total_sp: i64,
    #[serde(default)]
    pub unallocated_sp: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillQueueItem {
    #[serde(default)]
    pub skill_id: i64,
    #[serde(default)]
    pub finished_level: i32,
    #[serde(default)]
    pub queue_position: i32,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub finish_date: Option<String>,
    #[serde(default)]
    pub level_start_sp: Option<i64>,
    #[serde(default)]
    pub level_end_sp: Option<i64>,
    #[serde(default)]
    pub training_start_sp: Option<i64>,
}

impl SkillQueueItem {
    /// True for the head-of-queue item that has started training.
    pub fn is_training(&self) -> bool {
        self.queue_position == 0 && self.start_date.is_some()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterAttributes {
    #[serde(default)]
    pub charisma: i32,
    #[serde(default)]
    pub intelligence: i32,
    #[serde(default)]
    pub memory: i32,
    #[serde(default)]
    pub perception: i32,
    #[serde(default)]
    pub willpower: i32,
    #[serde(default)]
    pub bonus_remaps: Option<i32>,
    #[serde(default)]
    pub last_remap_date: Option<String>,
    #[serde(default)]
    pub accrued_remap_cooldown_date: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WalletJournalItem {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub amount: f64,
    #[serde(default)]
    pub balance: f64,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub ref_type: String,
    #[serde(default)]
    pub first_party_id: Option<i64>,
    #[serde(default)]
    pub second_party_id: Option<i64>,
    #[serde(default)]
    pub context_id: Option<i64>,
    #[serde(default)]
    pub context_id_type: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub tax: Option<f64>,
    #[serde(default)]
    pub tax_receiver_id: Option<i64>,
}

impl WalletJournalItem {
    pub fn is_income(&self) -> bool {
        self.amount >= 0.0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WalletTransactionItem {
    #[serde(default)]
    pub transaction_id: i64,
    #[serde(default)]
    pub journal_ref_id: i64,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub quantity: i64,
    #[serde(default)]
    pub unit_price: f64,
    #[serde(default)]
    pub is_buy: bool,
    #[serde(default)]
    pub is_personal: bool,
    #[serde(default)]
    pub client_id: i64,
    #[serde(default)]
    pub location_id: i64,
}

impl WalletTransactionItem {
    pub fn total_value(&self) -> f64 {
        self.unit_price * self.quantity as f64
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoyaltyPointItem {
    #[serde(default)]
    pub corporation_id: i64,
    #[serde(default)]
    pub loyalty_points: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterLocation {
    #[serde(default)]
    pub solar_system_id: i64,
    #[serde(default)]
    pub station_id: Option<i64>,
    #[serde(default)]
    pub structure_id: Option<i64>,
}

impl CharacterLocation {
    /// Station or structure the character is docked in, if any. Callers must
    /// resolve this ID to a name before display (never show the raw ID).
    pub fn docked_location_id(&self) -> Option<i64> {
        self.station_id.or(self.structure_id)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterShip {
    #[serde(default)]
    pub ship_item_id: i64,
    #[serde(default)]
    pub ship_name: String,
    #[serde(default)]
    pub ship_type_id: i64,
}

/// One ESI character mining ledger row (`GET /characters/{id}/mining/`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CharacterMiningEntry {
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub quantity: i64,
    #[serde(default)]
    pub solar_system_id: i64,
    #[serde(default)]
    pub type_id: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterOnline {
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub last_login: Option<String>,
    #[serde(default)]
    pub last_logout: Option<String>,
    #[serde(default)]
    pub logins: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JumpClone {
    #[serde(default)]
    pub jump_clone_id: i64,
    #[serde(default)]
    pub location_id: i64,
    #[serde(default)]
    pub location_type: String,
    #[serde(default)]
    pub implants: Vec<i64>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HomeLocation {
    #[serde(default)]
    pub location_id: i64,
    #[serde(default)]
    pub location_type: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterClones {
    #[serde(default)]
    pub jump_clones: Vec<JumpClone>,
    #[serde(default)]
    pub last_clone_jump_date: Option<String>,
    #[serde(default)]
    pub last_station_change_date: Option<String>,
    #[serde(default)]
    pub home_location: Option<HomeLocation>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Standing {
    #[serde(default)]
    pub from_id: i64,
    #[serde(default)]
    pub from_type: String,
    #[serde(default)]
    pub standing: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UniverseName {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub category: String,
}

/// One resolved entity inside a `POST /universe/ids/` response category.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UniverseIdEntry {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
}

/// `POST /universe/ids/` response: names grouped by category.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UniverseIds {
    #[serde(default)]
    pub characters: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub corporations: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub alliances: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub factions: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub inventory_types: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub regions: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub constellations: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub systems: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub planets: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub stargates: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub stars: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub stations: Vec<UniverseIdEntry>,
    #[serde(default)]
    pub agents: Vec<UniverseIdEntry>,
}

impl UniverseIds {
    /// Flatten every category into `UniverseName` rows with `category` set
    /// to the ESI category name, so callers treat `/ids/` like `/names/`.
    pub fn flatten(&self) -> Vec<UniverseName> {
        let groups: [(&str, &Vec<UniverseIdEntry>); 13] = [
            ("character", &self.characters),
            ("corporation", &self.corporations),
            ("alliance", &self.alliances),
            ("faction", &self.factions),
            ("inventory_type", &self.inventory_types),
            ("region", &self.regions),
            ("constellation", &self.constellations),
            ("solar_system", &self.systems),
            ("planet", &self.planets),
            ("stargate", &self.stargates),
            ("star", &self.stars),
            ("station", &self.stations),
            ("agent", &self.agents),
        ];
        let mut out = Vec::new();
        for (category, entries) in groups {
            for e in entries {
                out.push(UniverseName {
                    id: e.id,
                    name: e.name.clone(),
                    category: category.to_string(),
                });
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StationInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub system_id: i64,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub owner: Option<i64>,
    #[serde(default)]
    pub race_id: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StructureInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub solar_system_id: i64,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub owner_id: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CorporationInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub ticker: String,
    #[serde(default)]
    pub member_count: i64,
    #[serde(default)]
    pub alliance_id: Option<i64>,
    #[serde(default)]
    pub ceo_id: Option<i64>,
    #[serde(default)]
    pub tax_rate: Option<f64>,
}

/// A zero JSON number for `#[serde(default = ...)]` on the exact
/// money fields below (card #649). Balances stay
/// `serde_json::Number` so `arbitrary_precision` preserves the
/// source lexeme for the lossless minor-unit reduction.
fn zero_number() -> serde_json::Number {
    serde_json::Number::from(0)
}

/// `GET /characters/{id}/roles/` — the character's OWN reported
/// corporation roles. General/HQ/Base/Other stay separate sets;
/// they are role evidence, never an endpoint authorization
/// (corporation-module.md §4.2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CharacterRoles {
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub roles_at_hq: Vec<String>,
    #[serde(default)]
    pub roles_at_base: Vec<String>,
    #[serde(default)]
    pub roles_at_other: Vec<String>,
}

/// `GET /characters/{id}/titles/` — one own title assignment.
/// The display name comes only from the separately gated
/// corporation title definitions; the id is never rendered.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CharacterTitleRef {
    #[serde(default)]
    pub title_id: i64,
}

/// `GET /corporations/{id}/roles/` — one member's role sets,
/// including the separately meaningful grantable sets, which
/// never prove assigned authority by themselves (spec §4.2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpMemberRoles {
    #[serde(default)]
    pub character_id: i64,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub grantable_roles: Vec<String>,
    #[serde(default)]
    pub roles_at_hq: Vec<String>,
    #[serde(default)]
    pub grantable_roles_at_hq: Vec<String>,
    #[serde(default)]
    pub roles_at_base: Vec<String>,
    #[serde(default)]
    pub grantable_roles_at_base: Vec<String>,
    #[serde(default)]
    pub roles_at_other: Vec<String>,
    #[serde(default)]
    pub grantable_roles_at_other: Vec<String>,
}

/// `GET /corporations/{id}/membertracking/` — reported activity.
/// Timestamps are historical observations, never live presence.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpMemberTracking {
    #[serde(default)]
    pub character_id: i64,
    #[serde(default)]
    pub base_id: Option<i64>,
    #[serde(default)]
    pub location_id: Option<i64>,
    #[serde(default)]
    pub logoff_date: Option<String>,
    #[serde(default)]
    pub logon_date: Option<String>,
    #[serde(default)]
    pub ship_type_id: Option<i64>,
    #[serde(default)]
    pub start_date: Option<String>,
}

/// `GET /corporations/{id}/titles/` — one title definition.
/// A title's name confers no authority (spec R11).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpTitle {
    #[serde(default)]
    pub title_id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub roles: Vec<String>,
}

/// `GET /corporations/{id}/members/titles/` — title assignments
/// for one member (ids resolve through `CorpTitle` only).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpMemberTitle {
    #[serde(default)]
    pub character_id: i64,
    #[serde(default)]
    pub titles: Vec<i64>,
}

/// One custom division name (`GET /corporations/{id}/divisions/`).
/// Only custom names are returned; absent means "Division n".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpDivisionName {
    #[serde(default)]
    pub division: i64,
    #[serde(default)]
    pub name: String,
}

/// `GET /corporations/{id}/divisions/` — custom hangar/wallet
/// division names (Director-gated, independent of the data).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpDivisions {
    #[serde(default)]
    pub hangar: Vec<CorpDivisionName>,
    #[serde(default)]
    pub wallet: Vec<CorpDivisionName>,
}

/// One service on an owned structure. `state` keeps the raw
/// ESI word (`online`/`offline`/`cleanup`/future values).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpStructureService {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub state: String,
}

/// `GET /corporations/{id}/structures/` — one owned Upwell (or
/// Equinox) structure. `fuel_expires` is the REPORTED depletion
/// estimate only; it reports no quantity or burn rate (R20).
/// `name` is absent when ESI returns `structure_name` instead;
/// both are kept so either compatibility shape parses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpStructure {
    #[serde(default)]
    pub structure_id: i64,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub system_id: i64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub structure_name: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub services: Option<Vec<CorpStructureService>>,
    #[serde(default)]
    pub state_timer_end: Option<String>,
    #[serde(default)]
    pub unanchors_at: Option<String>,
    #[serde(default)]
    pub reinforce_hour: Option<i64>,
    #[serde(default)]
    pub fuel_expires: Option<String>,
}

impl CorpStructure {
    /// Reported structure name across ESI compatibility shapes.
    pub fn reported_name(&self) -> Option<&str> {
        self.name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or(self.structure_name.as_deref())
            .filter(|name| !name.trim().is_empty())
    }
}

/// `GET /corporations/{id}/wallets/` — one division balance.
/// `balance` stays an exact JSON number; reduction to minor
/// units happens in `corporation::reduce_wallet_balances`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorpWalletBalance {
    #[serde(default)]
    pub division: i64,
    #[serde(default = "zero_number")]
    pub balance: serde_json::Number,
}

impl Default for CorpWalletBalance {
    fn default() -> Self {
        Self {
            division: 0,
            balance: zero_number(),
        }
    }
}

/// `GET /corporations/{id}/wallets/{division}/journal/` — one
/// entry. Amount/balance stay exact JSON numbers (nullable per
/// spec §4.5); reduction happens in the corporation module.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CorpWalletJournalItem {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub amount: Option<serde_json::Number>,
    #[serde(default)]
    pub balance: Option<serde_json::Number>,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub ref_type: String,
    #[serde(default)]
    pub first_party_id: Option<i64>,
    #[serde(default)]
    pub second_party_id: Option<i64>,
}

/// `GET /corporations/{id}/wallets/{division}/transactions/` —
/// one market transaction. `journal_ref_id == -1` means no link.
/// `unit_price` stays an exact JSON number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorpWalletTransactionItem {
    #[serde(default)]
    pub transaction_id: i64,
    #[serde(default)]
    pub journal_ref_id: i64,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub quantity: i64,
    #[serde(default = "zero_number")]
    pub unit_price: serde_json::Number,
    #[serde(default)]
    pub is_buy: bool,
    #[serde(default)]
    pub client_id: i64,
    #[serde(default)]
    pub location_id: i64,
}

impl Default for CorpWalletTransactionItem {
    fn default() -> Self {
        Self {
            transaction_id: 0,
            journal_ref_id: 0,
            date: String::new(),
            type_id: 0,
            quantity: 0,
            unit_price: zero_number(),
            is_buy: false,
            client_id: 0,
            location_id: 0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AllianceInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub ticker: String,
    #[serde(default)]
    pub creator_corporation_id: Option<i64>,
    #[serde(default)]
    pub executor_corporation_id: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AssetItem {
    #[serde(default)]
    pub item_id: i64,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub quantity: i64,
    #[serde(default)]
    pub location_id: i64,
    #[serde(default)]
    pub location_flag: String,
    #[serde(default)]
    pub location_type: String,
    #[serde(default)]
    pub is_singleton: bool,
    #[serde(default)]
    pub is_blueprint_copy: Option<bool>,
}

/// One custom name for a singleton item instance, from
/// `POST /characters/{id}/assets/names/`. Names are per-instance and
/// must never enter the universe-name resolver cache (design D6).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssetName {
    #[serde(default)]
    pub item_id: i64,
    #[serde(default)]
    pub name: String,
}

/// One public regional order from `GET /markets/{region_id}/orders/`.
/// `order_id` is an invisible sort tie-break only: never rendered,
/// never name-resolved, never logged per-row.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RegionalOrder {
    #[serde(default)]
    pub order_id: i64,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub location_id: i64,
    #[serde(default)]
    pub system_id: i64,
    #[serde(default)]
    pub price: f64,
    #[serde(default)]
    pub volume_remain: i64,
    #[serde(default)]
    pub volume_total: i64,
    #[serde(default)]
    pub min_volume: i64,
    #[serde(default)]
    pub is_buy_order: bool,
    #[serde(default)]
    pub issued: String,
    #[serde(default)]
    pub duration: i64,
    #[serde(default)]
    pub range: String,
}

/// One of a character's own open orders from
/// `GET /characters/{character_id}/orders/`. `region_id` parses and
/// is carried, but is never rendered or scheduled for naming.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterOrder {
    #[serde(default)]
    pub order_id: i64,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub region_id: i64,
    #[serde(default)]
    pub location_id: i64,
    #[serde(default)]
    pub price: f64,
    #[serde(default)]
    pub volume_remain: i64,
    #[serde(default)]
    pub volume_total: i64,
    #[serde(default)]
    pub min_volume: i64,
    #[serde(default)]
    pub is_buy_order: bool,
    #[serde(default)]
    pub issued: String,
    #[serde(default)]
    pub duration: i64,
    #[serde(default)]
    pub range: String,
    #[serde(default)]
    pub is_corporation: bool,
    #[serde(default)]
    pub escrow: Option<f64>,
}

/// One day of `GET /markets/{region_id}/history/`. Volume and
/// order-count sums over these rows saturate (design section 7.3).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MarketHistoryEntry {
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub average: f64,
    #[serde(default)]
    pub highest: f64,
    #[serde(default)]
    pub lowest: f64,
    #[serde(default)]
    pub order_count: i64,
    #[serde(default)]
    pub volume: i64,
}

/// One of a character's blueprints from
/// `GET /characters/{character_id}/blueprints/`. `item_id` is an
/// item-instance id: an invisible sort tie-break only, never
/// rendered and never name-resolved. `quantity` carries the ESI
/// sentinels -1 and -2 and `runs` carries -1 for an original;
/// both render as words in the view (design section 7.3), never
/// as raw counts. `location_flag` parses and is carried but is
/// not rendered in this slice.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterBlueprint {
    #[serde(default)]
    pub item_id: i64,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub location_id: i64,
    #[serde(default)]
    pub location_flag: String,
    #[serde(default)]
    pub quantity: i64,
    #[serde(default)]
    pub time_efficiency: i64,
    #[serde(default)]
    pub material_efficiency: i64,
    #[serde(default)]
    pub runs: i64,
}

/// One character industry job from
/// `GET /characters/{character_id}/industry/jobs/`. `job_id`,
/// `blueprint_id` (the used blueprint's item-instance id),
/// `installer_id`, and `completed_character_id` are never
/// rendered and never name-resolved; `job_id` is an invisible
/// sort tie-break only. `cost`, `probability`,
/// `licensed_production_runs`, `duration`, `location_id`, and
/// `output_location_id` parse and are carried but are never
/// rendered and never enter any computation (no calculator).
/// Nullability is preserved exactly: a null `cost` stays `None`
/// and is never coerced to zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndustryJob {
    #[serde(default)]
    pub job_id: i64,
    #[serde(default)]
    pub installer_id: i64,
    #[serde(default)]
    pub facility_id: i64,
    #[serde(default)]
    pub location_id: i64,
    #[serde(default)]
    pub activity_id: i64,
    #[serde(default)]
    pub blueprint_id: i64,
    #[serde(default)]
    pub blueprint_type_id: i64,
    #[serde(default)]
    pub output_location_id: i64,
    #[serde(default)]
    pub runs: i64,
    #[serde(default)]
    pub cost: Option<f64>,
    #[serde(default)]
    pub licensed_production_runs: Option<i64>,
    #[serde(default)]
    pub probability: Option<f64>,
    #[serde(default)]
    pub product_type_id: Option<i64>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub duration: i64,
    #[serde(default)]
    pub start_date: String,
    #[serde(default)]
    pub end_date: String,
    #[serde(default)]
    pub pause_date: Option<String>,
    #[serde(default)]
    pub completed_date: Option<String>,
    #[serde(default)]
    pub completed_character_id: Option<i64>,
    #[serde(default)]
    pub successful_runs: Option<i64>,
}

/// One colony from `GET /characters/{character_id}/planets/`.
/// `planet_id` is a per-instance identity: selection identity and
/// invisible sort tie-break only, never rendered and never sent to
/// universe name resolution. `planet_type` is the ESI word (e.g.
/// `temperate`); it is rendered only through the view whitelist,
/// never echoed verbatim. `solar_system_id` is resolved via the
/// location path.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanetColony {
    #[serde(default)]
    pub planet_id: i64,
    #[serde(default)]
    pub planet_type: String,
    #[serde(default)]
    pub solar_system_id: i64,
    #[serde(default)]
    pub last_update: String,
    #[serde(default)]
    pub upgrade_level: i64,
    #[serde(default)]
    pub num_pins: i64,
}

/// One colony's detail object from
/// `GET /characters/{character_id}/planets/{planet_id}/`. `links`
/// and `routes` are the colony's wiring: the forecast (#694) moves
/// goods only along a route whose every hop is a reported link.
/// Their pin ids are identity only, never rendered or
/// name-resolved; counts may appear in `[PI]` log lines.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanetColonyDetail {
    #[serde(default)]
    pub pins: Vec<PlanetPin>,
    #[serde(default)]
    pub links: Vec<PlanetLink>,
    #[serde(default)]
    pub routes: Vec<PlanetRoute>,
}

/// One physical link between two pins. Links are undirected for
/// routing. `link_level` is carried and never rendered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanetLink {
    #[serde(default)]
    pub source_pin_id: i64,
    #[serde(default)]
    pub destination_pin_id: i64,
    #[serde(default)]
    pub link_level: i64,
}

/// One standing route: `content_type_id` moves from the source pin
/// to the destination pin through `waypoints` (intermediate pin
/// ids, in order). Every field defaults, so a route missing its
/// commodity parses with a zero `content_type_id` and is then
/// reported as unverified instead of being guessed. `quantity` is
/// the planned amount per transfer, carried raw; `route_id` and
/// the pin ids are identity only, never rendered.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanetRoute {
    #[serde(default)]
    pub route_id: i64,
    #[serde(default)]
    pub source_pin_id: i64,
    #[serde(default)]
    pub destination_pin_id: i64,
    #[serde(default)]
    pub content_type_id: i64,
    #[serde(default)]
    pub quantity: f64,
    #[serde(default)]
    pub waypoints: Vec<i64>,
}

/// One pin inside a colony detail. `pin_id` is a per-instance
/// identity: an invisible sort tie-break only, never rendered and
/// never name-resolved. `type_id` resolves via the item-name path.
/// `latitude`/`longitude` and `install_time` are carried but never
/// rendered; `schematic_id` is resolved against the bundled planet
/// schematics in the colony detail and is itself never rendered or
/// name-scheduled (no calculator).
/// Nullability is preserved exactly: `None` is never coerced to
/// zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanetPin {
    #[serde(default)]
    pub pin_id: i64,
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub latitude: f64,
    #[serde(default)]
    pub longitude: f64,
    #[serde(default)]
    pub install_time: String,
    #[serde(default)]
    pub expiry_time: Option<String>,
    #[serde(default)]
    pub last_cycle_start: Option<String>,
    #[serde(default)]
    pub schematic_id: Option<i64>,
    #[serde(default)]
    pub extractor_details: Option<ExtractorDetails>,
    #[serde(default)]
    pub contents: Vec<PinContent>,
}

/// Extractor fields carried on a pin, present only when the wire
/// payload carries an `extractor_details` object. Nullability is
/// preserved exactly: `None` is never coerced to zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractorDetails {
    #[serde(default)]
    pub product_type_id: Option<i64>,
    #[serde(default)]
    pub qty_per_cycle: Option<i64>,
    #[serde(default)]
    pub cycle_time: Option<i64>,
}

/// One stored-items entry inside a pin's `contents`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PinContent {
    #[serde(default)]
    pub type_id: i64,
    #[serde(default)]
    pub amount: i64,
}

/// One saved fitting from `GET /characters/{character_id}/fittings/`.
/// `fitting_id` is a per-instance identity: selection identity
/// and invisible sort tie-break only, never rendered and never
/// sent to universe name resolution. `ship_type_id` and every
/// item `type_id` resolve via the item-name path. `name` is
/// user text: it renders only after the single-line sanitize
/// in the view/export rules and is never trusted as a number.
/// Nullability is preserved exactly: `None` is never coerced to
/// an empty string at parse.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CharacterFitting {
    #[serde(default)]
    pub fitting_id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub ship_type_id: i64,
    #[serde(default)]
    pub items: Vec<FittingItem>,
}

/// One fitted or carried item inside a saved fitting. `flag`
/// is the ESI slot vocabulary word (for example `LoSlot0` or
/// `DroneBay`); it is grouped only through the view whitelist
/// and is never rendered verbatim. `quantity` is carried raw
/// and clamped at render/export, never at parse.
///
/// The same triple is the ESI write item shape, so this type
/// serializes unchanged into a `SaveFittingRequest` body.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FittingItem {
    #[serde(default)]
    pub flag: String,
    #[serde(default)]
    pub quantity: i64,
    #[serde(default)]
    pub type_id: i64,
}

/// `POST /characters/{character_id}/fittings/` request body.
/// Field order is part of the contract: serde serializes in
/// declaration order, and the endpoint's request-capture test
/// asserts the exact bytes. The field names are exactly the
/// ESI OpenAPI property names, which are also exactly the
/// retired Flutter client's keys: no extra keys, none omitted.
/// `ship_type_id` and every item `type_id` are numeric IDs
/// carried on the wire only, never rendered.
#[derive(Debug, Clone, Serialize)]
pub struct SaveFittingRequest {
    pub name: String,
    pub description: String,
    pub ship_type_id: i64,
    pub items: Vec<FittingItem>,
}

/// `POST /characters/{character_id}/fittings/` success receipt:
/// the single `fitting_id` ESI returns for the new fitting.
/// The field deliberately has no `#[serde(default)]`: a 201
/// whose body lacks `fitting_id` is a decode failure, never a
/// fabricated id. The id is selection identity only, never
/// rendered and never sent to universe name resolution.
#[derive(Debug, Clone, Deserialize)]
pub struct SaveFittingResponse {
    pub fitting_id: i64,
}

/// ESI error body shape: `{"error": "..."}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EsiErrorBody {
    #[serde(default)]
    pub error: String,
}

/// One required trade-in item of a loyalty store offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoyaltyRequiredItem {
    pub type_id: i64,
    pub quantity: i64,
}

/// One offer from a corporation's loyalty point store, from the public
/// `GET /loyalty/stores/{corporation_id}/offers/`. Only values that passed
/// [`parse_loyalty_offers`] are ever built: every count is positive and
/// bounded, and `isk_cost` is whole ISK as ESI sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoyaltyOffer {
    pub offer_id: i64,
    pub type_id: i64,
    pub quantity: i64,
    pub lp_cost: i64,
    pub isk_cost: i64,
    /// Analysis kredits, a second currency. Most offers need none.
    pub ak_cost: i64,
    pub required_items: Vec<LoyaltyRequiredItem>,
}

/// Offers that passed every check, and how many entries were refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedOffers {
    pub offers: Vec<LoyaltyOffer>,
    pub rejected: usize,
}

/// Units an offer may hand out or ask for in one redemption.
pub const MAX_OFFER_UNITS: i64 = 1_000_000;
/// The largest LP price one offer may carry.
pub const MAX_OFFER_LP: i64 = 1_000_000_000;
/// The largest ISK price, in whole ISK, one offer may carry.
pub const MAX_OFFER_ISK: i64 = 1_000_000_000_000;
/// Trade-in lines one offer may require.
pub const MAX_REQUIRED_ITEMS: usize = 32;
/// Offers kept from one store. Later entries are refused.
pub const MAX_STORE_OFFERS: usize = 5_000;

fn bounded(value: Option<&serde_json::Value>, min: i64, max: i64) -> Option<i64> {
    // `as_i64` refuses floats, strings, booleans and anything past i64.
    value
        .and_then(serde_json::Value::as_i64)
        .filter(|v| (min..=max).contains(v))
}

/// One entry per trade-in item, in first-seen order. A store may list the
/// same item twice; priced or held separately, both entries would read the
/// same market depth and the same hangar stock. `None` when a combined
/// quantity passes [`MAX_OFFER_UNITS`].
pub fn combine_required_items(items: &[LoyaltyRequiredItem]) -> Option<Vec<LoyaltyRequiredItem>> {
    let mut out: Vec<LoyaltyRequiredItem> = Vec::with_capacity(items.len());
    for item in items {
        match out.iter_mut().find(|o| o.type_id == item.type_id) {
            Some(o) => {
                o.quantity = o
                    .quantity
                    .checked_add(item.quantity)
                    .filter(|q| *q <= MAX_OFFER_UNITS)?;
            }
            None => out.push(*item),
        }
    }
    Some(out)
}

fn parse_offer(value: &serde_json::Value) -> Option<LoyaltyOffer> {
    let offer = value.as_object()?;
    let required_items = offer
        .get("required_items")?
        .as_array()
        .filter(|items| items.len() <= MAX_REQUIRED_ITEMS)?
        .iter()
        .map(|item| {
            let item = item.as_object()?;
            Some(LoyaltyRequiredItem {
                type_id: bounded(item.get("type_id"), 1, i64::MAX)?,
                quantity: bounded(item.get("quantity"), 1, MAX_OFFER_UNITS)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let required_items = combine_required_items(&required_items)?;
    let ak_cost = match offer.get("ak_cost") {
        None | Some(serde_json::Value::Null) => 0,
        some => bounded(some, 0, MAX_OFFER_LP)?,
    };
    Some(LoyaltyOffer {
        offer_id: bounded(offer.get("offer_id"), 1, i64::MAX)?,
        type_id: bounded(offer.get("type_id"), 1, i64::MAX)?,
        quantity: bounded(offer.get("quantity"), 1, MAX_OFFER_UNITS)?,
        // A zero LP price would divide ISK per LP by zero.
        lp_cost: bounded(offer.get("lp_cost"), 1, MAX_OFFER_LP)?,
        isk_cost: bounded(offer.get("isk_cost"), 0, MAX_OFFER_ISK)?,
        ak_cost,
        required_items,
    })
}

/// Check a loyalty store response entry by entry. `None` when the body is
/// not a list at all. An entry with a missing, negative, zero (where zero
/// makes no sense), fractional or oversized figure is refused and counted,
/// never clamped, and a repeated offer keeps its first copy.
pub fn parse_loyalty_offers(value: &serde_json::Value) -> Option<ParsedOffers> {
    let entries = value.as_array()?;
    let mut out = ParsedOffers::default();
    let mut seen = HashSet::new();
    for entry in entries {
        match parse_offer(entry) {
            Some(offer) if out.offers.len() < MAX_STORE_OFFERS && seen.insert(offer.offer_id) => {
                out.offers.push(offer)
            }
            _ => out.rejected += 1,
        }
    }
    tracing::debug!(
        offers = out.offers.len(),
        rejected = out.rejected,
        "[ESI] loyalty store offers checked"
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_with_optionals_parses() {
        let item: WalletJournalItem = serde_json::from_str(
            r#"{"id":7,"amount":-50.5,"balance":900.0,"date":"2026-01-01T00:00:00Z",
                "description":"x","ref_type":"market_transaction","context_id":42,
                "context_id_type":"market_transaction_id","tax":1.5}"#,
        )
        .expect("parses");
        assert_eq!(item.context_id, Some(42));
        assert!(!item.is_income());
    }

    #[test]
    fn transaction_total_value() {
        let t = WalletTransactionItem {
            quantity: 3,
            unit_price: 10.0,
            ..Default::default()
        };
        assert_eq!(t.total_value(), 30.0);
    }

    #[test]
    fn universe_ids_flatten_sets_categories() {
        let ids: UniverseIds = serde_json::from_str(
            r#"{"characters":[{"id":1,"name":"A"}],"systems":[{"id":30000142,"name":"Jita"}]}"#,
        )
        .expect("parses");
        let flat = ids.flatten();
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[1].name, "Jita");
        assert_eq!(flat[1].category, "solar_system");
    }

    #[test]
    fn asset_item_full_row_parses() {
        let item: AssetItem = serde_json::from_str(
            r#"{"item_id":710000002,"type_id":587,"quantity":1,
                "location_id":60003760,"location_flag":"Hangar",
                "location_type":"station","is_singleton":true,
                "is_blueprint_copy":false}"#,
        )
        .expect("parses");
        assert_eq!(item.item_id, 710000002);
        assert_eq!(item.type_id, 587);
        assert_eq!(item.quantity, 1);
        assert_eq!(item.location_id, 60003760);
        assert_eq!(item.location_flag, "Hangar");
        assert_eq!(item.location_type, "station");
        assert!(item.is_singleton);
        assert_eq!(item.is_blueprint_copy, Some(false));
    }

    #[test]
    fn asset_item_defaults_and_blueprint_copy_variants() {
        let empty: AssetItem = serde_json::from_str("{}").expect("parses");
        assert_eq!(empty.item_id, 0);
        assert_eq!(empty.type_id, 0);
        assert_eq!(empty.quantity, 0);
        assert_eq!(empty.location_id, 0);
        assert!(empty.location_flag.is_empty());
        assert!(empty.location_type.is_empty());
        assert!(!empty.is_singleton);
        assert_eq!(empty.is_blueprint_copy, None);

        let copy: AssetItem =
            serde_json::from_str(r#"{"is_blueprint_copy":true}"#).expect("parses");
        assert_eq!(copy.is_blueprint_copy, Some(true));
        let null: AssetItem =
            serde_json::from_str(r#"{"is_blueprint_copy":null}"#).expect("parses");
        assert_eq!(null.is_blueprint_copy, None);
    }

    #[test]
    fn asset_name_parses_and_defaults() {
        let name: AssetName =
            serde_json::from_str(r#"{"item_id":710000002,"name":"Aria's Rifter"}"#)
                .expect("parses");
        assert_eq!(name.item_id, 710000002);
        assert_eq!(name.name, "Aria's Rifter");
        let empty: AssetName = serde_json::from_str("{}").expect("parses");
        assert_eq!(empty.item_id, 0);
        assert!(empty.name.is_empty());
    }

    #[test]
    fn regional_order_full_row_parses_and_defaults() {
        let order: RegionalOrder = serde_json::from_str(
            r#"{"order_id":123456,"type_id":34,"location_id":60003760,
                "system_id":30000142,"price":5.5,"volume_remain":900,
                "volume_total":1000,"min_volume":1,"is_buy_order":true,
                "issued":"2026-11-01T12:00:00Z","duration":90,"range":"station",
                "unknown_future_field":true}"#,
        )
        .expect("parses");
        assert_eq!(order.order_id, 123456);
        assert_eq!(order.type_id, 34);
        assert_eq!(order.location_id, 60003760);
        assert_eq!(order.system_id, 30000142);
        assert_eq!(order.price, 5.5);
        assert_eq!(order.volume_remain, 900);
        assert_eq!(order.volume_total, 1000);
        assert_eq!(order.min_volume, 1);
        assert!(order.is_buy_order);
        assert_eq!(order.issued, "2026-11-01T12:00:00Z");
        assert_eq!(order.duration, 90);
        assert_eq!(order.range, "station");

        let empty: RegionalOrder = serde_json::from_str("{}").expect("parses");
        assert_eq!(empty.order_id, 0);
        assert_eq!(empty.type_id, 0);
        assert_eq!(empty.location_id, 0);
        assert_eq!(empty.system_id, 0);
        assert_eq!(empty.price, 0.0);
        assert_eq!(empty.volume_remain, 0);
        assert_eq!(empty.volume_total, 0);
        assert_eq!(empty.min_volume, 0);
        assert!(!empty.is_buy_order);
        assert!(empty.issued.is_empty());
        assert_eq!(empty.duration, 0);
        assert!(empty.range.is_empty());
    }

    #[test]
    fn character_order_full_row_parses_defaults_and_escrow_variants() {
        let order: CharacterOrder = serde_json::from_str(
            r#"{"order_id":654321,"type_id":587,"region_id":10000002,
                "location_id":60003760,"price":350000.0,"volume_remain":1,
                "volume_total":2,"min_volume":1,"is_buy_order":false,
                "issued":"2026-11-02T09:30:00Z","duration":30,"range":"station",
                "is_corporation":true,"escrow":700000.0,
                "unknown_future_field":"x"}"#,
        )
        .expect("parses");
        assert_eq!(order.order_id, 654321);
        assert_eq!(order.type_id, 587);
        assert_eq!(order.region_id, 10000002);
        assert_eq!(order.location_id, 60003760);
        assert_eq!(order.price, 350000.0);
        assert_eq!(order.volume_remain, 1);
        assert_eq!(order.volume_total, 2);
        assert_eq!(order.min_volume, 1);
        assert!(!order.is_buy_order);
        assert_eq!(order.issued, "2026-11-02T09:30:00Z");
        assert_eq!(order.duration, 30);
        assert_eq!(order.range, "station");
        assert!(order.is_corporation);
        assert_eq!(order.escrow, Some(700000.0));

        let empty: CharacterOrder = serde_json::from_str("{}").expect("parses");
        assert_eq!(empty.order_id, 0);
        assert_eq!(empty.type_id, 0);
        assert_eq!(empty.region_id, 0);
        assert_eq!(empty.location_id, 0);
        assert_eq!(empty.price, 0.0);
        assert_eq!(empty.volume_remain, 0);
        assert_eq!(empty.volume_total, 0);
        assert_eq!(empty.min_volume, 0);
        assert!(!empty.is_buy_order);
        assert!(empty.issued.is_empty());
        assert_eq!(empty.duration, 0);
        assert!(empty.range.is_empty());
        assert!(!empty.is_corporation);
        assert_eq!(empty.escrow, None);

        let null_escrow: CharacterOrder =
            serde_json::from_str(r#"{"escrow":null}"#).expect("parses");
        assert_eq!(null_escrow.escrow, None);
    }

    #[test]
    fn market_history_entry_full_row_parses_and_defaults() {
        let entry: MarketHistoryEntry = serde_json::from_str(
            r#"{"date":"2026-11-14","average":5.25,"highest":6.0,"lowest":4.9,
                "order_count":1234,"volume":987654,"unknown_future_field":1}"#,
        )
        .expect("parses");
        assert_eq!(entry.date, "2026-11-14");
        assert_eq!(entry.average, 5.25);
        assert_eq!(entry.highest, 6.0);
        assert_eq!(entry.lowest, 4.9);
        assert_eq!(entry.order_count, 1234);
        assert_eq!(entry.volume, 987654);

        let empty: MarketHistoryEntry = serde_json::from_str("{}").expect("parses");
        assert!(empty.date.is_empty());
        assert_eq!(empty.average, 0.0);
        assert_eq!(empty.highest, 0.0);
        assert_eq!(empty.lowest, 0.0);
        assert_eq!(empty.order_count, 0);
        assert_eq!(empty.volume, 0);
    }

    #[test]
    fn character_blueprint_full_row_parses_and_defaults() {
        let bp: CharacterBlueprint = serde_json::from_str(
            r#"{"item_id":710001001,"type_id":681,"location_id":60003760,
                "location_flag":"Hangar","quantity":-2,"time_efficiency":10,
                "material_efficiency":8,"runs":5,"runs_remaining":3,
                "unknown_future_field":true}"#,
        )
        .expect("parses");
        assert_eq!(bp.item_id, 710001001);
        assert_eq!(bp.type_id, 681);
        assert_eq!(bp.location_id, 60003760);
        assert_eq!(bp.location_flag, "Hangar");
        assert_eq!(bp.quantity, -2);
        assert_eq!(bp.time_efficiency, 10);
        assert_eq!(bp.material_efficiency, 8);
        assert_eq!(bp.runs, 5);

        let original: CharacterBlueprint =
            serde_json::from_str(r#"{"quantity":-1,"runs":-1}"#).expect("parses");
        assert_eq!(original.quantity, -1);
        assert_eq!(original.runs, -1);

        let empty: CharacterBlueprint = serde_json::from_str("{}").expect("parses");
        assert_eq!(empty.item_id, 0);
        assert_eq!(empty.type_id, 0);
        assert_eq!(empty.location_id, 0);
        assert!(empty.location_flag.is_empty());
        assert_eq!(empty.quantity, 0);
        assert_eq!(empty.time_efficiency, 0);
        assert_eq!(empty.material_efficiency, 0);
        assert_eq!(empty.runs, 0);
    }

    #[test]
    fn industry_job_full_row_parses_defaults_and_option_variants() {
        let job: IndustryJob = serde_json::from_str(
            r#"{"job_id":710000101,"installer_id":90000001,"facility_id":60003760,
                "location_id":60003760,"activity_id":1,"blueprint_id":710001001,
                "blueprint_type_id":681,"output_location_id":60003760,"runs":3,
                "cost":12345.5,"licensed_production_runs":10,"probability":0.4,
                "product_type_id":587,"status":"active","duration":3600,
                "start_date":"2026-11-14T10:00:00Z","end_date":"2026-11-15T11:00:00Z",
                "pause_date":"2026-11-14T12:00:00Z",
                "completed_date":"2026-11-15T11:05:00Z",
                "completed_character_id":90000001,"successful_runs":2,
                "unknown_future_field":"x"}"#,
        )
        .expect("parses");
        assert_eq!(job.job_id, 710000101);
        assert_eq!(job.installer_id, 90000001);
        assert_eq!(job.facility_id, 60003760);
        assert_eq!(job.location_id, 60003760);
        assert_eq!(job.activity_id, 1);
        assert_eq!(job.blueprint_id, 710001001);
        assert_eq!(job.blueprint_type_id, 681);
        assert_eq!(job.output_location_id, 60003760);
        assert_eq!(job.runs, 3);
        assert_eq!(job.cost, Some(12345.5));
        assert_eq!(job.licensed_production_runs, Some(10));
        assert_eq!(job.probability, Some(0.4));
        assert_eq!(job.product_type_id, Some(587));
        assert_eq!(job.status, "active");
        assert_eq!(job.duration, 3600);
        assert_eq!(job.start_date, "2026-11-14T10:00:00Z");
        assert_eq!(job.end_date, "2026-11-15T11:00:00Z");
        assert_eq!(job.pause_date.as_deref(), Some("2026-11-14T12:00:00Z"));
        assert_eq!(job.completed_date.as_deref(), Some("2026-11-15T11:05:00Z"));
        assert_eq!(job.completed_character_id, Some(90000001));
        assert_eq!(job.successful_runs, Some(2));

        let empty: IndustryJob = serde_json::from_str("{}").expect("parses");
        assert_eq!(empty.job_id, 0);
        assert_eq!(empty.activity_id, 0);
        assert!(empty.status.is_empty());
        assert_eq!(empty.cost, None);
        assert_eq!(empty.licensed_production_runs, None);
        assert_eq!(empty.probability, None);
        assert_eq!(empty.product_type_id, None);
        assert_eq!(empty.pause_date, None);
        assert_eq!(empty.completed_date, None);
        assert_eq!(empty.completed_character_id, None);
        assert_eq!(empty.successful_runs, None);

        let nulls: IndustryJob = serde_json::from_str(
            r#"{"cost":null,"licensed_production_runs":null,"probability":null,
                "product_type_id":null,"pause_date":null,"completed_date":null,
                "completed_character_id":null,"successful_runs":null}"#,
        )
        .expect("parses");
        assert_eq!(nulls.cost, None);
        assert_eq!(nulls.licensed_production_runs, None);
        assert_eq!(nulls.probability, None);
        assert_eq!(nulls.product_type_id, None);
        assert_eq!(nulls.pause_date, None);
        assert_eq!(nulls.completed_date, None);
        assert_eq!(nulls.completed_character_id, None);
        assert_eq!(nulls.successful_runs, None);
    }

    #[test]
    fn planet_colony_full_row_parses() {
        let colonies: Vec<PlanetColony> = serde_json::from_str(
            r#"[{"planet_id":700000001,"planet_type":"temperate",
                "solar_system_id":30000142,"last_update":"2026-11-14T10:00:00Z",
                "upgrade_level":2,"num_pins":9,"unknown_future_field":true},
               {"planet_id":700000002,"planet_type":"oceanic",
                "solar_system_id":30002187,"last_update":"2026-11-13T09:00:00Z",
                "upgrade_level":1,"num_pins":4}]"#,
        )
        .expect("parses");
        assert_eq!(colonies.len(), 2);
        assert_eq!(colonies[0].planet_id, 700000001);
        assert_eq!(colonies[0].planet_type, "temperate");
        assert_eq!(colonies[0].solar_system_id, 30000142);
        assert_eq!(colonies[0].last_update, "2026-11-14T10:00:00Z");
        assert_eq!(colonies[0].upgrade_level, 2);
        assert_eq!(colonies[0].num_pins, 9);
        assert_eq!(colonies[1].planet_id, 700000002);
        assert_eq!(colonies[1].planet_type, "oceanic");
        assert_eq!(colonies[1].solar_system_id, 30002187);
    }

    #[test]
    fn planet_colony_detail_parses_pins_extractor_contents_links_and_routes() {
        let detail: PlanetColonyDetail = serde_json::from_str(
            r#"{"pins":[{"pin_id":700000011,"type_id":20001,"latitude":0.5,
                "longitude":-0.25,"install_time":"2026-11-01T08:00:00Z",
                "expiry_time":"2026-11-21T08:00:00Z",
                "last_cycle_start":"2026-11-14T10:00:00Z","schematic_id":15462,
                "extractor_details":{"product_type_id":34,"qty_per_cycle":120,
                "cycle_time":7200},
                "contents":[{"type_id":35,"amount":500},{"type_id":36,"amount":250}],
                "unknown_future_field":"x"}],
               "links":[{"source_pin_id":700000011,"destination_pin_id":700000012}],
               "routes":[{"source_pin_id":700000011,"destination_pin_id":700000012,
               "route_type":"basic"}]}"#,
        )
        .expect("parses");
        assert_eq!(detail.pins.len(), 1);
        let pin = &detail.pins[0];
        assert_eq!(pin.pin_id, 700000011);
        assert_eq!(pin.type_id, 20001);
        assert_eq!(pin.latitude, 0.5);
        assert_eq!(pin.longitude, -0.25);
        assert_eq!(pin.install_time, "2026-11-01T08:00:00Z");
        assert_eq!(pin.expiry_time.as_deref(), Some("2026-11-21T08:00:00Z"));
        assert_eq!(
            pin.last_cycle_start.as_deref(),
            Some("2026-11-14T10:00:00Z")
        );
        assert_eq!(pin.schematic_id, Some(15462));
        let extractor = pin.extractor_details.as_ref().expect("extractor");
        assert_eq!(extractor.product_type_id, Some(34));
        assert_eq!(extractor.qty_per_cycle, Some(120));
        assert_eq!(extractor.cycle_time, Some(7200));
        assert_eq!(pin.contents.len(), 2);
        assert_eq!(pin.contents[0].type_id, 35);
        assert_eq!(pin.contents[0].amount, 500);
        assert_eq!(pin.contents[1].type_id, 36);
        assert_eq!(pin.contents[1].amount, 250);
        assert_eq!(detail.links.len(), 1);
        assert_eq!(detail.routes.len(), 1);
        assert_eq!(detail.links[0].source_pin_id, 700000011);
        assert_eq!(detail.links[0].destination_pin_id, 700000012);
        // A route without its commodity keeps a zero type id; the
        // forecast reports it as unverified, never as wired.
        assert_eq!(detail.routes[0].source_pin_id, 700000011);
        assert_eq!(detail.routes[0].content_type_id, 0);
        assert!(detail.routes[0].waypoints.is_empty());
    }

    #[test]
    fn planet_route_and_link_parse_the_wire_shape() {
        let detail: PlanetColonyDetail = serde_json::from_str(
            r#"{"links":[{"source_pin_id":11,"destination_pin_id":12,"link_level":3}],
                "routes":[{"route_id":9001,"source_pin_id":11,"destination_pin_id":13,
                "content_type_id":2268,"quantity":3000.0,"waypoints":[12]}]}"#,
        )
        .expect("parses");
        assert_eq!(
            detail.links,
            vec![PlanetLink {
                source_pin_id: 11,
                destination_pin_id: 12,
                link_level: 3,
            }]
        );
        assert_eq!(
            detail.routes,
            vec![PlanetRoute {
                route_id: 9001,
                source_pin_id: 11,
                destination_pin_id: 13,
                content_type_id: 2268,
                quantity: 3000.0,
                waypoints: vec![12],
            }]
        );
        let round_trip = serde_json::to_string(&detail).expect("serializes");
        let again: PlanetColonyDetail = serde_json::from_str(&round_trip).expect("parses");
        assert_eq!(again.routes, detail.routes);
        assert_eq!(again.links, detail.links);
    }

    #[test]
    fn planet_pin_without_extractor_or_contents_parses_to_none_and_empty() {
        let pin: PlanetPin = serde_json::from_str(
            r#"{"pin_id":700000021,"type_id":20003,"latitude":0.1,
                "longitude":0.2,"install_time":"2026-11-02T08:00:00Z"}"#,
        )
        .expect("parses");
        assert_eq!(pin.pin_id, 700000021);
        assert_eq!(pin.type_id, 20003);
        assert_eq!(pin.expiry_time, None);
        assert_eq!(pin.last_cycle_start, None);
        assert_eq!(pin.schematic_id, None);
        assert!(pin.extractor_details.is_none());
        assert!(pin.contents.is_empty());

        let nulls: PlanetPin = serde_json::from_str(
            r#"{"pin_id":700000022,"type_id":20001,"latitude":0.0,"longitude":0.0,
                "install_time":"2026-11-02T08:00:00Z","expiry_time":null,
                "last_cycle_start":null,"schematic_id":null,
                "extractor_details":{"product_type_id":null,"qty_per_cycle":null,
                "cycle_time":null},"contents":[]}"#,
        )
        .expect("parses");
        assert_eq!(nulls.expiry_time, None);
        assert_eq!(nulls.last_cycle_start, None);
        assert_eq!(nulls.schematic_id, None);
        let extractor = nulls.extractor_details.as_ref().expect("extractor");
        assert_eq!(extractor.product_type_id, None);
        assert_eq!(extractor.qty_per_cycle, None);
        assert_eq!(extractor.cycle_time, None);
        assert!(nulls.contents.is_empty());
    }

    #[test]
    fn planet_models_default_everywhere() {
        let colony: PlanetColony = serde_json::from_str("{}").expect("parses");
        assert_eq!(colony.planet_id, 0);
        assert!(colony.planet_type.is_empty());
        assert_eq!(colony.solar_system_id, 0);
        assert!(colony.last_update.is_empty());
        assert_eq!(colony.upgrade_level, 0);
        assert_eq!(colony.num_pins, 0);

        let detail: PlanetColonyDetail = serde_json::from_str("{}").expect("parses");
        assert!(detail.pins.is_empty());
        assert!(detail.links.is_empty());
        assert!(detail.routes.is_empty());

        let pin: PlanetPin = serde_json::from_str("{}").expect("parses");
        assert_eq!(pin.pin_id, 0);
        assert_eq!(pin.type_id, 0);
        assert_eq!(pin.latitude, 0.0);
        assert_eq!(pin.longitude, 0.0);
        assert!(pin.install_time.is_empty());
        assert_eq!(pin.expiry_time, None);
        assert_eq!(pin.last_cycle_start, None);
        assert_eq!(pin.schematic_id, None);
        assert!(pin.extractor_details.is_none());
        assert!(pin.contents.is_empty());

        let extractor: ExtractorDetails = serde_json::from_str("{}").expect("parses");
        assert_eq!(extractor.product_type_id, None);
        assert_eq!(extractor.qty_per_cycle, None);
        assert_eq!(extractor.cycle_time, None);

        let content: PinContent = serde_json::from_str("{}").expect("parses");
        assert_eq!(content.type_id, 0);
        assert_eq!(content.amount, 0);
    }

    #[test]
    fn clones_home_location_parses() {
        let clones: CharacterClones = serde_json::from_str(
            r#"{"jump_clones":[],"home_location":{"location_id":60003760,"location_type":"station"}}"#,
        )
        .expect("parses");
        assert_eq!(clones.home_location.expect("home").location_id, 60003760);
    }

    #[test]
    fn character_fitting_full_payload_parses_with_items_and_unknown_field() {
        let fitting: CharacterFitting = serde_json::from_str(
            r#"{"fitting_id":1,"name":"Demo Brawler",
                "description":"Sample close-range fit","ship_type_id":587,
                "items":[{"flag":"LoSlot0","quantity":1,"type_id":2048},
                {"flag":"DroneBay","quantity":5,"type_id":2456},
                {"flag":"Cargo","quantity":500,"type_id":34}],
                "unknown_future_field":true}"#,
        )
        .expect("parses");
        assert_eq!(fitting.fitting_id, 1);
        assert_eq!(fitting.name, "Demo Brawler");
        assert_eq!(
            fitting.description.as_deref(),
            Some("Sample close-range fit")
        );
        assert_eq!(fitting.ship_type_id, 587);
        assert_eq!(fitting.items.len(), 3);
        assert_eq!(fitting.items[0].flag, "LoSlot0");
        assert_eq!(fitting.items[0].quantity, 1);
        assert_eq!(fitting.items[0].type_id, 2048);
        assert_eq!(fitting.items[1].flag, "DroneBay");
        assert_eq!(fitting.items[1].quantity, 5);
        assert_eq!(fitting.items[2].flag, "Cargo");
        assert_eq!(fitting.items[2].type_id, 34);
    }

    #[test]
    fn character_fitting_empty_object_parses_to_defaults() {
        let fitting: CharacterFitting = serde_json::from_str("{}").expect("parses");
        assert_eq!(fitting.fitting_id, 0);
        assert!(fitting.name.is_empty());
        assert_eq!(fitting.description, None);
        assert_eq!(fitting.ship_type_id, 0);
        assert!(fitting.items.is_empty());

        let item: FittingItem = serde_json::from_str("{}").expect("parses");
        assert!(item.flag.is_empty());
        assert_eq!(item.quantity, 0);
        assert_eq!(item.type_id, 0);
    }

    #[test]
    fn character_fitting_description_variants_preserve_none() {
        let null: CharacterFitting =
            serde_json::from_str(r#"{"fitting_id":2,"description":null}"#).expect("parses");
        assert_eq!(null.fitting_id, 2);
        assert_eq!(null.description, None);

        let absent: CharacterFitting = serde_json::from_str(r#"{"fitting_id":3}"#).expect("parses");
        assert_eq!(absent.fitting_id, 3);
        assert_eq!(absent.description, None);
    }

    #[test]
    fn fitting_item_negative_quantity_parses_unchanged() {
        // Clamping is a render/export rule, never a parse rule.
        let item: FittingItem =
            serde_json::from_str(r#"{"flag":"Cargo","quantity":-3,"type_id":36}"#).expect("parses");
        assert_eq!(item.flag, "Cargo");
        assert_eq!(item.quantity, -3);
        assert_eq!(item.type_id, 36);
    }

    #[test]
    fn activity_returns_repeated_trade_in_items_combine_or_refuse_the_offer() {
        let body = serde_json::json!([
            {"offer_id": 1, "type_id": 636, "quantity": 1, "lp_cost": 10, "isk_cost": 0,
             "required_items": [{"type_id": 34, "quantity": 5},
                                {"type_id": 35, "quantity": 1},
                                {"type_id": 34, "quantity": 5}]},
            {"offer_id": 2, "type_id": 636, "quantity": 1, "lp_cost": 10, "isk_cost": 0,
             "required_items": [{"type_id": 34, "quantity": 1_000_000},
                                {"type_id": 34, "quantity": 1}]}
        ]);
        let parsed = parse_loyalty_offers(&body).unwrap();
        assert_eq!(parsed.offers.len(), 1);
        assert_eq!(
            parsed.offers[0].required_items,
            vec![
                LoyaltyRequiredItem {
                    type_id: 34,
                    quantity: 10
                },
                LoyaltyRequiredItem {
                    type_id: 35,
                    quantity: 1
                },
            ]
        );
        assert_eq!(parsed.rejected, 1, "a combined need past the limit");
    }

    #[test]
    fn activity_returns_loyalty_offers_parse_refuses_unsafe_entries_without_panicking() {
        let body = serde_json::json!([
            {"offer_id": 1, "type_id": 636, "quantity": 5000, "lp_cost": 1000,
             "isk_cost": 1000000, "ak_cost": 0,
             "required_items": [{"type_id": 34, "quantity": 10}]},
            // ak_cost is optional in the published schema.
            {"offer_id": 2, "type_id": 1225, "quantity": 1, "lp_cost": 2500,
             "isk_cost": 0, "required_items": []},
            {"offer_id": 3, "type_id": 1, "quantity": 1, "lp_cost": 0,
             "isk_cost": 1, "required_items": []},
            {"offer_id": 4, "type_id": 1, "quantity": 1, "lp_cost": -5,
             "isk_cost": 1, "required_items": []},
            {"offer_id": 5, "type_id": 1, "quantity": 0, "lp_cost": 5,
             "isk_cost": 1, "required_items": []},
            {"offer_id": 6, "type_id": 1, "quantity": 1, "lp_cost": 5,
             "isk_cost": -1, "required_items": []},
            {"offer_id": 7, "type_id": 1, "quantity": 1, "lp_cost": 5,
             "isk_cost": 18446744073709551615u64, "required_items": []},
            {"offer_id": 8, "type_id": 1, "quantity": 1, "lp_cost": 5.5,
             "isk_cost": 1, "required_items": []},
            {"offer_id": 9, "type_id": 1, "quantity": 1, "lp_cost": "5",
             "isk_cost": 1, "required_items": []},
            {"offer_id": 10, "type_id": 1, "quantity": 1, "lp_cost": 5,
             "isk_cost": 1},
            {"offer_id": 11, "type_id": 1, "quantity": 1, "lp_cost": 5,
             "isk_cost": 1, "required_items": [{"type_id": 34, "quantity": 0}]},
            {"offer_id": 12, "type_id": 1, "quantity": 1, "lp_cost": 5,
             "isk_cost": 1, "required_items": [{"type_id": 34}]},
            {"offer_id": 13, "type_id": 1, "quantity": 2000000, "lp_cost": 5,
             "isk_cost": 1, "required_items": []},
            {"offer_id": 14, "type_id": 1, "quantity": 1, "lp_cost": 5,
             "isk_cost": 1, "ak_cost": -1, "required_items": []},
            {"offer_id": 1, "type_id": 2, "quantity": 1, "lp_cost": 5,
             "isk_cost": 1, "required_items": []},
            "not an offer",
            null
        ]);
        let parsed = parse_loyalty_offers(&body).expect("a list");
        assert_eq!(
            parsed.offers.iter().map(|o| o.offer_id).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(parsed.rejected, 15);
        assert_eq!(parsed.offers[0].required_items[0].quantity, 10);
        assert_eq!(parsed.offers[1].ak_cost, 0);
        assert!(parse_loyalty_offers(&serde_json::json!({"error": "x"})).is_none());
        assert!(parse_loyalty_offers(&serde_json::json!("[]")).is_none());
        let many: Vec<_> = (1..=40)
            .map(|t| serde_json::json!({"type_id": t, "quantity": 1}))
            .collect();
        let too_many = serde_json::json!([{"offer_id": 1, "type_id": 1, "quantity": 1,
            "lp_cost": 5, "isk_cost": 1, "required_items": many}]);
        assert_eq!(parse_loyalty_offers(&too_many).unwrap().rejected, 1);
    }
}
