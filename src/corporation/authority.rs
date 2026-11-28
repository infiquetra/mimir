//! Corporation authority: grant fencing, the bounded offline
//! lease, and immediate 403 revocation (spec §5.3, design §3.3).
//!
//! Server authorization wins. Requested scope, granted scope,
//! reported roles, and endpoint success are distinct facts; a
//! public CEO match or a title named "Director" unlocks
//! nothing. Every private read re-checks the full fence —
//! selected character, current grant generation, granted scope,
//! no recorded revocation, unexpired lease — rather than
//! trusting that cached rows exist.

use std::collections::HashSet;

use crate::error::{AppError, EsiError};
use crate::storage::repositories::{self, CorpCacheRow};

use super::{CorpCapability, PanelPayload};

/// The private offline access lease, in seconds. Cached
/// corporation data is served at most this long after the
/// endpoint validated; equality locks (spec §5.3).
pub const OFFLINE_LEASE_SECS: i64 = 3600;

/// Whether a cached row is still inside its offline lease at
/// `now`. Validity is `now < validated_at + OFFLINE_LEASE_SECS`;
/// the instant the boundary is reached the row is treated as
/// absent, never silently served.
pub fn lease_valid(validated_at: i64, now: i64) -> bool {
    now < validated_at.saturating_add(OFFLINE_LEASE_SECS)
}

/// Lease expiry instant for a payload validated at `validated_at`.
pub fn lease_expires_at(validated_at: i64) -> i64 {
    validated_at.saturating_add(OFFLINE_LEASE_SECS)
}

/// Seconds left on the lease (`None` once expired).
pub fn lease_seconds_remaining(validated_at: i64, now: i64) -> Option<i64> {
    let remaining = lease_expires_at(validated_at) - now;
    (remaining > 0).then_some(remaining)
}

/// The decision for one panel, in the evaluation order of
/// design §3.3. `Allowed` carries the lease expiry; it is never
/// constructed from a bare "is Director" flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessDecision {
    /// No character is selected.
    NoCharacter,
    /// The character's corporation is not yet resolved (the
    /// interim corporation 0 of reauthorization is unresolved,
    /// never a confirmed departure).
    ResolvingCorporation,
    /// The active character has not granted this panel's scope.
    MissingScope,
    /// ESI answered 403 for this (capability, generation); the
    /// capability is revoked until a new grant.
    Denied,
    /// The stored refresh token was rejected (an authentication
    /// lapse, spec section 5.3's 401 rule): rows stay HIDDEN
    /// but are NOT purged and no revocation is recorded. Only a
    /// fresh sign-in (which advances the grant generation)
    /// clears it; it is never produced from cached rows alone.
    AuthorizationExpired,
    /// Scope granted and not revoked, but no endpoint validation
    /// is inside its lease (nothing fetched yet, or the lease
    /// expired and the content must re-verify online).
    LeaseExpired,
    /// Endpoint validated; readable until `lease_expires_at`.
    Allowed { lease_expires_at: i64 },
}

impl AccessDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, AccessDecision::Allowed { .. })
    }

    pub fn lease_expires_at(&self) -> Option<i64> {
        match self {
            AccessDecision::Allowed { lease_expires_at } => Some(*lease_expires_at),
            _ => None,
        }
    }

    /// Whether the shell may START (or renew) a fetch: scope
    /// granted, context resolved, not revoked. Request
    /// eligibility never requires prior endpoint success, so an
    /// expired lease can always re-verify (design §1.4).
    pub fn may_fetch(&self) -> bool {
        matches!(
            self,
            AccessDecision::LeaseExpired | AccessDecision::Allowed { .. }
        )
    }
}

/// Everything one evaluation needs, snapshotted before any
/// await so a decision can never straddle a character switch.
#[derive(Debug, Clone)]
pub struct AuthoritySnapshot {
    pub character_id: i64,
    pub grant_generation: i64,
    /// Actually granted scopes from `token_meta` (the verified
    /// SSO grant), never the requested set.
    pub granted_scopes: HashSet<String>,
    /// The active character's resolved corporation (`None` or
    /// 0 means unresolved membership).
    pub corporation_id: Option<i64>,
    /// Capabilities revoked by a 403 for this exact
    /// (character, generation).
    pub revoked: HashSet<CorpCapability>,
}

