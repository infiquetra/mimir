use mimir::{
    esi::models::{CharacterFitting, CharacterSkills, FittingItem, Skill},
    fitting::{
        parse_eft, shared_bundled_dogma,
        variants::{Metric, Roll, Variant},
        EftImportOutcome, ModuleState,
    },
    names::fitting_types::FittingTypes,
    storage::{db, repositories::variants},
};

fn example() -> CharacterFitting {
    CharacterFitting {
        fitting_id: 11,
        name: "Scout".into(),
        ship_type_id: 587,
        items: vec![
            FittingItem {
                flag: "MedSlot0".into(),
                type_id: 527,
                quantity: 1,
            },
            FittingItem {
                flag: "MedSlot1".into(),
                type_id: 527,
                quantity: 1,
            },
        ],
        ..Default::default()
    }
}

#[test]
fn local_fit_variants_restart_rename_pilot_switch_preserves_source_and_deletes_only_owned_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("variants.db");
    let db = db::open_db(&path).unwrap();
    db.execute_batch("INSERT INTO characters(character_id) VALUES(1),(2)")
        .unwrap();
    let original = example();
    let frozen = serde_json::to_string(&original).unwrap();
    let mut variant = Variant::new(&original, None, None, "embedded");
    variant.slots.get_mut("MedSlot0").unwrap().state = ModuleState::Offline;
    variant.slots.get_mut("MedSlot1").unwrap().roll = Some(
        Roll::parse(
            "CPU = 22.5\nRange=12400",
            527,
            &shared_bundled_dogma().unwrap(),
        )
        .unwrap(),
    );
    let id = variants::save(&db, 1, None, &variant).unwrap();
    variant.name = "Range test".into();
    variants::save(&db, 1, Some(id), &variant).unwrap();
    assert!(variants::list(&db, 2).unwrap().is_empty());
    assert!(variants::open(&db, 2, id).is_err());
    assert!(variants::save(&db, 2, Some(id), &variant).is_err());
    assert!(variants::delete(&db, 2, id).is_err());
    drop(db);
    let db = db::open_db(&path).unwrap();
    let reopened = variants::open(&db, 1, id).unwrap();
    assert_eq!(reopened.name, "Range test");
    assert_eq!(
        serde_json::to_value(&reopened).unwrap(),
        serde_json::to_value(&variant).unwrap()
    );
    assert_eq!(serde_json::to_string(reopened.source()).unwrap(), frozen);
    assert_eq!(serde_json::to_string(&original).unwrap(), frozen);
    let other = variants::save(&db, 1, None, &reopened).unwrap();
    variants::delete(&db, 1, id).unwrap();
    assert_eq!(
        variants::list(&db, 1).unwrap(),
        vec![(other, "Range test".into())]
    );
}

#[test]
fn local_fit_variants_same_type_distinct_slots_partial_skills_implant_and_heat() {
    let dogma = shared_bundled_dogma().unwrap();
    let types = FittingTypes::shared_bundled().unwrap();
    let mut v = Variant::new(&example(), None, None, "embedded");
    v.skills = Some(CharacterSkills {
        skills: vec![Skill {
            skill_id: 3449,
            active_skill_level: 3,
            ..Default::default()
        }],
        ..Default::default()
    });
    v.implant = Some(13237);
    v.slots.get_mut("MedSlot0").unwrap().state = ModuleState::Offline;
    v.slots.get_mut("MedSlot1").unwrap().roll=Some(Roll::parse("CPU=22.5\nPowergrid=0.9\nRange=12400\nActivation cost=5.1\nDuration=4900\nSpeed factor=-65",527,&dogma).unwrap());
    let diff = v.compare(&types, &dogma);
    assert_eq!(diff[Metric::CpuUsed].baseline, Some(60.0));
    assert_eq!(diff[Metric::CpuUsed].value, Some(22.5));
    assert_eq!(diff[Metric::PowerUsed].value, Some(0.9));
    assert!((diff[Metric::Velocity].value.unwrap() - 432.3425).abs() < 1e-6);
    assert_eq!(diff[Metric::Velocity].baseline, Some(365.0));
    assert_eq!(
        diff.rolls
            .iter()
            .find(|r| r.attribute == 54)
            .unwrap()
            .values
            .delta(),
        Some(2400.0)
    );
    v.slots.get_mut("MedSlot1").unwrap().state = ModuleState::Overheated;
    let heat = v.compare(&types, &dogma);
    assert!(heat.heat_unsupported);
    assert!(heat
        .rolls
        .iter()
        .find(|r| r.attribute == 54)
        .unwrap()
        .values
        .delta()
        .is_none());
    assert!(v.export_notice().contains("heat"));
    assert!(v.export_notice().contains("roll"));
}

#[test]
fn local_fit_variants_charge_and_manual_roll_validation() {
    let dogma = shared_bundled_dogma().unwrap();
    let types = FittingTypes::shared_bundled().unwrap();
    let EftImportOutcome::Imported(draft) = parse_eft(
        "[Rifter, Test]\n200mm AutoCannon II, Republic Fleet EMP S",
        &types,
    ) else {
        panic!()
    };
    let v = Variant::new(
        &draft.to_character_fitting(),
        Some(&draft),
        None,
        "embedded",
    );
    assert_eq!(v.slots["HiSlot0"].charge, Some(21898));
    assert!(v.export_notice().contains("charge"));
    for (id, text) in [
        (519, "Damage=1.12\nROF=0.89"),
        (1183, "Repair amount=98\nDuration=5300"),
        (3244, "Range=26000"),
        (2889, "Cycle time=3500"),
    ] {
        assert!(Roll::parse(text, id, &dogma).is_ok(), "{text}");
    }
    for text in [
        "CPU=NaN",
        "Powergrid=-1",
        "CPU=1\nCPU=2",
        "Damage=12",
        "Range=inf",
        "Duration=0",
        "password",
        "",
    ] {
        assert!(Roll::parse(text, 527, &dogma).is_err());
    }
}
