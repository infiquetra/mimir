//! zKill correlation tests (`combat_aar::correlation`):
//! classification, signal weights, thresholds, the
//! ship-type Probable cap, greedy one-to-one assignment,
//! ambiguity, and determinism.

use std::collections::HashSet;

use super::parser_and_correlation::*;
use super::*;
use crate::combat_aar::hp_to_tenths;
use crate::names::fitting_types::FittingTypes;

fn event(second: i64, body: &str) -> DamageEvent {
    let mut parsed = parse_combat_body(body, None).expect("fixture line parses");
    parsed.second_offset = second;
    parsed
}

fn fight(bodies: &[&str]) -> Encounter {
    Encounter {
        started_at: Some("2026.11.28 10:00:00".to_string()),
        events: bodies
            .iter()
            .enumerate()
            .map(|(i, body)| event(i as i64, body))
            .collect(),
    }
}

fn attacker(
    name: Option<&str>,
    ship: Option<&str>,
    weapon: Option<&str>,
    damage_hp: i64,
    final_blow: bool,
    is_player: bool,
    sort_key: i64,
) -> KillmailAttackerInput {
    KillmailAttackerInput {
        character_name: name.map(str::to_string),
        ship_name: ship.map(str::to_string),
        weapon_name: weapon.map(str::to_string),
        damage_done_tenths: hp_to_tenths(damage_hp),
        final_blow,
        is_player,
        sort_key,
    }
}

fn knowledge() -> TypeKnowledge {
    static TYPES: std::sync::OnceLock<FittingTypes> = std::sync::OnceLock::new();
    let types = TYPES.get_or_init(|| FittingTypes::load_bundled().expect("bundled catalogue"));
    let mut knowledge = TypeKnowledge::from_fitting_types(types);
    knowledge
        .npc_names
        .insert(normalize_actor_name("Serpentis Watchman"));
    knowledge
}