impl AuthoritySnapshot {
    pub fn has_scope(&self, capability: CorpCapability) -> bool {
        self.granted_scopes.contains(capability.scope())
    }

    pub fn resolved_corporation(&self) -> Option<i64> {
        self.corporation_id.filter(|id| *id > 0)
    }
}

/// Evaluate one panel against the snapshot and its cached row.
/// Known loss (missing grant, revocation) takes precedence
/// over the lease; the lease takes precedence over stale rows.
pub fn evaluate_access(
    snapshot: &AuthoritySnapshot,
    capability: CorpCapability,
    cached: Option<&CorpCacheRow>,
    now: i64,
) -> AccessDecision {
    if !snapshot.has_scope(capability) {
        return AccessDecision::MissingScope;
    }
    if capability.needs_corporation() && snapshot.resolved_corporation().is_none() {
        return AccessDecision::ResolvingCorporation;
    }
    if snapshot.revoked.contains(&capability) {
        return AccessDecision::Denied;
    }
    match cached {
        Some(row)
            if row.character_id == snapshot.character_id
                && row.grant_generation == snapshot.grant_generation
                && row.capability == capability.storage_key() =>
        {
            if lease_valid(row.validated_at, now) {
                AccessDecision::Allowed {
                    lease_expires_at: lease_expires_at(row.validated_at),
                }
            } else {
                AccessDecision::LeaseExpired
            }
        }
        // A row stamped for another owner is invisible here:
        // it neither authorizes nor denies this panel.
        _ => AccessDecision::LeaseExpired,
    }
}

/// Whether an endpoint error is the capability denial that
/// revokes immediately (HTTP 403 only). `EsiError::Reauthorize`
/// is exactly the `from_status(403)` mapping, so it stays a
/// denial; a rejected refresh token (`EsiError::RefreshRejected`
/// / `AuthError::RefreshRejected`) is an authentication lapse,
/// not role/scope proof: it must never purge payloads or record
/// a revocation (spec section 5.3, card #649 repair).
pub fn is_capability_denial(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Esi(EsiError::Reauthorize)
            | AppError::Esi(EsiError::Status(403))
            | AppError::Esi(EsiError::StatusMessage(403, _))
    )
}

/// Whether an endpoint error is a rejected refresh token: the
/// panel lands as `AuthorizationExpired` (rows hidden, cache
/// retained, no revocation) and recovers only by signing in
/// again.
pub fn is_refresh_rejected(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Esi(EsiError::RefreshRejected)
            | AppError::Auth(crate::error::AuthError::RefreshRejected)
    )
}

/// Minimum seconds between explicit Check access probes for a
/// denied panel (spec sections 4.2 and 5.2: at most once per
/// hour, or after a new grant — a new grant advances the
/// generation, which also clears the denial itself).
pub const CHECK_ACCESS_INTERVAL_SECS: i64 = 3600;

/// Whether an explicit Check access probe is due at `now`.
/// `None` (never checked this session) is always due; equality
/// with the interval boundary is due.
pub fn check_access_due(last_check_at: Option<i64>, now: i64) -> bool {
    match last_check_at {
        None => true,
        Some(last) => now >= last.saturating_add(CHECK_ACCESS_INTERVAL_SECS),
    }
}

/// Seconds until the next Check access probe is due (`None`
/// when one may run now).
pub fn check_access_seconds_remaining(last_check_at: Option<i64>, now: i64) -> Option<i64> {
    let last = last_check_at?;
    let remaining = last.saturating_add(CHECK_ACCESS_INTERVAL_SECS) - now;
    (remaining > 0).then_some(remaining)
}

/// Load the authority snapshot for one character (short sync
/// reads only; the caller never holds the DB lock across an
/// await). `corporation_id` comes from the character row the
/// caller already resolved.
pub fn load_snapshot(
    conn: &rusqlite::Connection,
    character_id: i64,
    corporation_id: Option<i64>,
) -> crate::error::AppResult<AuthoritySnapshot> {
    tracing::debug!("[CORP] load_snapshot character_id={}", character_id);
    let grant_generation = repositories::corp_grant_generation(conn, character_id)?;
    let granted_scopes: HashSet<String> = repositories::get_token_meta(conn, character_id)?
        .map(|meta| {
            meta.scopes
                .split_whitespace()
                .map(|scope| scope.to_string())
                .collect()
        })
        .unwrap_or_default();
    let revoked: HashSet<CorpCapability> =
        repositories::list_corp_revocations(conn, character_id, grant_generation)?
            .iter()
            .filter_map(|key| CorpCapability::from_storage_key(key))
            .collect();
    Ok(AuthoritySnapshot {
        character_id,
        grant_generation,
        granted_scopes,
        corporation_id,
        revoked,
    })
}

