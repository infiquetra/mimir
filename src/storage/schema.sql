-- Vardis Rust schema v1. Mirrors the Drift mimir.db Phase-1 slice.
-- The first nine tables are the scaffold contract (F4 tests count them).
-- esi_cache and token_meta are F2 additions; token_meta never holds token
-- values, only non-secret metadata (the tokens themselves live in the F1
-- keyring / 0600-file store).
-- v2 adds skill_plans and skill_plan_entries (docs/skill-plans-design.md
-- section 5); v1 DDL above is unchanged.
CREATE TABLE IF NOT EXISTS characters (
    character_id INTEGER PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    corporation_id INTEGER NOT NULL DEFAULT 0,
    alliance_id INTEGER,
    is_active INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT ''
);
-- Per-pilot reminder subscriptions, calendar revisions and delivery receipts.
-- Payloads contain no display names, notification bodies or export paths.
CREATE TABLE IF NOT EXISTS deadline_digest (
    character_id INTEGER PRIMARY KEY REFERENCES characters(character_id) ON DELETE CASCADE,
    ledger TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS skill_queue (
    character_id INTEGER NOT NULL,
    queue_position INTEGER NOT NULL,
    skill_id INTEGER NOT NULL,
    finished_level INTEGER NOT NULL DEFAULT 0,
    start_date TEXT,
    finish_date TEXT,
    PRIMARY KEY (character_id, queue_position)
);
CREATE TABLE IF NOT EXISTS character_skills (
    character_id INTEGER NOT NULL,
    skill_id INTEGER NOT NULL,
    active_skill_level INTEGER NOT NULL DEFAULT 0,
    trained_skill_level INTEGER NOT NULL DEFAULT 0,
    skillpoints_in_skill INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, skill_id)
);
CREATE TABLE IF NOT EXISTS wallet_balances (
    character_id INTEGER PRIMARY KEY,
    balance REAL NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS wallet_journal (
    id INTEGER NOT NULL,
    character_id INTEGER NOT NULL DEFAULT 0,
    amount REAL NOT NULL DEFAULT 0,
    balance REAL NOT NULL DEFAULT 0,
    date TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    ref_type TEXT NOT NULL DEFAULT '',
    first_party_id INTEGER,
    second_party_id INTEGER,
    PRIMARY KEY (character_id, id)
);
CREATE TABLE IF NOT EXISTS wallet_transactions (
    transaction_id INTEGER NOT NULL,
    character_id INTEGER NOT NULL DEFAULT 0,
    journal_ref_id INTEGER NOT NULL DEFAULT 0,
    date TEXT NOT NULL DEFAULT '',
    type_id INTEGER NOT NULL DEFAULT 0,
    quantity INTEGER NOT NULL DEFAULT 0,
    unit_price REAL NOT NULL DEFAULT 0,
    is_buy INTEGER NOT NULL DEFAULT 0,
    is_personal INTEGER NOT NULL DEFAULT 0,
    client_id INTEGER NOT NULL DEFAULT 0,
    location_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, transaction_id)
);
CREATE TABLE IF NOT EXISTS loyalty_points (
    character_id INTEGER NOT NULL,
    corporation_id INTEGER NOT NULL,
    loyalty_points INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, corporation_id)
);
CREATE TABLE IF NOT EXISTS universe_names (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    category TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS app_settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL DEFAULT ''
);
-- Cached ESI payloads with expiry (unix seconds). Expired rows are treated
-- as misses and pruned by the repositories layer.
CREATE TABLE IF NOT EXISTS esi_cache (
    cache_key TEXT PRIMARY KEY,
    payload_json TEXT NOT NULL DEFAULT '',
    fetched_at INTEGER NOT NULL DEFAULT 0,
    expires_at INTEGER NOT NULL DEFAULT 0
);
-- Rolled module snapshots remain available to offline fitting comparisons.
-- The cache holds only validated source types and dogma attribute values.
CREATE TABLE IF NOT EXISTS dynamic_item_cache (
    type_id INTEGER NOT NULL CHECK (type_id > 0),
    item_id INTEGER NOT NULL CHECK (item_id > 0),
    payload_json TEXT NOT NULL,
    PRIMARY KEY (type_id, item_id)
);
-- Non-secret token metadata only: granted scopes and access-token expiry.
-- There is deliberately no column capable of holding a token value.
CREATE TABLE IF NOT EXISTS token_meta (
    character_id INTEGER PRIMARY KEY,
    scopes TEXT NOT NULL DEFAULT '',
    expires_at INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_skill_queue_character
    ON skill_queue (character_id, queue_position);
CREATE INDEX IF NOT EXISTS idx_wallet_journal_character_date
    ON wallet_journal (character_id, date DESC);
CREATE INDEX IF NOT EXISTS idx_wallet_journal_ref_type
    ON wallet_journal (character_id, ref_type);
CREATE INDEX IF NOT EXISTS idx_wallet_transactions_character_date
    ON wallet_transactions (character_id, date DESC);
CREATE INDEX IF NOT EXISTS idx_universe_names_category
    ON universe_names (category);
CREATE INDEX IF NOT EXISTS idx_esi_cache_expires
    ON esi_cache (expires_at);
-- User-authored skill plans (the app's first non-ESI rows;
-- see docs/skill-plans-design.md section 5). plan_id is
-- storage-assigned; entries carry character_id so
-- delete_character can cascade by its table list.
CREATE TABLE IF NOT EXISTS local_fit_variants (
    variant_id INTEGER PRIMARY KEY AUTOINCREMENT,
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_local_variants_owner ON local_fit_variants(character_id,variant_id);

CREATE TABLE IF NOT EXISTS skill_plans (
    plan_id INTEGER PRIMARY KEY AUTOINCREMENT,
    character_id INTEGER NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS skill_plan_entries (
    character_id INTEGER NOT NULL,
    plan_id INTEGER NOT NULL,
    sort_position INTEGER NOT NULL,
    skill_id INTEGER NOT NULL,
    target_level INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (character_id, plan_id, sort_position)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_skill_plan_entries_skill
    ON skill_plan_entries (character_id, plan_id, skill_id);
CREATE INDEX IF NOT EXISTS idx_skill_plans_character
    ON skill_plans (character_id, updated_at DESC);
-- SDE over HTTP reference tables (ADR-011, card #654). Additive only:
-- sync replaces reference rows inside one transaction and
-- never deletes or drops characters, token_meta, skill_plans, or
-- skill_plan_entries.
CREATE TABLE IF NOT EXISTS sde_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL DEFAULT ''
);
-- Fixed plan inputs and evaluated metrics, owned by the active pilot.
-- An incomplete mirror only replaces the display report.
CREATE TABLE IF NOT EXISTS saved_plan_impact (
    character_id INTEGER PRIMARY KEY REFERENCES characters(character_id) ON DELETE CASCADE,
    baseline TEXT NOT NULL,
    previous TEXT,
    report TEXT NOT NULL
);
-- Keep the original records by logical table and typed key. A delta can
-- replace one table and validate its joins against the retained tables.
CREATE TABLE IF NOT EXISTS sde_records (
    table_name TEXT NOT NULL,
    record_id INTEGER NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (table_name, record_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sde_types (
    type_id INTEGER PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    group_id INTEGER,
    published INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS sde_solar_systems (
    system_id INTEGER PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    region_id INTEGER,
    security_status REAL,
    x REAL,
    y REAL,
    z REAL
);
CREATE TABLE IF NOT EXISTS sde_stargates (
    stargate_id INTEGER PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    system_id INTEGER,
    destination_stargate_id INTEGER,
    destination_system_id INTEGER
);
CREATE INDEX IF NOT EXISTS idx_sde_types_group
    ON sde_types (group_id);
CREATE INDEX IF NOT EXISTS idx_sde_solar_systems_region
    ON sde_solar_systems (region_id);
CREATE INDEX IF NOT EXISTS idx_sde_stargates_system
    ON sde_stargates (system_id);
-- Cross-character Pantry asset index (card #642). Additive only:
-- one row per owned item instance across every linked character.
-- Deleting a character cascades (foreign_keys pragma is ON in
-- db::configure; delete_character also deletes explicitly).
CREATE TABLE IF NOT EXISTS character_assets (
    character_id INTEGER NOT NULL,
    item_id INTEGER NOT NULL,
    type_id INTEGER NOT NULL,
    location_id INTEGER NOT NULL,
    location_flag TEXT NOT NULL,
    location_type TEXT NOT NULL DEFAULT '',
    quantity INTEGER NOT NULL,
    is_singleton INTEGER NOT NULL,
    is_blueprint_copy INTEGER NOT NULL DEFAULT 0,
    is_blueprint INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, item_id),
    FOREIGN KEY (character_id) REFERENCES characters(character_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_character_assets_character
    ON character_assets (character_id);
CREATE INDEX IF NOT EXISTS idx_character_assets_type
    ON character_assets (type_id);

-- Latest source attempt and last complete authorized observation (#681).
-- Region and type are zero for sources other than market books.
CREATE TABLE IF NOT EXISTS decision_coverage (
    character_id INTEGER NOT NULL,
    source TEXT NOT NULL,
    region INTEGER NOT NULL,
    type_id INTEGER NOT NULL,
    status TEXT NOT NULL,
    requested_at INTEGER NOT NULL,
    completed_at INTEGER NOT NULL,
    retry_at INTEGER,
    pages INTEGER NOT NULL,
    expected INTEGER,
    payload_json TEXT,
    observed_at INTEGER,
    expires_at INTEGER,
    etag TEXT,
    item_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, source, region, type_id),
    FOREIGN KEY (character_id) REFERENCES characters(character_id) ON DELETE CASCADE
);
-- A complete empty hangar is distinct from a missing or failed refresh.
-- A new observation gets a fresh revision even within the same second.
CREATE TABLE IF NOT EXISTS pantry_observations (
    revision INTEGER PRIMARY KEY AUTOINCREMENT,
    character_id INTEGER NOT NULL UNIQUE REFERENCES characters(character_id) ON DELETE CASCADE,
    observed_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS station_plans (
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    plan_number INTEGER NOT NULL CHECK(plan_number > 0),
    recipe TEXT NOT NULL,
    PRIMARY KEY (character_id, plan_number)
);
CREATE TABLE IF NOT EXISTS station_claims (
    character_id INTEGER NOT NULL,
    plan_number INTEGER NOT NULL,
    owner_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    station_id INTEGER NOT NULL CHECK(station_id > 0),
    type_id INTEGER NOT NULL CHECK(type_id > 0),
    quantity INTEGER NOT NULL CHECK(quantity > 0),
    PRIMARY KEY (character_id, plan_number, owner_id, station_id, type_id),
    FOREIGN KEY (character_id, plan_number) REFERENCES station_plans ON DELETE CASCADE
);

-- A session belongs to the pilot who saved it. Only selected pilots
-- contribute evidence, and the owner need not be one of them.
CREATE TABLE IF NOT EXISTS session_goals (
    goal_id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    payload TEXT NOT NULL CHECK(length(CAST(payload AS BLOB)) BETWEEN 1 AND 262144),
    claim_pilot INTEGER,
    claim_number INTEGER,
    UNIQUE (claim_pilot, claim_number),
    CHECK ((claim_pilot IS NULL) = (claim_number IS NULL)),
    FOREIGN KEY (owner_id) REFERENCES token_meta(character_id) ON DELETE CASCADE,
    -- Station edits replace the plan. A reused number must never reattach.
    FOREIGN KEY (claim_pilot, claim_number) REFERENCES station_plans ON DELETE SET NULL
);
CREATE INDEX IF NOT EXISTS idx_session_goals_owner ON session_goals(owner_id, goal_id);
CREATE TABLE IF NOT EXISTS session_pilots (
    goal_id INTEGER NOT NULL REFERENCES session_goals(goal_id) ON DELETE CASCADE,
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    PRIMARY KEY (goal_id, character_id),
    FOREIGN KEY (character_id) REFERENCES token_meta(character_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_session_pilots_character ON session_pilots(character_id);
-- A comparison contains data from every selected pilot. Losing any one
-- invalidates the entire saved basis, including its local reservation.
CREATE TRIGGER IF NOT EXISTS session_pilot_removed AFTER DELETE ON session_pilots
BEGIN
    DELETE FROM session_goals WHERE goal_id = OLD.goal_id;
END;
CREATE TRIGGER IF NOT EXISTS session_goal_removed AFTER DELETE ON session_goals
WHEN OLD.claim_pilot IS NOT NULL
BEGIN
    DELETE FROM station_plans
    WHERE character_id = OLD.claim_pilot AND plan_number = OLD.claim_number;
END;
CREATE TRIGGER IF NOT EXISTS session_plan_edited AFTER UPDATE OF recipe ON station_plans
WHEN OLD.recipe <> NEW.recipe
BEGIN
    UPDATE session_goals SET claim_pilot = NULL, claim_number = NULL
    WHERE claim_pilot = OLD.character_id AND claim_number = OLD.plan_number;
END;

-- Exploration notebook (#646): character-scoped private scans.
-- Signatures never imply edges; only exploration_connections
-- rows (explicit Confirm) are traversable. Public/reference
-- data is not stored here.
CREATE TABLE IF NOT EXISTS exploration_signatures (
    character_id INTEGER NOT NULL,
    system_id INTEGER NOT NULL,
    signature_id TEXT NOT NULL,
    signature_type TEXT NOT NULL DEFAULT 'Unknown',
    name TEXT,
    destination_system_id INTEGER,
    verified INTEGER NOT NULL DEFAULT 0,
    observed_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, system_id, signature_id)
);
CREATE TABLE IF NOT EXISTS exploration_connections (
    character_id INTEGER NOT NULL,
    from_system_id INTEGER NOT NULL,
    to_system_id INTEGER NOT NULL,
    wormhole_code TEXT NOT NULL DEFAULT '',
    max_jump_mass_kg INTEGER,
    expires_at INTEGER,
    verified_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, from_system_id, to_system_id, wormhole_code)
);
CREATE INDEX IF NOT EXISTS idx_exploration_signatures_character
    ON exploration_signatures (character_id, system_id);
-- Corporation workspace authority + cache (card #649,
-- docs/specs/corporation-module.md section 5.3). Every private row
-- is fenced by (character_id, grant_generation): reads filter BOTH
-- keys and writes stamp BOTH, so one character can never inherit
-- another character's authorization even inside the same
-- corporation. grant_generation increments on every token grant
-- change for that character (repositories::set_token_meta); an
-- ordinary same-scope token refresh never bumps it. No table here
-- can hold a token value.
CREATE TABLE IF NOT EXISTS corp_grant_generations (
    character_id INTEGER PRIMARY KEY,
    generation INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS corp_cache (
    character_id INTEGER NOT NULL,
    grant_generation INTEGER NOT NULL,
    capability TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '',
    fetched_at INTEGER NOT NULL DEFAULT 0,
    validated_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, grant_generation, capability)
);
CREATE TABLE IF NOT EXISTS corp_revocations (
    character_id INTEGER NOT NULL,
    grant_generation INTEGER NOT NULL,
    capability TEXT NOT NULL,
    revoked_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (character_id, grant_generation, capability)
);
CREATE INDEX IF NOT EXISTS idx_corp_cache_owner
    ON corp_cache (character_id, grant_generation);
CREATE INDEX IF NOT EXISTS idx_corp_revocations_owner
    ON corp_revocations (character_id, grant_generation);
-- Combat AAR reports (#641). `evidence_at_generation` is the
-- FROZEN evidence snapshot recorded when the report was
-- generated: it is written exactly once at insert and no
-- code path updates it. Candidate comparison fits live in
-- `aar_candidates`, so editing a candidate can never mutate
-- the frozen evidence (fit-comparison spec §3.4). No token
-- or API-key material is ever stored here.
CREATE TABLE IF NOT EXISTS aar_reports (
    report_id INTEGER PRIMARY KEY AUTOINCREMENT,
    character_id INTEGER NOT NULL,
    encounter_key TEXT NOT NULL,
    evidence_at_generation TEXT NOT NULL,
    report_json TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL DEFAULT 0,
    UNIQUE (character_id, encounter_key)
);
CREATE TABLE IF NOT EXISTS aar_candidates (
    report_id INTEGER NOT NULL,
    candidate_key TEXT NOT NULL,
    candidate_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (report_id, candidate_key),
    FOREIGN KEY (report_id) REFERENCES aar_reports(report_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_aar_reports_character
    ON aar_reports (character_id);
-- AI Pantry advisor report cache (#644, ADR-012). Additive only:
-- one validated report per deterministic solver-snapshot
-- fingerprint. `payload_json` holds names, counts, and ISK
-- figures that already passed the hallucination guard; no
-- token, API-key, or account material is ever stored here.
CREATE TABLE IF NOT EXISTS ai_pantry_reports (
    snapshot_sha256 TEXT PRIMARY KEY,
    model_id TEXT,
    created_at INTEGER,
    payload_json TEXT
);
-- Bounded local wealth history (#690). Every private figure sits on an
-- owner row that cascades from characters, and each line carries its own
-- mark, so removing a pilot leaves no record of what that pilot held.
-- Balances and escrow are stored in hundredths of ISK; a NULL price means
-- the type was not quoted and is never treated as worthless.
CREATE TABLE IF NOT EXISTS wealth_snapshots (
    snapshot_id INTEGER PRIMARY KEY AUTOINCREMENT,
    taken_at INTEGER NOT NULL,
    hub TEXT NOT NULL,
    priced_at INTEGER
);
CREATE TABLE IF NOT EXISTS wealth_owners (
    snapshot_id INTEGER NOT NULL REFERENCES wealth_snapshots(snapshot_id) ON DELETE CASCADE,
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    cash TEXT NOT NULL,
    holdings TEXT NOT NULL,
    orders TEXT NOT NULL,
    balance INTEGER NOT NULL DEFAULT 0,
    escrow INTEGER NOT NULL DEFAULT 0,
    observed_at INTEGER,
    excluded_units INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (snapshot_id, character_id)
);
CREATE INDEX IF NOT EXISTS idx_wealth_owners_character ON wealth_owners (character_id);
CREATE TABLE IF NOT EXISTS wealth_lines (
    snapshot_id INTEGER NOT NULL,
    character_id INTEGER NOT NULL,
    type_id INTEGER NOT NULL,
    place_id INTEGER NOT NULL,
    held INTEGER NOT NULL CHECK (held >= 0),
    listed INTEGER NOT NULL CHECK (listed >= 0),
    price REAL CHECK (price IS NULL OR price > 0),
    PRIMARY KEY (snapshot_id, character_id, type_id, place_id),
    FOREIGN KEY (snapshot_id, character_id)
        REFERENCES wealth_owners(snapshot_id, character_id) ON DELETE CASCADE
);
-- A snapshot with no remaining pilots is not history anyone owns.
CREATE TRIGGER IF NOT EXISTS wealth_owner_removed AFTER DELETE ON wealth_owners
BEGIN
    DELETE FROM wealth_snapshots WHERE snapshot_id = OLD.snapshot_id
    AND NOT EXISTS (SELECT 1 FROM wealth_owners WHERE snapshot_id = OLD.snapshot_id);
END;
-- Realized trading ledger (#691). Fills and fee lines copy only what lot
-- matching needs from wallet transactions and journal lines, in hundredths
-- of ISK. Each row cascades from `characters`, and replaying an ESI page
-- rewrites the same (pilot, id) row instead of adding a second one.
CREATE TABLE IF NOT EXISTS trade_fills (
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    transaction_id INTEGER NOT NULL CHECK (transaction_id > 0),
    at INTEGER NOT NULL,
    type_id INTEGER NOT NULL CHECK (type_id > 0),
    location_id INTEGER NOT NULL,
    units INTEGER NOT NULL CHECK (units > 0),
    unit_cents INTEGER NOT NULL CHECK (unit_cents > 0),
    is_buy INTEGER NOT NULL CHECK (is_buy IN (0, 1)),
    is_personal INTEGER NOT NULL CHECK (is_personal IN (0, 1)),
    PRIMARY KEY (character_id, transaction_id)
);
CREATE TABLE IF NOT EXISTS trade_fees (
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    journal_id INTEGER NOT NULL CHECK (journal_id > 0),
    at INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('sales_tax', 'broker')),
    cents INTEGER NOT NULL CHECK (cents <> 0),
    trade_id INTEGER,
    PRIMARY KEY (character_id, journal_id)
);
-- Moves a pilot recorded between two of their own pilots, each backing one
-- sale by the receiving pilot. Lots only cross pilots through these rows.
CREATE TABLE IF NOT EXISTS trade_transfers (
    transfer_id INTEGER PRIMARY KEY AUTOINCREMENT,
    from_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    to_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    type_id INTEGER NOT NULL CHECK (type_id > 0),
    units INTEGER NOT NULL CHECK (units > 0),
    sale_id INTEGER NOT NULL,
    at INTEGER NOT NULL,
    CHECK (from_id <> to_id),
    UNIQUE (to_id, sale_id, from_id)
);
CREATE INDEX IF NOT EXISTS idx_trade_transfers_from ON trade_transfers (from_id);
-- Gaps in a pilot's stored transaction history: a refresh whose oldest row
-- is newer than everything stored before it, so rows in between may be
-- missing. Purchases before a gap never back sales after it. A later
-- refresh that reaches back to `after` closes the gap.
CREATE TABLE IF NOT EXISTS trade_gaps (
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    after_at INTEGER NOT NULL,
    after_id INTEGER NOT NULL,
    before_at INTEGER NOT NULL,
    before_id INTEGER NOT NULL,
    PRIMARY KEY (character_id, after_at, after_id)
);
-- Activity returns (#701): a pilot's local activity runs and the lines that
-- make each one up. An observed event (journal line, transaction or mining
-- log line) is unique per pilot, so it can count in at most one run. Manual
-- lines carry no event. Everything cascades from `characters`.
CREATE TABLE IF NOT EXISTS activity_runs (
    run_id INTEGER PRIMARY KEY AUTOINCREMENT,
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    activity TEXT NOT NULL,
    started_at INTEGER NOT NULL CHECK (started_at > 0),
    ended_at INTEGER CHECK (ended_at IS NULL OR ended_at >= started_at),
    prep_secs INTEGER NOT NULL DEFAULT 0 CHECK (prep_secs BETWEEN 0 AND 86400),
    travel_secs INTEGER NOT NULL DEFAULT 0 CHECK (travel_secs BETWEEN 0 AND 86400),
    note TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS activity_lines (
    line_id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id INTEGER NOT NULL REFERENCES activity_runs(run_id) ON DELETE CASCADE,
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    part TEXT,
    source TEXT,
    event_id INTEGER,
    at INTEGER NOT NULL,
    cents INTEGER NOT NULL DEFAULT 0 CHECK (cents >= 0),
    type_id INTEGER NOT NULL DEFAULT 0 CHECK (type_id >= 0),
    name TEXT NOT NULL DEFAULT '',
    units INTEGER NOT NULL DEFAULT 0 CHECK (units >= 0),
    estimate INTEGER CHECK (estimate IS NULL OR estimate > 0),
    estimated_at INTEGER,
    CHECK ((source IS NULL) = (event_id IS NULL)),
    UNIQUE (character_id, source, event_id)
);
-- Public loyalty store offers, kept until ESI's next daily renewal so a
-- store is read at most once a day. No pilot data.
CREATE TABLE IF NOT EXISTS loyalty_store_offers (
    corporation_id INTEGER NOT NULL CHECK (corporation_id > 0),
    offer_id INTEGER NOT NULL CHECK (offer_id > 0),
    type_id INTEGER NOT NULL CHECK (type_id > 0),
    quantity INTEGER NOT NULL CHECK (quantity > 0),
    lp_cost INTEGER NOT NULL CHECK (lp_cost > 0),
    isk_cost INTEGER NOT NULL CHECK (isk_cost >= 0),
    ak_cost INTEGER NOT NULL DEFAULT 0 CHECK (ak_cost >= 0),
    required_items TEXT NOT NULL,
    PRIMARY KEY (corporation_id, offer_id)
);
CREATE TABLE IF NOT EXISTS loyalty_store_fetches (
    corporation_id INTEGER PRIMARY KEY CHECK (corporation_id > 0),
    fetched_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    rejected INTEGER NOT NULL DEFAULT 0
);

-- Loss replacement (#697). At most one row per stored combat report:
-- the parsed kill report bound to it, the reship plan (target fit,
-- staging station, the station plan that holds its spares), the drops
-- the pilot confirmed recovered, and the one reimbursement draft. Opening or repricing a
-- loss rewrites this row in place. Nothing here writes to
-- `aar_reports.evidence_at_generation`. The row goes when its report
-- or its pilot goes. The pasted kill report text is never stored, and
-- no price is stored: quotes are read fresh each time.
CREATE TABLE IF NOT EXISTS aar_loss_replacements (
    report_id INTEGER PRIMARY KEY REFERENCES aar_reports(report_id) ON DELETE CASCADE,
    character_id INTEGER NOT NULL REFERENCES characters(character_id) ON DELETE CASCADE,
    loss_json TEXT NOT NULL,
    plan_json TEXT NOT NULL DEFAULT '',
    recovered_json TEXT NOT NULL DEFAULT '',
    draft_json TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_aar_loss_replacements_character
    ON aar_loss_replacements (character_id);

-- Which Stockpile plan holds the spares of which loss (#697). One loss
-- has at most one plan and a plan belongs to at most one loss. The row is
-- written in the same transaction as the plan, and it goes when the plan
-- is released from anywhere, so a plan number that is used again is never
-- taken for the old hold.
CREATE TABLE IF NOT EXISTS aar_loss_holds (
    report_id INTEGER PRIMARY KEY REFERENCES aar_loss_replacements(report_id) ON DELETE CASCADE,
    character_id INTEGER NOT NULL,
    plan_number INTEGER NOT NULL,
    UNIQUE (character_id, plan_number),
    FOREIGN KEY (character_id, plan_number) REFERENCES station_plans(character_id, plan_number) ON DELETE CASCADE
);
