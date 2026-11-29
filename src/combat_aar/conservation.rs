//! Exact damage conservation tests (`combat_aar::conservation`):
//! correlated + unattributed + npc == total incoming, and
//! typed + untyped == total, with zero drift — including
//! odd-tenths splits through the largest-remainder allocator.

use super::parser_and_correlation::*;
use super::*;
use crate::combat_aar::hp_to_tenths;
use crate::daemon::{LogEvent, LogEventKind, LogSource};
use crate::names::fitting_types::FittingTypes;

fn event(second: i64, body: &str) -> DamageEvent {
    let mut parsed = parse_combat_body(body, None).expect("fixture line parses");
    parsed.second_offset = second;
    parsed
}

fn encounter(events: Vec<DamageEvent>) -> Encounter {
    Encounter {
        started_at: Some("2026.11.28 10:00:00".to_string()),
        events,
    }
}

#[test]
fn allocates_odd_tenths_exactly_across_ratios() {
    let omni = WeaponRatios {
        em: 250,
        thermal: 250,
        kinetic: 250,
        explosive: 250,
    };
    let mixed = WeaponRatios {
        em: 333,
        thermal: 111,
        kinetic: 555,
        explosive: 1,
    };
    let single = WeaponRatios {
        em: 0,
        thermal: 0,
        kinetic: 1000,
        explosive: 0,
    };
    for ratios in [omni, mixed, single] {
        for amount in 0..=503 {
            let split = allocate_typed_tenths(amount, ratios);
            assert_eq!(
                split.iter().sum::<Tenths>(),
                amount,
                "amount={amount} ratios={ratios:?}"
            );
            assert!(split.iter().all(|v| *v >= 0));
        }
    }
}

#[test]
fn one_tenth_omni_lands_on_em_by_documented_tie_order() {
    let omni = WeaponRatios {
        em: 1,
        thermal: 1,
        kinetic: 1,
        explosive: 1,
    };
    assert_eq!(allocate_typed_tenths(1, omni), [1, 0, 0, 0]);
    assert_eq!(allocate_typed_tenths(2, omni), [1, 1, 0, 0]);
    assert_eq!(allocate_typed_tenths(3, omni), [1, 1, 1, 0]);
    assert_eq!(allocate_typed_tenths(5, omni), [2, 1, 1, 1]);
    // Unresolved ratios never invent a split.
    assert_eq!(
        allocate_typed_tenths(10, WeaponRatios::default()),
        [0, 0, 0, 0]
    );
}

#[test]
fn parses_canonical_markup_and_prose_lines() {
    let hit = parse_combat_body("420 from Artem S3 - Scourge Heavy Missile - Hits", None)
        .expect("canonical");
    assert_eq!(hit.direction, DamageDirection::Incoming);
    assert_eq!(hit.amount_tenths, hp_to_tenths(420));
    assert_eq!(hit.actor_name, "Artem S3");
    assert_eq!(hit.weapon_name, "Scourge Heavy Missile");

    let markup = parse_combat_body(
        "<color=0xffffffff><b>1,240</b> from <b>Kite Mondeo</b> - Scourge Light Missile - Wrecks",
        None,
    )
    .expect("markup");
    assert_eq!(markup.amount_tenths, hp_to_tenths(1240));
    assert_eq!(markup.actor_name, "Kite Mondeo");

    let prose =
        parse_combat_body("Your 200mm AutoCannon hits Target for 100", None).expect("prose");
    assert_eq!(prose.direction, DamageDirection::Outgoing);

    // Two-part NPC shape: `<amount> from <npc> - Hits`
    // carries no weapon field — the quality word is
    // never stored as a weapon name (#641 repair).
    let npc = parse_combat_body("500 from Guristas Destroyer - Hits", None).expect("npc two-part");
    assert_eq!(npc.actor_name, "Guristas Destroyer");
    assert_eq!(npc.weapon_name, "");
    assert_eq!(npc.hit_quality, "Hits");
    // Two-part with a real weapon and no quality keeps it.
    let bare = parse_combat_body("500 from Guristas Destroyer - Inferno Light Missile", None)
        .expect("weapon two-part");
    assert_eq!(bare.weapon_name, "Inferno Light Missile");
    assert_eq!(bare.hit_quality, "");

    // Misses and zero lines never enter accounting.
    assert!(parse_combat_body("Your weapon misses Target completely", None).is_none());
    assert!(parse_combat_body("0 from Artem S3 - Scourge - Glances", None).is_none());
    assert!(parse_combat_body("nonsense line", None).is_none());
}

#[test]
fn log_event_gate_accepts_only_combat_lines() {
    let combat = LogEvent {
        source: LogSource::GameLog,
        kind: LogEventKind::Combat,
        timestamp: Some("2026.11.28 10:01:00".to_string()),
        listener: Some("Jane Capsuleer".to_string()),
        channel: None,
        speaker: None,
        body: "100 from Artem S3 - Scourge Heavy Missile - Hits".to_string(),
    };
    assert!(parse_log_event(&combat).is_some());
    let mut mining = combat.clone();
    mining.kind = LogEventKind::Mining;
    assert!(parse_log_event(&mining).is_none());
}