/// Read one panel's cached payload through the full fence.
/// Expired rows are treated as absent (kept only for possible
/// revalidation); a payload of the wrong variant or stamped
/// for another owner is invisible. Returns the payload plus
/// its fetch/validation instants for provenance display.
pub fn read_cached_payload(
    conn: &rusqlite::Connection,
    snapshot: &AuthoritySnapshot,
    capability: CorpCapability,
    now: i64,
) -> crate::error::AppResult<Option<(PanelPayload, i64, i64)>> {
    tracing::debug!(
        "[CORP] read_cached_payload character_id={} generation={} capability={}",
        snapshot.character_id,
        snapshot.grant_generation,
        capability.storage_key()
    );
    let Some(row) = repositories::get_corp_cache(
        conn,
        snapshot.character_id,
        snapshot.grant_generation,
        capability.storage_key(),
    )?
    else {
        return Ok(None);
    };
    let decision = evaluate_access(snapshot, capability, Some(&row), now);
    if !decision.is_allowed() {
        return Ok(None);
    }
    let Some(payload) = PanelPayload::from_cache_json(&row.payload_json) else {
        tracing::warn!(
            "[CORP] cached payload does not parse capability={}",
            capability.storage_key()
        );
        return Ok(None);
    };
    if payload.capability() != capability {
        tracing::warn!(
            "[CORP] cached payload variant mismatch capability={}",
            capability.storage_key()
        );
        return Ok(None);
    }
    Ok(Some((payload, row.fetched_at, row.validated_at)))
}

/// Publish one freshly fetched payload under both fence keys.
/// Fails (`None`) when the payload cannot serialize: a failed
/// publication is not a refresh success and renews no lease.
pub fn publish_payload(
    conn: &rusqlite::Connection,
    snapshot: &AuthoritySnapshot,
    payload: &PanelPayload,
    fetched_at: i64,
) -> crate::error::AppResult<bool> {
    let capability = payload.capability();
    tracing::debug!(
        "[CORP] publish_payload character_id={} generation={} capability={}",
        snapshot.character_id,
        snapshot.grant_generation,
        capability.storage_key()
    );
    let Some(payload_json) = payload.to_cache_json() else {
        tracing::warn!(
            "[CORP] payload serialization failed capability={}",
            capability.storage_key()
        );
        return Ok(false);
    };
    repositories::upsert_corp_cache(
        conn,
        &CorpCacheRow {
            character_id: snapshot.character_id,
            grant_generation: snapshot.grant_generation,
            capability: capability.storage_key().to_string(),
            payload_json,
            fetched_at,
            validated_at: fetched_at,
        },
    )?;
    Ok(true)
}

/// Record an immediate 403 revocation for one
/// (capability, generation) and purge its payload. Unaffected
/// capabilities keep their leases.
pub fn record_denial(
    conn: &rusqlite::Connection,
    snapshot: &AuthoritySnapshot,
    capability: CorpCapability,
    now: i64,
) -> crate::error::AppResult<()> {
    tracing::debug!(
        "[CORP] record_denial character_id={} generation={} capability={}",
        snapshot.character_id,
        snapshot.grant_generation,
        capability.storage_key()
    );
    repositories::revoke_corp_capability(
        conn,
        snapshot.character_id,
        snapshot.grant_generation,
        capability.storage_key(),
        now,
    )
}