#[test]
fn classification_table_and_substring_guard() {
    let knowledge = knowledge();
    let names: HashSet<String> = ["artem s3", "sabre"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(
        classify_actor("Artem S3", &names, &knowledge, true),
        ActorClass::Player
    );
    assert_eq!(
        classify_actor("Serpentis Watchman", &names, &knowledge, true),
        ActorClass::Npc
    );
    assert_eq!(
        classify_actor("Hurricane", &names, &knowledge, true),
        ActorClass::ShipType
    );
    // Matches both an attacker name and a ship type.
    assert_eq!(
        classify_actor("Sabre", &names, &knowledge, true),
        ActorClass::Ambiguous
    );
    // Exact match only: never substring.
    assert_eq!(
        classify_actor("Sabre Fleet Issue Pilot", &names, &knowledge, true),
        ActorClass::Player
    );
    // Hull name with no player attackers reads as NPC display.
    assert_eq!(
        classify_actor("Hurricane", &names, &knowledge, false),
        ActorClass::Npc
    );
}

#[test]
fn name_alone_reaches_confirmed_at_corrected_weight() {
    let fight = fight(&["300 from Artem S3 - Mystery Gun - Hits"]);
    let attackers = vec![
        attacker(Some("Artem S3"), Some("Hurricane"), None, 0, false, true, 1),
        attacker(
            Some("Other Pilot"),
            Some("Rifter"),
            None,
            900,
            false,
            true,
            2,
        ),
    ];
    let outcome = correlate(&fight, &attackers, &knowledge());
    assert_eq!(outcome.correlated.len(), 1);
    let hit = &outcome.correlated[0];
    assert_eq!(hit.score_milli, 750);
    assert_eq!(hit.confidence, CorrelationConfidence::Confirmed);
    assert_eq!(hit.signals, vec!["name match"]);
}

#[test]
fn sole_attacker_bonus_stacks_with_name() {
    let fight = fight(&["300 from Vex Kalari - Mystery Gun - Hits"]);
    let attackers = vec![attacker(
        Some("Vex Kalari"),
        Some("Rifter"),
        None,
        0,
        false,
        true,
        1,
    )];
    let outcome = correlate(&fight, &attackers, &knowledge());
    assert_eq!(outcome.correlated.len(), 1);
    assert_eq!(outcome.correlated[0].score_milli, 850);
    assert_eq!(
        outcome.correlated[0].signals,
        vec!["name match", "sole attacker"]
    );
}

#[test]
fn ship_plus_damage_reaches_probable_never_confirmed() {
    let fight = fight(&["1100 from Sabre - Nova Rocket - Hits"]);
    let attackers = vec![attacker(
        Some("Dax Rho"),
        Some("Sabre"),
        None,
        1250,
        false,
        true,
        1,
    )];
    let outcome = correlate(&fight, &attackers, &knowledge());
    assert_eq!(outcome.correlated.len(), 1);
    assert_eq!(outcome.correlated[0].score_milli, 500);
    assert_eq!(
        outcome.correlated[0].confidence,
        CorrelationConfidence::Probable
    );
}

#[test]
fn ship_type_cap_holds_even_with_every_signal() {
    // Ship + weapon + damage + final blow would sum past
    // Confirmed; the band still caps at Probable.
    let fight = fight(&[
        "100 from Decoy Pilot - Nova Rocket - Hits",
        "1100 from Sabre - Nova Rocket - Wrecks",
    ]);
    let attackers = vec![
        attacker(
            Some("Dax Rho"),
            Some("Sabre"),
            Some("Nova Rocket"),
            1100,
            true,
            true,
            1,
        ),
        attacker(
            Some("Decoy Pilot"),
            Some("Rifter"),
            None,
            100,
            false,
            true,
            2,
        ),
    ];
    let outcome = correlate(&fight, &attackers, &knowledge());
    let sabre = outcome
        .correlated
        .iter()
        .find(|hit| hit.actor_name == "Sabre")
        .expect("sabre correlated");
    assert!(sabre.score_milli >= 750, "score {}", sabre.score_milli);
    assert_eq!(sabre.confidence, CorrelationConfidence::Probable);
}

#[test]
fn damage_proportion_alone_never_correlates() {
    // Two player attackers keep the sole-participant
    // signal off, isolating S-DMG exactly as design T2.2
    // intends ("damage alone 0.20 -> none").
    let fight = fight(&["1000 from Mystery Pilot - Nova Rocket - Hits"]);
    let attackers = vec![
        attacker(
            Some("Someone Else"),
            Some("Rifter"),
            Some("Other Gun"),
            1000,
            false,
            true,
            1,
        ),
        attacker(
            Some("Second Pilot"),
            Some("Rifter"),
            None,
            10,
            false,
            true,
            2,
        ),
    ];
    let outcome = correlate(&fight, &attackers, &knowledge());
    assert!(outcome.correlated.is_empty());
    assert_eq!(outcome.unattributed_tenths, hp_to_tenths(1000));
}

#[test]
fn damage_ratio_awards_full_half_and_never_subtracts() {
    let score_for = |killmail_damage: i64| -> i32 {
        let fight = fight(&["1000 from Artem S3 - Mystery Gun - Hits"]);
        let attackers = vec![
            attacker(
                Some("Artem S3"),
                Some("Hurricane"),
                None,
                killmail_damage,
                false,
                true,
                1,
            ),
            attacker(Some("Filler"), Some("Rifter"), None, 5, false, true, 2),
        ];
        correlate(&fight, &attackers, &knowledge()).correlated[0].score_milli
    };
    assert_eq!(score_for(1000), 950); // name + full damage
    assert_eq!(score_for(2000), 850); // ratio 0.50 -> half
    assert_eq!(score_for(100_000), 750); // mismatch never subtracts
}

#[test]
fn npc_damage_never_binds_to_player_attacker() {
    let fight = fight(&[
        "3000 from Artem S3 - Mystery Gun - Hits",
        "1400 from Serpentis Watchman - Inferno Light Missile - Hits",
    ]);
    let attackers = vec![
        attacker(
            Some("Artem S3"),
            Some("Hurricane"),
            None,
            3000,
            false,
            true,
            1,
        ),
        attacker(
            None,
            Some("Serpentis Watchman"),
            None,
            1400,
            false,
            false,
            2,
        ),
    ];
    let outcome = correlate(&fight, &attackers, &knowledge());
    assert!(outcome.conserves());
    assert_eq!(outcome.npc_tenths, hp_to_tenths(1400));
    assert_eq!(outcome.correlated.len(), 1);
    assert_eq!(outcome.correlated[0].actor_name, "Artem S3");
    // name + damage + sole (one player attacker, one player actor)
    assert_eq!(outcome.correlated[0].score_milli, 1000);
}

#[test]
fn greedy_assignment_is_one_to_one_and_highest_first() {
    // Design T3.2 shape: A->X 950 claims X, then B->Y 500
    // stands (B->X died with X, no false ambiguity).
    let fight = fight(&[
        "4200 from Artem S3 - Mystery Gun - Hits",
        "2600 from Hurricane - Mystery Gun - Hits",
    ]);
    let attackers = vec![
        attacker(
            Some("Artem S3"),
            Some("Hurricane"),
            None,
            4200,
            false,
            true,
            1,
        ),
        attacker(
            Some("Pell Ivo"),
            Some("Hurricane"),
            None,
            2000,
            false,
            true,
            2,
        ),
    ];
    let outcome = correlate(&fight, &attackers, &knowledge());
    assert_eq!(outcome.correlated.len(), 2);
    let mut actors: Vec<&str> = outcome
        .correlated
        .iter()
        .map(|hit| hit.actor_name.as_str())
        .collect();
    actors.sort();
    assert_eq!(actors, vec!["Artem S3", "Hurricane"]);
    let hull = outcome
        .correlated
        .iter()
        .find(|hit| hit.actor_name == "Hurricane")
        .expect("hull correlated");
    assert_eq!(hull.character_name.as_deref(), Some("Pell Ivo"));
    assert_eq!(hull.confidence, CorrelationConfidence::Probable);
    assert!(outcome.uncorrelated_attackers.is_empty());
}

#[test]
fn equal_sabre_candidates_assign_neither() {
    let fight = fight(&["1100 from Sabre - Nova Rocket - Hits"]);
    let attackers = vec![
        attacker(Some("Dax Rho"), Some("Sabre"), None, 1250, false, true, 1),
        attacker(Some("Pell Ivo"), Some("Sabre"), None, 1250, false, true, 2),
    ];
    let outcome = correlate(&fight, &attackers, &knowledge());
    assert!(outcome.correlated.is_empty());
    assert_eq!(
        outcome.reasons.get("Sabre"),
        Some(&UncorrelatedReason::Ambiguous)
    );
    assert_eq!(outcome.uncorrelated_attackers.len(), 2);
    assert!(outcome.conserves());
}

#[test]
fn two_actors_tied_for_one_attacker_both_drop_ambiguous() {
    // Spec T3.3 / R2.5.2 (#641 repair): two distinct log
    // actors score identically (weapon 200 + damage 200 =
    // 400 milli) against ONE attacker. Neither may win —
    // the old rule dropped only the sorted-first actor
    // and correlated the second one's damage.
    let fight = fight(&[
        "500 from Pilot Alpha - Nova Rocket - Hits",
        "500 from Pilot Bravo - Nova Rocket - Hits",
    ]);
    let attackers = vec![attacker(
        Some("Someone Else"),
        Some("Jackdaw"),
        Some("Nova Rocket"),
        500,
        false,
        true,
        1,
    )];
    let outcome = correlate(&fight, &attackers, &knowledge());
    assert!(
        outcome.correlated.is_empty(),
        "tied pairs assign neither: {:?}",
        outcome.correlated
    );
    assert_eq!(
        outcome.reasons.get("Pilot Alpha"),
        Some(&UncorrelatedReason::Ambiguous)
    );
    assert_eq!(
        outcome.reasons.get("Pilot Bravo"),
        Some(&UncorrelatedReason::Ambiguous)
    );
    assert_eq!(outcome.unattributed_tenths, hp_to_tenths(1000));
    assert_eq!(outcome.uncorrelated_attackers.len(), 1);
    assert!(outcome.conserves());
}

#[test]
fn npc_split_reports_unavailable_without_npc_knowledge() {
    // #641 repair (P2-2): the bundled fitting catalogue
    // carries no NPC name table, so without seeded names
    // or a killmail NPC participant an NPC-looking actor
    // is unclassifiable. The split must report
    // unavailable (damage stays Unattributed, identity
    // holds) instead of silently claiming Player with a
    // measured NPC zero. The two-part NPC line also has
    // no weapon field.
    static TYPES: std::sync::OnceLock<FittingTypes> = std::sync::OnceLock::new();
    let types = TYPES.get_or_init(|| FittingTypes::load_bundled().expect("bundled catalogue"));
    let plain = TypeKnowledge::from_fitting_types(types);
    let fight = fight(&["500 from Serpentis Watchman - Hits"]);
    let outcome = correlate(&fight, &[], &plain);
    assert!(!outcome.npc_classification_available);
    assert_eq!(outcome.npc_tenths, 0);
    assert_eq!(outcome.unattributed_tenths, hp_to_tenths(500));
    assert!(outcome.conserves());
    assert_eq!(outcome.unattributed_actors.len(), 1);
    assert!(
        outcome.unattributed_actors[0].weapon_names.is_empty(),
        "hit-quality word must not become a weapon: {:?}",
        outcome.unattributed_actors[0].weapon_names
    );
    // Seeded knowledge flips availability and the split.
    let seeded = knowledge();
    let outcome = correlate(&fight, &[], &seeded);
    assert!(outcome.npc_classification_available);
    assert_eq!(outcome.npc_tenths, hp_to_tenths(500));
    assert!(outcome.conserves());
}

#[test]
fn assignment_is_deterministic_across_100_runs() {
    let fight = fight(&[
        "4200 from Artem S3 - Mystery Gun - Hits",
        "3100 from Kite Mondeo - Scourge Light Missile - Hits",
        "1100 from Sabre - Nova Rocket - Hits",
    ]);
    let attackers = vec![
        attacker(
            Some("Kite Mondeo"),
            Some("Jackdaw"),
            None,
            3100,
            true,
            true,
            9,
        ),
        attacker(
            Some("Artem S3"),
            Some("Hurricane"),
            None,
            4200,
            false,
            true,
            3,
        ),
        attacker(Some("Dax Rho"), Some("Sabre"), None, 1100, false, true, 7),
    ];
    let first = correlate(&fight, &attackers, &knowledge());
    for _ in 0..100 {
        assert_eq!(correlate(&fight, &attackers, &knowledge()), first);
    }
}

#[test]
fn final_blow_timing_fires_only_for_last_actor() {
    let fight = fight(&[
        "500 from Artem S3 - Mystery Gun - Hits",
        "500 from Kite Mondeo - Mystery Gun - Wrecks",
    ]);
    let attackers = vec![
        attacker(Some("Artem S3"), Some("Hurricane"), None, 0, true, true, 1),
        attacker(Some("Kite Mondeo"), Some("Jackdaw"), None, 0, true, true, 2),
    ];
    let outcome = correlate(&fight, &attackers, &knowledge());
    let kite = outcome
        .correlated
        .iter()
        .find(|hit| hit.actor_name == "Kite Mondeo")
        .expect("kite correlated");
    let artem = outcome
        .correlated
        .iter()
        .find(|hit| hit.actor_name == "Artem S3")
        .expect("artem correlated");
    assert!(kite.signals.contains(&"final blow timing"));
    assert!(!artem.signals.contains(&"final blow timing"));
}

#[test]
fn weights_are_named_constants_with_documented_values() {
    assert_eq!(W_NAME, 750);
    assert_eq!(W_SHIP, 300);
    assert_eq!(W_WEAPON, 200);
    assert_eq!(W_DAMAGE, 200);
    assert_eq!(W_DAMAGE_HALF, 100);
    assert_eq!(W_TIME, 150);
    assert_eq!(W_SOLE, 100);
}