#[test]
fn segmentation_splits_on_gap_and_preserves_totals() {
    let mk = |ts: &str, body: &str| parse_combat_body(body, Some(ts)).expect("parses");
    let events = vec![
        mk(
            "2026.11.28 10:00:00",
            "100 from Artem S3 - Scourge Heavy Missile - Hits",
        ),
        mk(
            "2026.11.28 10:00:30",
            "100 from Artem S3 - Scourge Heavy Missile - Hits",
        ),
        mk(
            "2026.11.28 10:05:00",
            "100 from Kite Mondeo - Nova Rocket - Hits",
        ),
    ];
    let encounters = segment_encounters(events);
    assert_eq!(encounters.len(), 2);
    assert_eq!(encounters[0].events.len(), 2);
    assert_eq!(encounters[0].events[1].second_offset, 30);
    let total: Tenths = encounters.iter().map(|e| e.total_incoming_tenths()).sum();
    assert_eq!(total, hp_to_tenths(300));
}

#[test]
fn typed_plus_untyped_equals_total_with_bundled_catalogue() {
    let types = FittingTypes::load_bundled().expect("bundled catalogue");
    let fight = encounter(vec![
        event(0, "310 from Kite Mondeo - Scourge Light Missile - Hits"),
        event(1, "310 from Kite Mondeo - Mjolnir Light Missile - Hits"),
        event(2, "110 from Sabre - Nova Rocket - Hits"),
        event(3, "300 from Artem S3 - 720mm Howitzer Artillery II - Hits"),
        event(4, "7 from Odd Pilot - Scourge Light Missile - Grazes"),
    ]);
    let (typed, untyped, unknown) = fight.incoming_typed_totals(&types);
    assert_eq!(
        typed.iter().sum::<Tenths>() + untyped,
        fight.total_incoming_tenths()
    );
    // Scourge=Kinetic, Mjolnir=EM, Nova=Explosive; howitzer untyped.
    assert_eq!(typed[2], hp_to_tenths(310 + 7));
    assert_eq!(typed[0], hp_to_tenths(310));
    assert_eq!(typed[3], hp_to_tenths(110));
    assert_eq!(untyped, hp_to_tenths(300));
    assert_eq!(unknown, vec!["720mm Howitzer Artillery II".to_string()]);
}

fn knowledge_with_npc() -> TypeKnowledge {
    static TYPES: std::sync::OnceLock<FittingTypes> = std::sync::OnceLock::new();
    let types = TYPES.get_or_init(|| FittingTypes::load_bundled().expect("bundled catalogue"));
    let mut knowledge = TypeKnowledge::from_fitting_types(types);
    knowledge
        .npc_names
        .insert(normalize_actor_name("Serpentis Watchman"));
    knowledge
}

#[test]
fn multi_attacker_pvp_plus_npc_conserves_exactly() {
    let fight = encounter(vec![
        event(0, "4200 from Artem S3 - 720mm Howitzer Artillery II - Hits"),
        event(1, "3100 from Kite Mondeo - Scourge Light Missile - Hits"),
        event(2, "1100 from Sabre - Nova Rocket - Hits"),
        event(
            3,
            "1400 from Serpentis Watchman - Inferno Light Missile - Hits",
        ),
        event(4, "200 from Third Party - Nova Rocket - Hits"),
        event(5, "310 from Kite Mondeo - Scourge Light Missile - Wrecks"),
    ]);
    let attackers = vec![
        KillmailAttackerInput {
            character_name: Some("Artem S3".to_string()),
            ship_name: Some("Hurricane".to_string()),
            weapon_name: Some("720mm Howitzer Artillery II".to_string()),
            damage_done_tenths: hp_to_tenths(4200),
            final_blow: false,
            is_player: true,
            sort_key: 1,
        },
        KillmailAttackerInput {
            character_name: Some("Kite Mondeo".to_string()),
            ship_name: Some("Jackdaw".to_string()),
            weapon_name: Some("Scourge Light Missile".to_string()),
            damage_done_tenths: hp_to_tenths(3410),
            final_blow: true,
            is_player: true,
            sort_key: 2,
        },
        KillmailAttackerInput {
            character_name: Some("Dax Rho".to_string()),
            ship_name: Some("Sabre".to_string()),
            weapon_name: Some("Nova Rocket".to_string()),
            damage_done_tenths: hp_to_tenths(1250),
            final_blow: false,
            is_player: true,
            sort_key: 3,
        },
    ];
    let outcome = correlate(&fight, &attackers, &knowledge_with_npc());
    assert!(outcome.conserves(), "{outcome:?}");
    assert_eq!(outcome.total_incoming_tenths, hp_to_tenths(10310));
    assert_eq!(outcome.npc_tenths, hp_to_tenths(1400));
    assert_eq!(outcome.unattributed_tenths, hp_to_tenths(200));
    assert_eq!(outcome.correlated_tenths, hp_to_tenths(8710));
    assert_eq!(outcome.correlated.len(), 3);
}

#[test]
fn conservation_holds_for_edge_shapes() {
    let knowledge = knowledge_with_npc();
    // No killmail: everything unattributed or NPC.
    let fight = encounter(vec![
        event(0, "500 from Lone Pilot - Nova Rocket - Hits"),
        event(
            1,
            "700 from Serpentis Watchman - Inferno Light Missile - Hits",
        ),
    ]);
    let outcome = correlate(&fight, &[], &knowledge);
    assert!(outcome.conserves());
    assert_eq!(outcome.unattributed_tenths, hp_to_tenths(500));
    assert_eq!(outcome.npc_tenths, hp_to_tenths(700));
    // No events at all.
    let empty = correlate(&encounter(vec![]), &[], &knowledge);
    assert!(empty.conserves());
    assert_eq!(empty.total_incoming_tenths, 0);
}