/// Clear one recorded denial after a successful explicit
/// Check access probe re-validated the endpoint for this exact
/// (capability, generation). Only the revocation marker is
/// removed; the caller publishes the freshly fetched payload
/// through [`publish_payload`] as usual.
pub fn clear_denial(
    conn: &rusqlite::Connection,
    snapshot: &AuthoritySnapshot,
    capability: CorpCapability,
) -> crate::error::AppResult<()> {
    tracing::debug!(
        "[CORP] clear_denial character_id={} generation={} capability={}",
        snapshot.character_id,
        snapshot.grant_generation,
        capability.storage_key()
    );
    repositories::clear_corp_revocation(
        conn,
        snapshot.character_id,
        snapshot.grant_generation,
        capability.storage_key(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::CharacterRoles;
    use crate::storage::db;
    use crate::storage::repositories::{CharacterRow, TokenMetaRow};

    const T0: i64 = 1_800_000_000;

    fn snapshot(
        character_id: i64,
        generation: i64,
        corporation_id: Option<i64>,
        scopes: &[&str],
    ) -> AuthoritySnapshot {
        AuthoritySnapshot {
            character_id,
            grant_generation: generation,
            granted_scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
            corporation_id,
            revoked: HashSet::new(),
        }
    }

    fn wallets_payload() -> PanelPayload {
        PanelPayload::CorpWallets(vec![super::super::CorpWalletDivisionBalance {
            division: 1,
            balance_minor: 123_456,
        }])
    }

    #[test]
    fn lease_boundary_expires_at_exactly_3600_seconds() {
        assert!(lease_valid(T0, T0 + 3_599), "one second early still serves");
        assert!(!lease_valid(T0, T0 + 3_600), "equality locks (spec 5.3)");
        assert!(!lease_valid(T0, T0 + 3_601), "expired is treated as absent");
        assert_eq!(lease_seconds_remaining(T0, T0), Some(3600));
        assert_eq!(lease_seconds_remaining(T0, T0 + 3_600), None);
    }

    #[test]
    fn missing_scope_and_unresolved_corp_gate_before_lease() {
        let scope = CorpCapability::CorpWallets.scope();
        let without = snapshot(1, 1, Some(100), &[]);
        assert_eq!(
            evaluate_access(&without, CorpCapability::CorpWallets, None, T0),
            AccessDecision::MissingScope
        );
        // Self endpoints need no corporation; management ones do.
        let unresolved = snapshot(1, 1, None, &[scope, CorpCapability::OwnRoles.scope()]);
        assert_eq!(
            evaluate_access(&unresolved, CorpCapability::CorpWallets, None, T0),
            AccessDecision::ResolvingCorporation
        );
        assert_eq!(
            evaluate_access(&unresolved, CorpCapability::OwnRoles, None, T0),
            AccessDecision::LeaseExpired,
            "own roles stay fetchable while membership resolves"
        );
        // Corporation 0 during reauth is unresolved, not departure.
        let zero = snapshot(1, 1, Some(0), &[scope]);
        assert_eq!(
            evaluate_access(&zero, CorpCapability::CorpWallets, None, T0),
            AccessDecision::ResolvingCorporation
        );
    }

    #[test]
    fn fenced_reads_isolate_two_characters_of_the_same_corp() {
        let conn = db::open_in_memory().expect("db opens");
        let scope = CorpCapability::CorpWallets.scope();
        let alice = snapshot(1, 1, Some(100), &[scope]);
        let bob = snapshot(2, 1, Some(100), &[scope]);
        assert!(publish_payload(&conn, &alice, &wallets_payload(), T0).expect("alice publishes"));
        let alice_read = read_cached_payload(&conn, &alice, CorpCapability::CorpWallets, T0 + 10)
            .expect("alice read");
        assert!(alice_read.is_some(), "owner reads her own rows");
        let bob_read = read_cached_payload(&conn, &bob, CorpCapability::CorpWallets, T0 + 10)
            .expect("bob read");
        assert!(
            bob_read.is_none(),
            "same corporation, different character: zero bleed"
        );
        // The cache row itself is fenced: list under Bob is empty.
        assert!(repositories::list_corp_cache(&conn, 2, 1)
            .expect("bob list")
            .is_empty());
        assert_eq!(
            repositories::list_corp_cache(&conn, 1, 1)
                .expect("alice list")
                .len(),
            1
        );
    }

    #[test]
    fn generation_bump_invalidates_prior_rows_immediately() {
        let conn = db::open_in_memory().expect("db opens");
        let scope = CorpCapability::CorpWallets.scope();
        let gen1 = snapshot(1, 1, Some(100), &[scope]);
        assert!(publish_payload(&conn, &gen1, &wallets_payload(), T0).expect("publish gen1"));
        // Same character, same instant, next generation: invisible.
        let gen2 = snapshot(1, 2, Some(100), &[scope]);
        assert!(
            read_cached_payload(&conn, &gen2, CorpCapability::CorpWallets, T0)
                .expect("gen2 read")
                .is_none(),
            "a new grant generation fences out every prior row"
        );
        assert_eq!(
            evaluate_access(&gen2, CorpCapability::CorpWallets, None, T0),
            AccessDecision::LeaseExpired,
            "the new generation may re-verify by fetching"
        );
    }

    #[test]
    fn expired_lease_serves_nothing_but_keeps_fetch_eligible() {
        let conn = db::open_in_memory().expect("db opens");
        let scope = CorpCapability::CorpWallets.scope();
        let snap = snapshot(1, 1, Some(100), &[scope]);
        assert!(publish_payload(&conn, &snap, &wallets_payload(), T0).expect("publish"));
        assert!(
            read_cached_payload(&conn, &snap, CorpCapability::CorpWallets, T0 + 3_599)
                .expect("inside lease")
                .is_some()
        );
        assert!(
            read_cached_payload(&conn, &snap, CorpCapability::CorpWallets, T0 + 3_601)
                .expect("outside lease")
                .is_none(),
            "expired cache is never silently served"
        );
        let row = repositories::get_corp_cache(&conn, 1, 1, "corp_wallets")
            .expect("raw row")
            .expect("row retained for revalidation");
        let decision = evaluate_access(&snap, CorpCapability::CorpWallets, Some(&row), T0 + 3_601);
        assert_eq!(decision, AccessDecision::LeaseExpired);
        assert!(decision.may_fetch(), "expired lease re-verifies online");
    }

    #[test]
    fn denial_revokes_only_that_capability_and_generation() {
        let conn = db::open_in_memory().expect("db opens");
        let wallet_scope = CorpCapability::CorpWallets.scope();
        let roles_scope = CorpCapability::OwnRoles.scope();
        let mut snap = snapshot(1, 1, Some(100), &[wallet_scope, roles_scope]);
        assert!(publish_payload(&conn, &snap, &wallets_payload(), T0).expect("wallets publish"));
        assert!(publish_payload(
            &conn,
            &snap,
            &PanelPayload::OwnRoles(CharacterRoles {
                roles: vec!["Accountant".to_string()],
                ..Default::default()
            }),
            T0,
        )
        .expect("roles publish"));

        record_denial(&conn, &snap, CorpCapability::CorpWallets, T0 + 5).expect("revoke wallets");
        snap.revoked.insert(CorpCapability::CorpWallets);
        assert_eq!(
            evaluate_access(&snap, CorpCapability::CorpWallets, None, T0 + 6),
            AccessDecision::Denied
        );
        assert!(
            !evaluate_access(&snap, CorpCapability::CorpWallets, None, T0 + 6).may_fetch(),
            "a denied capability never enters a retry loop"
        );
        assert!(
            repositories::get_corp_cache(&conn, 1, 1, "corp_wallets")
                .expect("purge check")
                .is_none(),
            "the denied payload is purged, not kept behind a flag"
        );
        // Sibling capability and its lease are untouched.
        assert!(
            read_cached_payload(&conn, &snap, CorpCapability::OwnRoles, T0 + 6)
                .expect("roles read")
                .is_some()
        );
        // A new generation starts clean: the old denial does not
        // fence the fresh grant.
        let fresh = load_snapshot_after_grant_change(&conn);
        assert!(fresh.revoked.is_empty(), "revocation is generation-scoped");
        assert_eq!(fresh.grant_generation, 2);
    }

    fn load_snapshot_after_grant_change(conn: &rusqlite::Connection) -> AuthoritySnapshot {
        let generation =
            repositories::advance_corp_grant_generation(conn, 1).expect("advance generation");
        assert_eq!(generation, 1, "first explicit advance from unset");
        repositories::advance_corp_grant_generation(conn, 1).expect("advance again");
        let revoked: HashSet<CorpCapability> = repositories::list_corp_revocations(conn, 1, 2)
            .expect("revocations of gen2")
            .iter()
            .filter_map(|key| CorpCapability::from_storage_key(key))
            .collect();
        AuthoritySnapshot {
            character_id: 1,
            grant_generation: 2,
            granted_scopes: HashSet::new(),
            corporation_id: Some(100),
            revoked,
        }
    }

    #[test]
    fn only_403_is_a_capability_denial_401_is_not() {
        // `Reauthorize` is exactly the from_status(403) mapping.
        assert!(is_capability_denial(&AppError::Esi(EsiError::Reauthorize)));
        assert!(is_capability_denial(&AppError::Esi(EsiError::Status(403))));
        assert!(is_capability_denial(&AppError::Esi(
            EsiError::StatusMessage(403, "denied".to_string())
        )));
        assert!(!is_capability_denial(&AppError::Esi(
            EsiError::Unauthorized
        )));
        assert!(!is_capability_denial(&AppError::Esi(EsiError::Status(500))));
        assert!(!is_capability_denial(&AppError::Esi(
            EsiError::RateLimited { reset_secs: 60 }
        )));
    }

    #[test]
    fn refresh_rejected_is_never_a_capability_denial() {
        // Card #649 repair (review P1-1): a dead refresh token
        // is an authentication lapse in EITHER spelling, never
        // the 403 class that purges and revokes.
        for error in [
            AppError::Esi(EsiError::RefreshRejected),
            AppError::Auth(crate::error::AuthError::RefreshRejected),
        ] {
            assert!(
                !is_capability_denial(&error),
                "refresh rejection must not purge/revoke: {error:?}"
            );
            assert!(is_refresh_rejected(&error));
        }
        assert!(!is_refresh_rejected(&AppError::Esi(EsiError::Reauthorize)));
        assert!(!is_refresh_rejected(&AppError::Esi(EsiError::Unauthorized)));
    }

    #[test]
    fn refresh_rejected_keeps_cache_and_relogin_recovers_access() {
        // End to end at the authority/storage level (review
        // P1-1): seed a granted cache row, drive the
        // RefreshRejected classification exactly as the shell
        // fetch does, and prove zero purge + zero revocation;
        // then simulate a same-scope re-login (set_token_meta
        // plus the landing generation advance) and prove the
        // Allowed path is reachable again instead of Denied
        // sticking forever.
        let conn = db::open_in_memory().expect("db opens");
        let scope = CorpCapability::CorpWallets.scope();
        repositories::set_token_meta(
            &conn,
            &TokenMetaRow {
                character_id: 1,
                scopes: scope.to_string(),
                expires_at: T0,
            },
        )
        .expect("first grant");
        let snap = load_snapshot(&conn, 1, Some(100)).expect("snapshot");
        assert_eq!(snap.grant_generation, 1);
        assert!(publish_payload(&conn, &snap, &wallets_payload(), T0).expect("publish"));

        // The shell classification for a dead refresh token:
        // NOT a denial, so record_denial never runs.
        let error = AppError::Esi(EsiError::RefreshRejected);
        assert!(!is_capability_denial(&error));
        assert!(is_refresh_rejected(&error));
        assert!(
            repositories::get_corp_cache(&conn, 1, 1, "corp_wallets")
                .expect("row read")
                .is_some(),
            "refresh rejection purges nothing: the row stays on disk, hidden"
        );
        assert!(
            repositories::list_corp_revocations(&conn, 1, 1)
                .expect("revocations")
                .is_empty(),
            "refresh rejection records no revocation"
        );
        // The expired-auth decision itself is not Allowed and
        // never fetch-eligible (no retry loop against a dead
        // refresh token); it also never serves the hidden row.
        let expired = AccessDecision::AuthorizationExpired;
        assert!(!expired.is_allowed());
        assert!(!expired.may_fetch());

        // Same-scope re-login: set_token_meta preserves the
        // generation (ordinary-refresh rule), and the login
        // landing advance is what recovers the panel.
        repositories::set_token_meta(
            &conn,
            &TokenMetaRow {
                character_id: 1,
                scopes: scope.to_string(),
                expires_at: T0 + 10,
            },
        )
        .expect("same-scope re-login meta");
        assert_eq!(
            repositories::corp_grant_generation(&conn, 1).expect("generation"),
            1,
            "same scope set alone still preserves the generation"
        );
        repositories::advance_corp_grant_generation(&conn, 1).expect("login landing advance");
        let recovered = load_snapshot(&conn, 1, Some(100)).expect("recovered snapshot");
        assert_eq!(recovered.grant_generation, 2);
        assert!(recovered.revoked.is_empty());
        let decision = evaluate_access(&recovered, CorpCapability::CorpWallets, None, T0 + 20);
        assert_eq!(
            decision,
            AccessDecision::LeaseExpired,
            "after re-login the panel re-verifies instead of staying Denied"
        );
        assert!(decision.may_fetch());
        // A fresh publish under the new generation reaches
        // Allowed again.
        assert!(
            publish_payload(&conn, &recovered, &wallets_payload(), T0 + 20).expect("republish")
        );
        assert!(
            read_cached_payload(&conn, &recovered, CorpCapability::CorpWallets, T0 + 30)
                .expect("recovered read")
                .is_some(),
            "the Allowed path is reachable again after re-login"
        );
    }

    #[test]
    fn scope_reduction_purges_earlier_generation_rows_from_disk() {
        // Task 4 / spec section 5.3: the transaction that bumps
        // the generation deletes earlier-generation payloads
        // and revocations; current-generation rows survive.
        let conn = db::open_in_memory().expect("db opens");
        let scope = CorpCapability::CorpWallets.scope();
        repositories::set_token_meta(
            &conn,
            &TokenMetaRow {
                character_id: 7,
                scopes: format!("publicData {scope}"),
                expires_at: T0,
            },
        )
        .expect("grant at generation 1");
        let gen1 = snapshot(7, 1, Some(100), &[scope]);
        assert!(publish_payload(&conn, &gen1, &wallets_payload(), T0).expect("publish gen1"));
        record_denial(&conn, &gen1, CorpCapability::CorpStructures, T0).expect("deny gen1");

        repositories::set_token_meta(
            &conn,
            &TokenMetaRow {
                character_id: 7,
                scopes: "publicData".to_string(),
                expires_at: T0,
            },
        )
        .expect("scope reduction bumps to generation 2");
        assert_eq!(
            repositories::corp_grant_generation(&conn, 7).expect("generation"),
            2
        );
        assert!(
            repositories::get_corp_cache(&conn, 7, 1, "corp_wallets")
                .expect("old row read")
                .is_none(),
            "the generation-1 payload is gone from disk, not merely fenced out"
        );
        assert!(
            repositories::list_corp_revocations(&conn, 7, 1)
                .expect("old revocations")
                .is_empty(),
            "earlier-generation revocations are purged with the payloads"
        );
        // A row published under the NEW generation survives a
        // later same-set refresh (no bump, no purge).
        let gen2 = snapshot(7, 2, Some(100), &[scope]);
        assert!(publish_payload(&conn, &gen2, &wallets_payload(), T0).expect("publish gen2"));
        repositories::set_token_meta(
            &conn,
            &TokenMetaRow {
                character_id: 7,
                scopes: "publicData".to_string(),
                expires_at: T0 + 1,
            },
        )
        .expect("same-set refresh");
        assert!(
            repositories::get_corp_cache(&conn, 7, 2, "corp_wallets")
                .expect("current row read")
                .is_some(),
            "current-generation rows survive"
        );
    }

    #[test]
    fn check_access_is_due_at_most_once_per_hour() {
        assert!(check_access_due(None, T0), "never checked is due");
        assert!(!check_access_due(Some(T0), T0 + 3_599));
        assert!(
            check_access_due(Some(T0), T0 + 3_600),
            "the one-hour boundary itself is due"
        );
        assert_eq!(check_access_seconds_remaining(None, T0), None);
        assert_eq!(
            check_access_seconds_remaining(Some(T0), T0 + 60),
            Some(3_540)
        );
        assert_eq!(check_access_seconds_remaining(Some(T0), T0 + 3_600), None);
    }

    #[test]
    fn clear_denial_reopens_only_that_capability() {
        let conn = db::open_in_memory().expect("db opens");
        let scope = CorpCapability::CorpWallets.scope();
        let snap = snapshot(1, 1, Some(100), &[scope]);
        record_denial(&conn, &snap, CorpCapability::CorpWallets, T0).expect("deny");
        assert_eq!(
            repositories::list_corp_revocations(&conn, 1, 1).expect("listed"),
            vec!["corp_wallets".to_string()]
        );
        clear_denial(&conn, &snap, CorpCapability::CorpWallets).expect("clear after probe");
        assert!(repositories::list_corp_revocations(&conn, 1, 1)
            .expect("listed after clear")
            .is_empty());
    }

    #[test]
    fn grant_generation_advances_only_on_scope_set_change() {
        let conn = db::open_in_memory().expect("db opens");
        let row = |scopes: &str| TokenMetaRow {
            character_id: 7,
            scopes: scopes.to_string(),
            expires_at: T0,
        };
        assert_eq!(
            repositories::corp_grant_generation(&conn, 7).expect("unset reads 0"),
            0
        );
        repositories::set_token_meta(&conn, &row("publicData esi-a.v1")).expect("first grant");
        assert_eq!(
            repositories::corp_grant_generation(&conn, 7).expect("first grant bumps"),
            1
        );
        // Same SET, different order: an ordinary refresh.
        repositories::set_token_meta(&conn, &row("esi-a.v1 publicData")).expect("refresh");
        assert_eq!(
            repositories::corp_grant_generation(&conn, 7).expect("refresh preserves"),
            1
        );
        repositories::set_token_meta(&conn, &row("publicData esi-a.v1 esi-b.v1"))
            .expect("step-up widens");
        assert_eq!(
            repositories::corp_grant_generation(&conn, 7).expect("widening bumps"),
            2
        );
        repositories::set_token_meta(&conn, &row("publicData")).expect("scope reduction");
        assert_eq!(
            repositories::corp_grant_generation(&conn, 7).expect("reduction bumps"),
            3
        );
    }

    #[test]
    fn delete_character_cascades_every_corporation_row() {
        let conn = db::open_in_memory().expect("db opens");
        for id in [1i64, 2] {
            repositories::upsert_character(
                &conn,
                &CharacterRow {
                    character_id: id,
                    name: format!("Pilot {id}"),
                    corporation_id: 100,
                    alliance_id: None,
                    is_active: id == 1,
                },
            )
            .expect("character row");
            repositories::set_token_meta(
                &conn,
                &TokenMetaRow {
                    character_id: id,
                    scopes: CorpCapability::CorpWallets.scope().to_string(),
                    expires_at: T0,
                },
            )
            .expect("token meta");
            let snap = snapshot(id, 1, Some(100), &[CorpCapability::CorpWallets.scope()]);
            assert!(publish_payload(&conn, &snap, &wallets_payload(), T0).expect("publish"));
            record_denial(&conn, &snap, CorpCapability::CorpStructures, T0).expect("deny one");
        }
        assert!(repositories::delete_character(&conn, 1).expect("delete pilot 1"));
        assert_eq!(
            repositories::corp_grant_generation(&conn, 1).expect("gone reads 0"),
            0
        );
        assert!(repositories::list_corp_cache(&conn, 1, 1)
            .expect("deleted cache list")
            .is_empty());
        assert!(repositories::list_corp_revocations(&conn, 1, 1)
            .expect("deleted revocations")
            .is_empty());
        // The other character of the same corporation is intact.
        assert_eq!(
            repositories::list_corp_cache(&conn, 2, 1)
                .expect("survivor cache")
                .len(),
            1
        );
        assert_eq!(
            repositories::corp_grant_generation(&conn, 2).expect("survivor generation"),
            1
        );
    }

    #[test]
    fn pairwise_panels_gate_independently_on_one_scope_each() {
        // Grant exactly one capability at a time: that panel is
        // fetch-eligible, every other panel is MissingScope. No
        // blanket Director toggle, no alt-token substitution.
        for granted in CorpCapability::ALL {
            let snap = snapshot(1, 1, Some(100), &[granted.scope()]);
            for panel in CorpCapability::ALL {
                let decision = evaluate_access(&snap, panel, None, T0);
                if panel == granted {
                    assert_eq!(
                        decision,
                        AccessDecision::LeaseExpired,
                        "{} granted must be fetch-eligible",
                        panel.label()
                    );
                } else {
                    assert_eq!(
                        decision,
                        AccessDecision::MissingScope,
                        "{} must stay locked when {} alone is granted",
                        panel.label(),
                        granted.label()
                    );
                }
            }
        }
    }
}
