//! Temp-database schema checks and repository round-trips, ending with a
//! full demo seed read back through the same repositories the live ESI
//! refresh writes through. No network and no display are involved.

use mimir::demo::data::{load_demo_bundle, seed_into_db};
use mimir::storage::db;
use mimir::storage::repositories::*;

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.001
}

#[test]
fn schema_migrates_on_empty_db() {
    let conn = db::open_in_memory().expect("in-memory db opens");
    assert_eq!(
        db::schema_version(&conn).expect("version"),
        db::SCHEMA_VERSION
    );
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN \
             ('characters','skill_queue','character_skills','wallet_balances',\
              'wallet_journal','wallet_transactions','loyalty_points',\
              'universe_names','app_settings')",
            [],
            |row| row.get(0),
        )
        .expect("table count readable");
    assert_eq!(tables, 9);
}

#[test]
fn character_and_wallet_repositories_roundtrip() {
    let conn = db::open_in_memory().expect("in-memory db opens");
    let row = CharacterRow {
        character_id: 90000001,
        name: "Aria Voss".to_string(),
        corporation_id: 1000166,
        alliance_id: None,
        is_active: true,
    };
    upsert_character(&conn, &row).expect("upsert");
    let listed = list_characters(&conn).expect("list");
    assert_eq!(listed, vec![row.clone()]);
    assert_eq!(
        active_character(&conn)
            .expect("active")
            .map(|c| c.character_id),
        Some(90000001)
    );

    set_wallet_balance(
        &conn,
        &WalletBalanceRow {
            character_id: 90000001,
            balance: 1234.5,
        },
    )
    .expect("set balance");
    assert_eq!(
        wallet_balance(&conn, 90000001).expect("balance"),
        Some(1234.5)
    );
    assert!(approx(
        combined_wallet_balance(&conn).expect("combined"),
        1234.5
    ));

    let journal = vec![WalletJournalRow {
        id: 1,
        character_id: 90000001,
        amount: 100.0,
        balance: 1234.5,
        date: "2026-11-15T00:00:00Z".to_string(),
        description: "Fixture bounty".to_string(),
        ref_type: "bounty_prizes".to_string(),
        first_party_id: Some(1000125),
        second_party_id: Some(90000001),
    }];
    upsert_journal(&conn, &journal).expect("journal upsert");
    assert_eq!(
        list_journal(&conn, 90000001).expect("journal list"),
        journal
    );
    assert_eq!(
        max_journal_id(&conn, 90000001).expect("max journal id"),
        Some(1)
    );
}

#[test]
fn skill_and_name_repositories_roundtrip() {
    let conn = db::open_in_memory().expect("in-memory db opens");
    let queue = vec![SkillQueueRow {
        character_id: 90000001,
        queue_position: 0,
        skill_id: 3300,
        finished_level: 5,
        start_date: Some("2026-11-10T12:00:00Z".to_string()),
        finish_date: Some("2026-11-20T12:00:00Z".to_string()),
    }];
    replace_skill_queue(&conn, 90000001, &queue).expect("replace queue");
    assert_eq!(
        list_skill_queue(&conn, 90000001).expect("queue list"),
        queue
    );

    let skills = vec![CharacterSkillRow {
        character_id: 90000001,
        skill_id: 3300,
        active_skill_level: 4,
        trained_skill_level: 4,
        skillpoints_in_skill: 45255,
    }];
    replace_character_skills(&conn, 90000001, &skills).expect("replace skills");
    assert_eq!(
        list_character_skills(&conn, 90000001).expect("skills list"),
        skills
    );
    assert_eq!(total_skillpoints(&conn, 90000001).expect("sp"), 45255);

    let names = vec![UniverseNameRow {
        id: 34,
        name: "Tritanium".to_string(),
        category: "inventory_type".to_string(),
    }];
    upsert_universe_names(&conn, &names).expect("names upsert");
    assert_eq!(
        get_universe_name(&conn, 34)
            .expect("name get")
            .map(|n| n.name),
        Some("Tritanium".to_string())
    );
    assert_eq!(get_universe_name(&conn, 999).expect("missing name"), None);

    set_setting(&conn, "demo_test_key", "1").expect("set setting");
    assert_eq!(
        get_setting(&conn, "demo_test_key").expect("get setting"),
        Some("1".to_string())
    );
}

#[test]
fn temp_file_db_opens_and_migrates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mimir.db");
    let _conn = db::open_db(&path).expect("file db opens");
    assert!(path.exists());
}

#[test]
fn demo_seed_roundtrips_through_repositories() {
    let conn = db::open_in_memory().expect("in-memory db opens");
    seed_into_db(&conn).expect("demo seed");
    let bundle = load_demo_bundle().expect("bundle");

    let stored = list_characters(&conn).expect("characters");
    assert_eq!(stored.len(), 2);
    assert_eq!(stored.iter().filter(|c| c.is_active).count(), 1);

    for character in &bundle.characters {
        let per = bundle
            .character_data(character.character_id)
            .expect("per-character data");
        let queue = list_skill_queue(&conn, character.character_id).expect("queue");
        assert_eq!(queue.len(), per.queue.len());
        assert_eq!(queue[0].skill_id, per.queue[0].skill_id);
        assert_eq!(queue[0].finish_date, per.queue[0].finish_date);

        let balance = wallet_balance(&conn, character.character_id).expect("balance");
        assert_eq!(balance, Some(per.balance));

        let journal = list_journal(&conn, character.character_id).expect("journal");
        assert_eq!(journal.len(), per.journal.len());
        let net: f64 = journal.iter().map(|j| j.amount).sum();
        let expected: f64 = per.journal.iter().map(|j| j.amount).sum();
        assert!(approx(net, expected));

        let transactions = list_transactions(&conn, character.character_id).expect("transactions");
        assert_eq!(transactions.len(), per.transactions.len());

        let loyalty = list_loyalty(&conn, character.character_id).expect("loyalty");
        assert_eq!(loyalty.len(), per.loyalty.len());
    }

    // Demo universe names are persisted for the resolver's DB tier.
    assert_eq!(
        get_universe_name(&conn, 34).expect("name").map(|n| n.name),
        Some("Tritanium".to_string())
    );
    assert!(!list_universe_names(&conn).expect("names").is_empty());

    // Seeding twice converges (upserts/replaces, no duplicate rows).
    seed_into_db(&conn).expect("second seed");
    assert_eq!(list_characters(&conn).expect("characters").len(), 2);
    assert_eq!(
        list_journal(&conn, 90000001).expect("journal").len(),
        bundle.character_data(90000001).expect("data").journal.len()
    );
}

// ---------------------------------------------------------------------------
// Portable archive (#704). Every case moves an archive between two separate
// SQLite stores whose pilots have different character numbers.

mod portable {
    use mimir::app::session::{Basis, Checkpoint, Choice, Goal};
    use mimir::esi::models::{CharacterFitting, CharacterSkills, FittingItem, Skill};
    use mimir::fitting::variants::Variant;
    use mimir::skills::plans::SkillPlanEntry;
    use mimir::storage::portable_archive::{
        self as archive, Content, Destination, Fate, FileError, Preview, Refusal, Rejection,
        Selection, Target,
    };
    use mimir::storage::repositories::{self as repo, variants, CharacterRow, TokenMetaRow};
    use mimir::storage::{db, session};
    use rusqlite::{types::Value, Connection};
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, BTreeSet};

    const SCOPES: &str =
        "esi-skills.read_skills.v1 esi-skills.read_skillqueue.v1 esi-assets.read_assets.v1";
    const JITA: i64 = 60003760;
    const RIFTER: i64 = 587;
    const AUTOCANNON: i64 = 484;
    const WEB: i64 = 526;
    const AMMO: i64 = 178;
    const GUNNERY: i64 = 3300;
    const NAVIGATION: i64 = 3449;
    const MECHANICS: i64 = 3392;

    /// Source pilots and destination pilots share no number.
    const ARIA: i64 = 2_119_990_001;
    const BRANN: i64 = 2_119_990_002;
    const NEW_ARIA: i64 = 2_117_770_011;
    const NEW_BRANN: i64 = 2_117_770_012;

    fn when() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(1_797_250_000, 0).unwrap()
    }

    /// A destination whose game data knows everything except the listed
    /// numbers, and whose pilots' skill queues the game has not refused
    /// unless a test says so.
    #[derive(Default)]
    struct Known {
        missing: BTreeSet<i64>,
        missing_roll: Option<i64>,
        /// Pilots whose skill queue the game refused.
        refused: BTreeSet<i64>,
        /// Answer "refused" from this many questions on, for any pilot: a
        /// refusal that arrives while a restore is under way.
        refuse_after: Option<usize>,
        asked: Cell<usize>,
        /// Runs once, the first time game data is asked about. A restore
        /// asks only after the checks it makes before taking the write lock
        /// have passed, so this is something happening between those checks
        /// and the lock.
        between: RefCell<Option<Box<dyn FnOnce()>>>,
    }

    impl Known {
        fn fire(&self) {
            if let Some(event) = self.between.borrow_mut().take() {
                event();
            }
        }

        fn with_event(event: impl FnOnce() + 'static) -> Self {
            Self {
                between: RefCell::new(Some(Box::new(event))),
                ..Default::default()
            }
        }

        fn fired(&self) -> bool {
            self.between.borrow().is_none()
        }
    }

    impl Destination for Known {
        fn skill(&self, id: i64) -> bool {
            self.fire();
            !self.missing.contains(&id)
        }
        fn item(&self, id: i64) -> bool {
            self.fire();
            !self.missing.contains(&id)
        }
        fn roll_attribute(&self, _module: i64, attribute: i64) -> bool {
            self.missing_roll != Some(attribute)
        }
        fn queue_refused(&self, pilot: i64) -> bool {
            let asked = self.asked.get();
            self.asked.set(asked + 1);
            self.refused.contains(&pilot) || self.refuse_after.is_some_and(|from| asked >= from)
        }
    }

    fn pilot(conn: &Connection, id: i64, name: &str, scopes: &str) {
        repo::upsert_character(
            conn,
            &CharacterRow {
                character_id: id,
                name: name.into(),
                ..Default::default()
            },
        )
        .unwrap();
        repo::set_token_meta(
            conn,
            &TokenMetaRow {
                character_id: id,
                scopes: scopes.into(),
                ..Default::default()
            },
        )
        .unwrap();
    }

    /// Record what the game last said about one source of a pilot's data.
    fn coverage(conn: &Connection, pilot: i64, source: &str, status: &str) {
        conn.execute(
            "INSERT INTO decision_coverage
                 (character_id, source, region, type_id, status, requested_at, completed_at, pages)
             VALUES (?1, ?2, 0, 0, ?3, 1, 1, 0)",
            rusqlite::params![pilot, source, status],
        )
        .unwrap();
    }

    /// A destination in a file, so a second connection can reach it.
    fn destination_file(dir: &tempfile::TempDir) -> (Connection, std::path::PathBuf) {
        let path = dir.path().join("vardis.db");
        let conn = db::open_db(&path).unwrap();
        pilot(&conn, NEW_ARIA, "Aria on the laptop", SCOPES);
        pilot(&conn, NEW_BRANN, "Brann on the laptop", SCOPES);
        (conn, path)
    }

    fn store(pilots: [(i64, &str); 2]) -> Connection {
        let conn = db::open_in_memory().unwrap();
        for (id, name) in pilots {
            pilot(&conn, id, name, SCOPES);
        }
        conn
    }

    fn plan(conn: &Connection, owner: i64, name: &str, text: &str, entries: &[(i64, i32)]) -> i64 {
        let stamp = format!("2026-12-0{}T00:00:00+00:00", 1 + plans(conn, owner).len());
        let id = repo::create_skill_plan(conn, owner, name, text, &stamp).unwrap();
        let entries: Vec<_> = entries
            .iter()
            .map(|&(skill_id, target_level)| SkillPlanEntry {
                skill_id,
                target_level,
            })
            .collect();
        assert!(repo::replace_skill_plan_entries(conn, owner, id, &entries, &stamp).unwrap());
        id
    }

    /// A plan's name, description and ordered targets.
    type PlanText = (String, String, Vec<(i64, i32)>);
    /// A saved goal's pilots, payload and station claim.
    type GoalRow = (BTreeSet<i64>, Checkpoint, Option<(i64, i64)>);
    type Edit = Box<dyn Fn(&mut Content)>;

    /// The same plans as they arrive: a description never travels.
    fn undescribed(plans: Vec<PlanText>) -> Vec<PlanText> {
        plans
            .into_iter()
            .map(|(name, _, entries)| (name, String::new(), entries))
            .collect()
    }

    /// Name, description and ordered targets, in the order the list shows.
    fn plans(conn: &Connection, owner: i64) -> Vec<PlanText> {
        repo::list_skill_plans(conn, owner)
            .unwrap()
            .into_iter()
            .map(|plan| {
                let entries = plan
                    .entries
                    .iter()
                    .map(|entry| (entry.skill_id, entry.target_level))
                    .collect();
                (plan.name, plan.description, entries)
            })
            .collect()
    }

    /// A variant with a rolled module, a private fit description, the game's
    /// fitting number and a pilot skill snapshot.
    fn variant(name: &str, web_state: &str) -> Variant {
        let fit = CharacterFitting {
            fitting_id: 987_650_321,
            name: "Rifter fleet".into(),
            description: Some("canary-fit-note do not share".into()),
            ship_type_id: RIFTER,
            items: vec![
                FittingItem {
                    flag: "HiSlot0".into(),
                    quantity: 1,
                    type_id: AUTOCANNON,
                },
                FittingItem {
                    flag: "MedSlot0".into(),
                    quantity: 1,
                    type_id: WEB,
                },
                FittingItem {
                    flag: "Cargo".into(),
                    quantity: 400,
                    type_id: AMMO,
                },
            ],
        };
        let skills = CharacterSkills {
            skills: vec![Skill {
                skill_id: GUNNERY,
                active_skill_level: 4,
                trained_skill_level: 4,
                skillpoints_in_skill: 45_255_111,
            }],
            total_sp: 55_512_345,
            unallocated_sp: Some(77_001_234),
        };
        let mut json =
            serde_json::to_value(Variant::new(&fit, None, Some(&skills), "sde-test-1")).unwrap();
        json["name"] = name.into();
        json["slots"]["HiSlot0"]["charge"] = AMMO.into();
        json["baseline_charges"]["HiSlot0"] = AMMO.into();
        json["slots"]["MedSlot0"]["state"] = web_state.into();
        json["slots"]["MedSlot0"]["roll"] = serde_json::json!({ "attributes": { "20": -61.25, "54": 13500.0 }, "public_item": true });
        json["implant"] = 13237.into();
        serde_json::from_value(json).unwrap()
    }

    fn goal(owner: i64, other: i64, budget: u16) -> Goal {
        Goal {
            hull: RIFTER,
            parts: BTreeMap::from([(RIFTER, 1), (AUTOCANNON, 3), (AMMO, 2000)]),
            pilots: BTreeMap::from([
                (owner, Choice::default()),
                (
                    other,
                    Choice {
                        origin: Some(JITA),
                        deferred: true,
                    },
                ),
            ]),
            station: JITA,
            budget,
            preparation: 45,
            per_gate: 2,
            ceiling: Some(25_000_000),
            extractor: 30,
            fit_first: true,
        }
    }

    fn save_goal(conn: &Connection, owner: i64, goal: &Goal) -> i64 {
        // Private results the source worked out: training, shortages, cost.
        let basis = Basis {
            training: Some(86_400),
            training_at: Some(1_797_000_123),
            stock_at: Some(1_797_000_456),
            missing: Some(BTreeMap::from([(AMMO, 1500)])),
            cost: Some(918_273_645.5),
            price_at: Some(1_797_000_789),
            gates: Some(17),
        };
        let checkpoint = Checkpoint {
            goal: goal.clone(),
            at: 1_797_000_999,
            basis: goal.pilots.keys().map(|&id| (id, basis.clone())).collect(),
        };
        let members = goal.pilots.keys().copied().collect();
        let payload = serde_json::to_string(&checkpoint).unwrap();
        session::save(conn, owner, &members, &payload, None).unwrap()
    }

    fn goals(conn: &Connection, owner: i64) -> Vec<GoalRow> {
        session::list(conn, owner)
            .unwrap()
            .into_iter()
            .map(|saved| {
                let checkpoint = serde_json::from_str(&saved.payload).unwrap();
                (saved.pilots, checkpoint, saved.claim)
            })
            .collect()
    }

    /// Two plans and a variant for Aria, a plan for Brann, and a goal Aria
    /// owns that includes both pilots.
    fn source() -> Connection {
        let conn = store([(ARIA, "Aria Voss"), (BRANN, "Brann Kade")]);
        plan(
            &conn,
            ARIA,
            "Gunnery ladder",
            "canary-plan-note small guns first",
            &[(GUNNERY, 5), (MECHANICS, 3)],
        );
        plan(
            &conn,
            ARIA,
            "Tackle",
            "",
            &[(NAVIGATION, 4), (GUNNERY, 2), (MECHANICS, 1)],
        );
        plan(&conn, BRANN, "Hauler basics", "", &[(MECHANICS, 4)]);
        variants::save(&conn, ARIA, None, &variant("Kiting webs", "Overheated")).unwrap();
        save_goal(&conn, ARIA, &goal(ARIA, BRANN, 120));
        conn
    }

    fn destination() -> Connection {
        store([
            (NEW_ARIA, "Aria on the laptop"),
            (NEW_BRANN, "Brann on the laptop"),
        ])
    }

    fn export(conn: &Connection, pilots: &[i64]) -> (Vec<u8>, Content) {
        let found = archive::inventory(conn, pilots).unwrap();
        assert_eq!(found.left_out, 0);
        let all = Selection {
            plans: (0..found.plans.len()).collect(),
            variants: (0..found.variants.len()).collect(),
            goals: (0..found.goals.len()).collect(),
        };
        let (content, locals) = archive::compose(&found, &all);
        assert_eq!(locals, pilots);
        let bytes = archive::encode(&content).unwrap();
        assert_eq!(archive::decode(&bytes).unwrap(), content);
        (bytes, content)
    }

    const BOTH: [Target; 2] = [Target::Pilot(NEW_ARIA), Target::Pilot(NEW_BRANN)];

    fn restore(conn: &Connection, content: &Content, mapping: &[Target]) -> (Preview, usize) {
        let known = Known::default();
        let preview = archive::preview(conn, content, mapping, &known).unwrap();
        let receipt = archive::restore(conn, content, mapping, &known, &preview, when()).unwrap();
        assert_eq!(receipt.total(), preview.adding());
        (preview, receipt.total())
    }

    /// Every row of every table, including the row counters SQLite keeps for
    /// `AUTOINCREMENT`. Two equal dumps mean no stored byte differs.
    fn dump(conn: &Connection) -> BTreeMap<String, Vec<Vec<Value>>> {
        let mut tables = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        let names: Vec<String> = tables
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(names.iter().any(|name| name == "sqlite_sequence"));
        let mut all = BTreeMap::new();
        for name in names {
            let mut query = conn.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
            let width = query.column_count();
            let mut rows: Vec<Vec<Value>> = query
                .query_map([], |row| (0..width).map(|i| row.get(i)).collect())
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.sort_by_key(|row| format!("{row:?}"));
            all.insert(name, rows);
        }
        all
    }

    #[test]
    fn portable_plan_restore_round_trips_across_two_stores_with_an_explicit_owner_mapping() {
        let from = source();
        let (bytes, _) = export(&from, &[ARIA, BRANN]);
        let content = archive::decode(&bytes).unwrap();
        assert_eq!(content.pilots, ["Pilot 1", "Pilot 2"]);

        let to = destination();
        let untouched = dump(&to);
        let known = Known::default();

        // No position is ever mapped for the pilot, not even with one obvious
        // candidate per position.
        for mapping in [
            vec![],
            vec![Target::Unset, Target::Unset],
            vec![Target::Pilot(NEW_ARIA), Target::Unset],
            vec![Target::Pilot(NEW_ARIA)],
        ] {
            assert!(matches!(
                archive::preview(&to, &content, &mapping, &known),
                Err(Refusal::Unmapped)
            ));
            assert!(matches!(
                archive::restore(&to, &content, &mapping, &known, &Preview::default(), when()),
                Err(Refusal::Unmapped)
            ));
        }
        assert_eq!(dump(&to), untouched);

        let (preview, added) = restore(&to, &content, &BOTH);
        assert!(preview.all().all(|fate| *fate == Fate::Add));
        assert_eq!(added, 5);

        // Plan order, entry order and levels are the source's. The source's
        // description of a plan is not: it stays where it was written.
        assert_eq!(plans(&from, ARIA)[1].1, "canary-plan-note small guns first");
        assert_eq!(plans(&to, NEW_ARIA), undescribed(plans(&from, ARIA)));
        assert_eq!(plans(&to, NEW_BRANN), undescribed(plans(&from, BRANN)));
        assert_eq!(plans(&to, NEW_ARIA)[0].0, "Tackle");
        assert_eq!(
            plans(&to, NEW_ARIA)[0].2,
            [(NAVIGATION, 4), (GUNNERY, 2), (MECHANICS, 1)]
        );

        // Slots, states, charges and rolls arrive by slot. The pilot snapshot
        // and the game's fitting number do not arrive at all.
        let (id, name) = variants::list(&to, NEW_ARIA).unwrap().remove(0);
        assert_eq!(name, "Kiting webs");
        let restored = variants::open(&to, NEW_ARIA, id).unwrap();
        let original = variant("Kiting webs", "Overheated");
        assert_eq!(restored.portable(), original.portable());
        let web = &restored.slots["MedSlot0"];
        assert_eq!(web.roll.as_ref().unwrap().value(20), Some(-61.25));
        assert_eq!(web.roll.as_ref().unwrap().value(54), Some(13500.0));
        assert_eq!(restored.slots["HiSlot0"].charge, Some(AMMO));
        assert_eq!(restored.baseline_charge("HiSlot0"), Some(AMMO));
        assert_eq!(restored.implant, Some(13237));
        assert_eq!(restored.revision, "sde-test-1");
        assert!(original.baseline_skills().is_some() && original.skills.is_some());
        assert!(restored.baseline_skills().is_none() && restored.skills.is_none());
        assert_eq!(restored.source().fitting_id, 0);
        assert_eq!(restored.source().description, None);
        assert!(variants::list(&to, NEW_BRANN).unwrap().is_empty());

        // Goal quantities arrive under the mapped pilots. The source's
        // training, stock and price results stay behind.
        let (members, checkpoint, claim) = goals(&to, NEW_ARIA).remove(0);
        assert_eq!(members, BTreeSet::from([NEW_ARIA, NEW_BRANN]));
        assert_eq!(checkpoint.goal, goal(NEW_ARIA, NEW_BRANN, 120));
        assert!(checkpoint.goal.valid());
        assert_eq!(checkpoint.at, when().timestamp());
        assert_eq!(
            checkpoint.basis,
            BTreeMap::from([(NEW_ARIA, Basis::default()), (NEW_BRANN, Basis::default())])
        );
        assert_eq!(claim, None);
        assert!(goals(&to, NEW_BRANN).is_empty());

        // Swapping the mapping swaps the owners. Nothing binds by position
        // or by the active pilot.
        let swapped = destination();
        restore(
            &swapped,
            &content,
            &[Target::Pilot(NEW_BRANN), Target::Pilot(NEW_ARIA)],
        );
        assert_eq!(plans(&swapped, NEW_BRANN), undescribed(plans(&from, ARIA)));
        assert_eq!(plans(&swapped, NEW_ARIA), undescribed(plans(&from, BRANN)));
        assert_eq!(goals(&swapped, NEW_BRANN).len(), 1);
    }

    #[test]
    fn portable_plan_restore_twice_adds_zero_duplicate_rows() {
        let (_, content) = export(&source(), &[ARIA, BRANN]);
        let to = destination();
        restore(&to, &content, &BOTH);
        let once = dump(&to);

        let (again, added) = restore(&to, &content, &BOTH);
        assert!(again.all().all(|fate| *fate == Fate::Duplicate));
        assert_eq!(added, 0);
        assert_eq!(dump(&to), once);
        assert_eq!(plans(&to, NEW_ARIA).len(), 2);
        assert_eq!(variants::list(&to, NEW_ARIA).unwrap().len(), 1);
        assert_eq!(goals(&to, NEW_ARIA).len(), 1);

        // Two identical items in one archive also land once.
        let mut doubled = content.clone();
        doubled.skill_plans.push(doubled.skill_plans[0].clone());
        doubled.fit_variants.push(doubled.fit_variants[0].clone());
        doubled.session_goals.push(doubled.session_goals[0].clone());
        let fresh = destination();
        let (preview, added) = restore(&fresh, &doubled, &BOTH);
        assert_eq!(added, 5);
        assert_eq!(preview.all().filter(|f| **f == Fate::Duplicate).count(), 3);

        // A plan with the same name and targets is the same plan, whatever
        // the pilot wrote about it here. Their notes are left as they are.
        let noted = destination();
        plan(
            &noted,
            NEW_BRANN,
            "Hauler basics",
            "my own notes",
            &[(MECHANICS, 4)],
        );
        let (preview, added) = restore(&noted, &content, &BOTH);
        assert_eq!((added, &preview.plans[2]), (4, &Fate::Duplicate));
        assert_eq!(
            plans(&noted, NEW_BRANN),
            [(
                "Hauler basics".to_string(),
                "my own notes".to_string(),
                vec![(MECHANICS, 4)]
            )]
        );
    }

    #[test]
    fn portable_plan_restore_keeps_both_items_when_a_name_is_taken() {
        let (_, content) = export(&source(), &[ARIA, BRANN]);
        let to = destination();
        // Same names, different contents.
        let kept = plan(&to, NEW_ARIA, "Tackle", "Mine", &[(GUNNERY, 1)]);
        variants::save(&to, NEW_ARIA, None, &variant("Kiting webs", "Offline")).unwrap();
        let before_plans = plans(&to, NEW_ARIA);
        let before_variant = variants::list(&to, NEW_ARIA).unwrap();

        let (preview, added) = restore(&to, &content, &BOTH);
        assert_eq!(added, 5);
        // The archive lists Aria's plans newest first: Tackle, then the ladder.
        assert_eq!(preview.plans[0], Fate::Rename("Tackle (imported)".into()));
        assert_eq!(preview.plans[1], Fate::Add);
        assert_eq!(
            preview.variants,
            [Fate::Rename("Kiting webs (imported)".into())]
        );

        // The pilot's own rows are exactly as they were.
        let now = plans(&to, NEW_ARIA);
        assert!(now.contains(&before_plans[0]));
        assert!(now
            .iter()
            .any(|(name, _, entries)| name == "Tackle (imported)" && entries.len() == 3));
        assert!(repo::list_skill_plans(&to, NEW_ARIA)
            .unwrap()
            .iter()
            .any(|plan| plan.plan_id == kept && plan.description == "Mine"));
        let (old_id, _) = before_variant[0];
        let old = variants::open(&to, NEW_ARIA, old_id).unwrap();
        assert_eq!(old.portable(), variant("Kiting webs", "Offline").portable());
        let listed = variants::list(&to, NEW_ARIA).unwrap();
        assert_eq!(listed.len(), 2);
        let (new_id, new_name) = &listed[0];
        assert_eq!(new_name, "Kiting webs (imported)");
        // The name inside the stored variant matches the name in the list.
        assert_eq!(
            variants::open(&to, NEW_ARIA, *new_id).unwrap().name,
            *new_name
        );

        // A second restore recognises the renamed copies.
        let (again, added) = restore(&to, &content, &BOTH);
        assert_eq!(added, 0);
        assert!(again.all().all(|fate| *fate == Fate::Duplicate));

        // A name at the length limit is shortened to make room for the suffix.
        let long = "N".repeat(100);
        let from = store([(ARIA, "Aria Voss"), (BRANN, "Brann Kade")]);
        plan(&from, ARIA, &long, "", &[(GUNNERY, 5)]);
        let (_, content) = export(&from, &[ARIA]);
        let to = destination();
        plan(&to, NEW_ARIA, &long, "", &[(GUNNERY, 4)]);
        let (preview, _) = restore(&to, &content, &[Target::Pilot(NEW_ARIA)]);
        let Fate::Rename(renamed) = &preview.plans[0] else {
            panic!("expected a rename, got {:?}", preview.plans[0]);
        };
        assert_eq!(renamed.chars().count(), 100);
        assert!(renamed.ends_with("N (imported)"));
    }

    #[test]
    fn portable_plan_restore_holds_back_items_naming_game_types_this_install_does_not_know() {
        let (_, content) = export(&source(), &[ARIA, BRANN]);
        for (missing, missing_roll, held) in [
            // A skill only the ladder and Tackle use... and Brann's plan uses Mechanics too.
            (
                vec![NAVIGATION],
                None,
                (vec![true, false, false], false, false),
            ),
            // A module the variant and the goal both name.
            (
                vec![AUTOCANNON],
                None,
                (vec![false, false, false], true, true),
            ),
            // The implant only the variant names.
            (vec![13237], None, (vec![false, false, false], true, false)),
            // A rolled attribute this game data does not have on the module.
            (vec![], Some(54), (vec![false, false, false], true, false)),
        ] {
            let known = Known {
                missing: missing.into_iter().collect(),
                missing_roll,
                ..Default::default()
            };
            let to = destination();
            let preview = archive::preview(&to, &content, &BOTH, &known).unwrap();
            let is_held = |fate: &Fate| *fate == Fate::HeldBack;
            assert_eq!(
                preview.plans.iter().map(is_held).collect::<Vec<_>>(),
                held.0
            );
            assert_eq!(is_held(&preview.variants[0]), held.1);
            assert_eq!(is_held(&preview.goals[0]), held.2);

            let before = dump(&to);
            let receipt = archive::restore(&to, &content, &BOTH, &known, &preview, when()).unwrap();
            let kept_back = preview.all().filter(|fate| is_held(fate)).count();
            assert_eq!(receipt.total(), 5 - kept_back);
            assert_ne!(dump(&to), before);
            assert_eq!(
                variants::list(&to, NEW_ARIA).unwrap().is_empty(),
                held.1,
                "a held-back variant is not stored in part"
            );
            assert_eq!(goals(&to, NEW_ARIA).is_empty(), held.2);

            // With complete game data the held-back items arrive, and only they.
            let (later, added) = restore(&to, &content, &BOTH);
            assert_eq!(added, kept_back);
            assert_eq!(
                later.all().filter(|f| **f == Fate::Duplicate).count(),
                5 - kept_back
            );
        }
    }

    #[test]
    fn portable_plan_restore_rejects_newer_damaged_and_altered_archives() {
        let (bytes, _) = export(&source(), &[ARIA, BRANN]);
        let text = String::from_utf8(bytes.clone()).unwrap();
        let rebuilt = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
            edit(&mut value);
            serde_json::to_vec(&value).unwrap()
        };
        // Re-serialising changes nothing that matters.
        assert!(archive::decode(&rebuilt(&|_| {})).is_ok());

        // A newer layout is refused as newer, whatever else it contains.
        let newer = rebuilt(&|v| {
            v["version"] = 2.into();
            v["content"] = serde_json::json!({ "anything": true });
        });
        assert_eq!(archive::decode(&newer), Err(Rejection::Newer));
        assert_eq!(
            archive::decode(&rebuilt(&|v| v["version"] = 0.into())),
            Err(Rejection::Contents)
        );

        // Truncation anywhere, and bytes that are not JSON.
        for cut in [0, 1, text.len() / 3, text.len() / 2, text.len() - 3] {
            assert_eq!(
                archive::decode(&bytes[..cut]),
                Err(Rejection::Damaged),
                "cut at {cut}"
            );
        }
        assert_eq!(
            archive::decode(b"\xff\xfe not json"),
            Err(Rejection::Damaged)
        );

        // Valid JSON that is not an archive.
        for other in ["[]", "{}", r#"{"format":"something-else","version":1}"#] {
            assert_eq!(
                archive::decode(other.as_bytes()),
                Err(Rejection::NotArchive)
            );
        }

        // One changed value, with the stored checksum left as it was.
        let level =
            rebuilt(&|v| v["content"]["skill_plans"][0]["item"]["entries"][0]["level"] = 5.into());
        assert_eq!(archive::decode(&level), Err(Rejection::Checksum));
        let name = text.replace("Gunnery ladder", "Gunnery laddeR");
        assert_eq!(archive::decode(name.as_bytes()), Err(Rejection::Checksum));
        let sum = rebuilt(&|v| v["sha256"] = "0".repeat(64).into());
        assert_eq!(archive::decode(&sum), Err(Rejection::Checksum));

        // Fields the format does not define, at any depth.
        for edit in [
            (&|v: &mut serde_json::Value| v["token"] = "x".into())
                as &dyn Fn(&mut serde_json::Value),
            &|v| v["content"]["character_id"] = 1.into(),
            &|v| v["content"]["skill_plans"][0]["item"]["created_at"] = "x".into(),
            &|v| v["content"]["fit_variants"][0]["item"]["skills"] = serde_json::json!({}),
            &|v| v["content"]["session_goals"][0]["basis"] = serde_json::json!({}),
        ] {
            assert_eq!(archive::decode(&rebuilt(edit)), Err(Rejection::Contents));
        }

        // A field named twice is refused wherever it is. A reader that keeps
        // the last of the two would otherwise pass each of these: the last
        // value is the true one, so the version and the checksum both hold.
        for (once, twice) in [
            ("\"version\": 1", "\"version\": 1,\n  \"version\": 1"),
            ("\"version\": 1", "\"version\": 2,\n  \"version\": 1"),
            (
                "\"format\": \"vardis-portable-archive\"",
                "\"format\": \"other\", \"format\": \"vardis-portable-archive\"",
            ),
            (
                "\"name\": \"Tackle\"",
                "\"name\": \"Something else\", \"name\": \"Tackle\"",
            ),
            ("\"HiSlot0\": {", "\"HiSlot0\": {}, \"HiSlot0\": {"),
            ("\"pilots\": [", "\"pilots\": [], \"pilots\": ["),
        ] {
            assert!(text.contains(once), "{once}");
            let doubled = text.replacen(once, twice, 1);
            assert_eq!(
                archive::decode(doubled.as_bytes()),
                Err(Rejection::Repeated),
                "{twice}"
            );
        }
        assert_eq!(
            archive::decode(br#"{"a": 1, "b": {"c": 1, "c": 1}}"#),
            Err(Rejection::Repeated)
        );
        // Equal names in different objects are not a repeat.
        assert!(archive::decode(text.as_bytes()).is_ok());

        // Too large is refused before parsing.
        let huge = vec![b' '; archive::MAX_BYTES + 1];
        assert_eq!(archive::decode(&huge), Err(Rejection::TooLarge));
    }

    /// Move a fitted row and its slot to another slot name, in both lists, so
    /// the two still agree with each other.
    fn reslot(content: &mut Content, from: &str, to: &str) {
        let variant = &mut content.fit_variants[0].item;
        for item in variant.items.iter_mut().filter(|item| item.flag == from) {
            item.flag = to.into();
        }
        let slot = variant.slots.remove(from).unwrap();
        variant.slots.insert(to.into(), slot);
        if let Some(charge) = variant.baseline_charges.remove(from) {
            variant.baseline_charges.insert(to.into(), charge);
        }
    }

    /// Contents with a correct checksum that still break a bound. Each is
    /// refused by both the writer and the reader.
    #[test]
    fn portable_plan_restore_rejects_out_of_bounds_contents_with_a_valid_checksum() {
        let (_, content) = export(&source(), &[ARIA, BRANN]);
        let sealed = |content: &Content| {
            // Seal by hand, as an altered writer would.
            use sha2::{Digest, Sha256};
            let compact = serde_json::to_vec(content).unwrap();
            let sum: String = Sha256::digest(&compact)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            serde_json::to_vec(&serde_json::json!({
                "format": archive::FORMAT,
                "version": archive::VERSION,
                "sha256": sum,
                "content": content,
            }))
            .unwrap()
        };
        assert_eq!(archive::decode(&sealed(&content)).as_ref(), Ok(&content));
        // The slot rules are not stricter than the game: every real slot
        // name is accepted, so the refusals below are about the bad value.
        for (from, to) in [
            ("HiSlot0", "HiSlot7"),
            ("MedSlot0", "LoSlot7"),
            ("HiSlot0", "RigSlot2"),
            ("MedSlot0", "SubSystemSlot3"),
        ] {
            let mut moved = content.clone();
            reslot(&mut moved, from, to);
            assert_eq!(
                archive::decode(&sealed(&moved)).as_ref(),
                Ok(&moved),
                "{to}"
            );
        }

        let edits: Vec<(&str, Edit)> = vec![
            (
                "a pilot name in place of a position",
                Box::new(|c| c.pilots[0] = "Aria Voss".into()),
            ),
            (
                "an item pointing past the pilot list",
                Box::new(|c| c.skill_plans[0].pilot = 9),
            ),
            (
                "a pilot no item uses",
                Box::new(|c| c.pilots.push("Pilot 3".into())),
            ),
            (
                "a level above five",
                Box::new(|c| c.skill_plans[0].item.entries[0].level = 6),
            ),
            (
                "a repeated skill",
                Box::new(|c| {
                    let first = c.skill_plans[0].item.entries[0].clone();
                    c.skill_plans[0].item.entries.push(first);
                }),
            ),
            (
                "an empty plan name",
                Box::new(|c| c.skill_plans[0].item.name = "  ".into()),
            ),
            (
                "a variant slot the fit does not have",
                Box::new(|c| {
                    let slot = c.fit_variants[0].item.slots["HiSlot0"].clone();
                    c.fit_variants[0].item.slots.insert("HiSlot7".into(), slot);
                }),
            ),
            (
                "a fitted slot holding no module",
                Box::new(|c| c.fit_variants[0].item.items[0].quantity = 0),
            ),
            (
                "a fitted slot holding two modules",
                Box::new(|c| c.fit_variants[0].item.items[0].quantity = 2),
            ),
            (
                "a cargo row of nothing",
                Box::new(|c| c.fit_variants[0].item.items[2].quantity = 0),
            ),
            (
                "a cargo row larger than any stack",
                Box::new(|c| c.fit_variants[0].item.items[2].quantity = 2_147_483_648),
            ),
            (
                "one slot fitted twice",
                Box::new(|c| {
                    let again = c.fit_variants[0].item.items[0].clone();
                    c.fit_variants[0].item.items.push(again);
                }),
            ),
            (
                "a ninth high slot, named in both lists",
                Box::new(|c| reslot(c, "HiSlot0", "HiSlot8")),
            ),
            (
                "a fourth rig slot, named in both lists",
                Box::new(|c| reslot(c, "MedSlot0", "RigSlot3")),
            ),
            (
                "a slot number written with a leading zero",
                Box::new(|c| reslot(c, "MedSlot0", "MedSlot00")),
            ),
            (
                "a slot name with no number",
                Box::new(|c| reslot(c, "MedSlot0", "MedSlot")),
            ),
            (
                "a row in a place the game does not define",
                Box::new(|c| c.fit_variants[0].item.items[2].flag = "Hangar".into()),
            ),
            (
                "a roll value outside its range",
                Box::new(|c| {
                    let web = c.fit_variants[0].item.slots.get_mut("MedSlot0").unwrap();
                    web.roll.as_mut().unwrap().attributes.insert(20, 500.0);
                }),
            ),
            (
                "a roll attribute Vardis does not model",
                Box::new(|c| {
                    let web = c.fit_variants[0].item.slots.get_mut("MedSlot0").unwrap();
                    web.roll.as_mut().unwrap().attributes.insert(9999, 1.0);
                }),
            ),
            (
                "a control character in a variant name",
                Box::new(|c| {
                    c.fit_variants[0].item.name = "Kiting\u{7}webs".into();
                }),
            ),
            (
                "a destination that is not a trade hub",
                Box::new(|c| c.session_goals[0].station = 60000004),
            ),
            (
                "a goal without its hull",
                Box::new(|c| {
                    c.session_goals[0].parts.remove(&RIFTER);
                }),
            ),
            (
                "a goal with no pilots",
                Box::new(|c| c.session_goals[0].pilots.clear()),
            ),
            ("nothing at all", Box::new(|c| *c = Content::default())),
        ];
        for (what, edit) in edits {
            let mut bad = content.clone();
            edit(&mut bad);
            assert_eq!(archive::encode(&bad), Err(Rejection::Contents), "{what}");
            assert_eq!(
                archive::decode(&sealed(&bad)),
                Err(Rejection::Contents),
                "{what}"
            );
            // Contents handed straight to a restore are checked there too.
            let to = destination();
            let known = Known::default();
            let mapping = vec![Target::Skip; bad.pilots.len()];
            assert!(
                matches!(
                    archive::preview(&to, &bad, &mapping, &known),
                    Err(Refusal::Invalid)
                ),
                "{what}"
            );
            assert!(
                matches!(
                    archive::restore(&to, &bad, &mapping, &known, &Preview::default(), when()),
                    Err(Refusal::Invalid)
                ),
                "{what}"
            );
        }

        // A count past its bound is named, so the pilot is told the reason.
        assert_eq!(archive::limit_reason(&content), None);
        let mut many = content.clone();
        let one = many.skill_plans[0].clone();
        many.skill_plans = (0..501)
            .map(|n| {
                let mut plan = one.clone();
                plan.item.name = format!("Plan {n}");
                plan
            })
            .collect();
        assert_eq!(
            archive::limit_reason(&many).as_deref(),
            Some("One archive holds at most 500 skill plans.")
        );
        assert_eq!(archive::encode(&many), Err(Rejection::Contents));
        let mut crowded = content.clone();
        crowded.pilots = (0..65).map(archive::alias).collect();
        assert_eq!(
            archive::limit_reason(&crowded).as_deref(),
            Some("One archive holds at most 64 pilots.")
        );
    }

    #[test]
    fn portable_plan_restore_refuses_bad_pilot_mappings_before_taking_the_write_lock() {
        let (_, content) = export(&source(), &[ARIA, BRANN]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vardis.db");
        let to = db::open_db(&path).unwrap();
        pilot(&to, NEW_ARIA, "Aria on the laptop", SCOPES);
        pilot(&to, NEW_BRANN, "Brann on the laptop", SCOPES);
        // Signed in, but without the permissions a session goal needs.
        pilot(&to, 2_117_770_013, "Scout alt", "publicData");
        // A pilot row with no sign-in behind it.
        repo::upsert_character(
            &to,
            &CharacterRow {
                character_id: 2_117_770_014,
                name: "Signed out".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let known = Known::default();
        let good = archive::preview(&to, &content, &BOTH, &known).unwrap();
        let before = dump(&to);

        // Another connection holds the write lock. Anything that asks for it
        // fails at once.
        let holder = db::open_db(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        to.busy_timeout(std::time::Duration::ZERO).unwrap();

        let attempt = |mapping: &[Target]| {
            archive::restore(&to, &content, mapping, &known, &good, when()).unwrap_err()
        };
        let aria = Target::Pilot(NEW_ARIA);
        assert!(matches!(attempt(&[aria, Target::Unset]), Refusal::Unmapped));
        assert!(matches!(attempt(&[aria, aria]), Refusal::Shared));
        assert!(matches!(
            attempt(&[aria, Target::Pilot(2_117_770_014)]),
            Refusal::Unlinked(1)
        ));
        assert!(matches!(
            attempt(&[aria, Target::Pilot(999)]),
            Refusal::Unlinked(1)
        ));
        assert!(matches!(
            attempt(&[aria, Target::Pilot(2_117_770_013)]),
            Refusal::Unauthorized(1)
        ));
        // A permitted mapping gets as far as the lock, which proves the
        // refusals above never asked for it.
        assert!(matches!(attempt(&BOTH), Refusal::Storage(_)));
        holder.execute_batch("ROLLBACK").unwrap();
        assert_eq!(dump(&to), before);

        // A pilot whose scopes are still listed but whose asset access was
        // recorded as missing (#681) cannot take part in a session goal.
        coverage(&to, NEW_BRANN, "assets", "missing_scope");
        let denied = dump(&to);
        assert!(matches!(attempt(&BOTH), Refusal::Unauthorized(1)));
        assert!(matches!(
            archive::preview(&to, &content, &BOTH, &known),
            Err(Refusal::Unauthorized(1))
        ));
        assert_eq!(dump(&to), denied);

        // Skipping the pilot who lacks permission is an explicit way through:
        // their plan and the goal they take part in stay out.
        let skip = [aria, Target::Skip];
        let (preview, added) = restore(&to, &content, &skip);
        assert_eq!(added, 3);
        assert_eq!(preview.plans, [Fate::Add, Fate::Add, Fate::Skipped]);
        assert_eq!(preview.goals, [Fate::Skipped]);
        assert!(plans(&to, NEW_BRANN).is_empty());
        assert!(goals(&to, NEW_ARIA).is_empty());

        // The transaction is immediate: even a restore that would add
        // nothing waits for the write lock before it rechecks anything, so
        // no other writer can slip in between the recheck and the inserts.
        let nothing_new = archive::preview(&to, &content, &skip, &known).unwrap();
        assert_eq!(nothing_new.adding(), 0);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(matches!(
            archive::restore(&to, &content, &skip, &known, &nothing_new, when()),
            Err(Refusal::Storage(_))
        ));
        holder.execute_batch("ROLLBACK").unwrap();
        let receipt = archive::restore(&to, &content, &skip, &known, &nothing_new, when());
        assert_eq!(receipt.unwrap().total(), 0);
    }

    #[test]
    fn portable_plan_restore_leaves_every_row_unchanged_on_cancel_failure_and_stale_preview() {
        let (_, content) = export(&source(), &[ARIA, BRANN]);
        let to = destination();
        // Rows of every kind the restore inserts into, plus private ones.
        plan(&to, NEW_ARIA, "Tackle", "Mine", &[(GUNNERY, 1)]);
        variants::save(&to, NEW_BRANN, None, &variant("Brawler", "Online")).unwrap();
        save_goal(&to, NEW_BRANN, &goal(NEW_BRANN, NEW_ARIA, 60));
        repo::set_setting(&to, "ai_provider", "local").unwrap();
        let known = Known::default();
        let before = dump(&to);

        // Cancel: the pilot looks at the preview and walks away.
        let preview = archive::preview(&to, &content, &BOTH, &known).unwrap();
        assert_eq!(preview.adding(), 5);
        assert_eq!(dump(&to), before);

        // Failure after earlier inserts succeeded: the goal's pilot rows are
        // the last thing written, and the second of them fails.
        to.execute_batch(
            "CREATE TEMP TABLE fuse(left INTEGER);
             INSERT INTO fuse VALUES (1);
             CREATE TEMP TRIGGER blow BEFORE INSERT ON main.session_pilots
             BEGIN
                 SELECT RAISE(ABORT, 'disk full') WHERE (SELECT left FROM fuse) = 0;
                 UPDATE fuse SET left = left - 1;
             END;",
        )
        .unwrap();
        let failed = archive::restore(&to, &content, &BOTH, &known, &preview, when());
        assert!(matches!(failed, Err(Refusal::Storage(_))), "{failed:?}");
        assert!(to.is_autocommit(), "the transaction was closed");
        // The trigger really fired on the second pilot row, after the plans,
        // the variant, the goal and its first pilot row had gone in.
        let left: i64 = to
            .query_row("SELECT left FROM fuse", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            left, 1,
            "the fuse update was rolled back with everything else"
        );
        to.execute_batch("DROP TRIGGER blow; DROP TABLE fuse")
            .unwrap();
        assert_eq!(dump(&to), before);

        // Stale preview: storage changed after the pilot confirmed.
        plan(
            &to,
            NEW_ARIA,
            "Gunnery ladder",
            "Small guns first",
            &[(GUNNERY, 5), (MECHANICS, 3)],
        );
        let changed = dump(&to);
        assert!(matches!(
            archive::restore(&to, &content, &BOTH, &known, &preview, when()),
            Err(Refusal::Changed)
        ));
        assert_eq!(dump(&to), changed);

        // The same archive still restores once the preview is current.
        let (current, added) = restore(&to, &content, &BOTH);
        assert_eq!(added, 4);
        assert_eq!(current.plans[1], Fate::Duplicate);
    }

    #[test]
    fn portable_plan_restore_export_holds_no_planted_secret_or_private_value() {
        let from = source();
        // Values that must never leave, planted next to what does.
        const SECRETS: [&str; 6] = [
            "canary-refresh-token-9f3a",
            "sk-canary-byok-key-51c2",
            "canary-csrf-state-77aa",
            "canary-wallet-note",
            "canary-map-key",
            "canary-esi-cache",
        ];
        from.execute_batch(
            "INSERT INTO app_settings VALUES ('ai_api_key', 'sk-canary-byok-key-51c2');
             INSERT INTO app_settings VALUES ('oauth_state', 'canary-csrf-state-77aa');
             INSERT INTO app_settings VALUES ('refresh', 'canary-refresh-token-9f3a');
             INSERT INTO app_settings VALUES ('wanderer', 'canary-map-key');
             INSERT INTO esi_cache(cache_key, payload_json) VALUES ('k', 'canary-esi-cache');
             INSERT INTO wallet_journal(id, character_id, amount, balance, date, description, ref_type)
                 VALUES (1, 2119990001, 123456789.25, 987654321.75, '2026-12-01', 'canary-wallet-note', 'x');
             INSERT INTO wallet_balances(character_id, balance) VALUES (2119990001, 444555666.5);",
        )
        .unwrap();
        let (bytes, content) = export(&from, &[ARIA, BRANN]);
        let text = String::from_utf8(bytes).unwrap();

        // The scan is live: what is meant to be there is found. These four
        // are every piece of text an archive carries besides slot names: the
        // plan name, the variant name, the name of its fit, and the game data
        // release. The export list shows each of them.
        for expected in [
            "Gunnery ladder",
            "Kiting webs",
            "Rifter fleet",
            "sde-test-1",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        let private = [
            // Pilot names and character numbers.
            "Aria",
            "Voss",
            "Brann",
            "Kade",
            "2119990001",
            "2119990002",
            // Sign-in data.
            "esi-skills",
            "read_assets",
            "scopes",
            "token",
            "expires",
            // What the pilot wrote about a plan and about a fit.
            "canary-plan-note",
            "small guns first",
            "canary-fit-note",
            "description",
            // The game's fitting number and the skill snapshot.
            "987650321",
            "55512345",
            "77001234",
            "45255111",
            "skillpoints",
            // Session results: training, shortages, purchase cost, timestamps.
            "86400",
            "918273645",
            "1797000",
            "basis",
            "training",
            "missing",
            "cost",
            "gates",
            // Wallet figures and plan timestamps.
            "123456789",
            "987654321",
            "444555666",
            "2026-12-0",
            "created_at",
            "updated_at",
            "character_id",
            "fitting_id",
        ];
        for value in SECRETS.iter().chain(&private) {
            assert!(!text.contains(value), "archive contains {value}");
        }

        // The only keys in the file are the documented ones.
        fn keys(value: &serde_json::Value, path: &str, out: &mut BTreeSet<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, child) in map {
                        // Maps keyed by slot, attribute, type or position.
                        let dynamic =
                            ["slots", "baseline_charges", "attributes", "parts", "pilots"]
                                .iter()
                                .any(|name| path.ends_with(name));
                        let key = if dynamic { "*" } else { key.as_str() };
                        let next = format!("{path}.{key}");
                        out.insert(next.clone());
                        keys(child, &next, out);
                    }
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|child| keys(child, path, out));
                }
                _ => {}
            }
        }
        let mut found = BTreeSet::new();
        keys(&serde_json::from_str(&text).unwrap(), "", &mut found);
        let allowed: BTreeSet<String> = [
            ".format",
            ".version",
            ".sha256",
            ".content",
            ".content.pilots",
            ".content.skill_plans",
            ".content.fit_variants",
            ".content.session_goals",
            ".content.skill_plans.pilot",
            ".content.skill_plans.item",
            ".content.skill_plans.item.name",
            ".content.skill_plans.item.entries",
            ".content.skill_plans.item.entries.skill",
            ".content.skill_plans.item.entries.level",
            ".content.fit_variants.pilot",
            ".content.fit_variants.item",
            ".content.fit_variants.item.name",
            ".content.fit_variants.item.revision",
            ".content.fit_variants.item.fit_name",
            ".content.fit_variants.item.ship",
            ".content.fit_variants.item.items",
            ".content.fit_variants.item.items.flag",
            ".content.fit_variants.item.items.type_id",
            ".content.fit_variants.item.items.quantity",
            ".content.fit_variants.item.baseline_charges",
            ".content.fit_variants.item.baseline_charges.*",
            ".content.fit_variants.item.slots",
            ".content.fit_variants.item.slots.*",
            ".content.fit_variants.item.slots.*.type_id",
            ".content.fit_variants.item.slots.*.state",
            ".content.fit_variants.item.slots.*.charge",
            ".content.fit_variants.item.slots.*.roll",
            ".content.fit_variants.item.slots.*.roll.attributes",
            ".content.fit_variants.item.slots.*.roll.attributes.*",
            ".content.fit_variants.item.slots.*.roll.public_item",
            ".content.fit_variants.item.implant",
            ".content.session_goals.owner",
            ".content.session_goals.pilots",
            ".content.session_goals.pilots.*",
            ".content.session_goals.pilots.*.origin",
            ".content.session_goals.pilots.*.deferred",
            ".content.session_goals.hull",
            ".content.session_goals.parts",
            ".content.session_goals.parts.*",
            ".content.session_goals.station",
            ".content.session_goals.budget",
            ".content.session_goals.preparation",
            ".content.session_goals.per_gate",
            ".content.session_goals.ceiling",
            ".content.session_goals.extractor",
            ".content.session_goals.fit_first",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(found, allowed);
        assert_eq!(content.pilots, ["Pilot 1", "Pilot 2"]);

        // Exporting changed nothing in the source either.
        let before = dump(&from);
        export(&from, &[ARIA, BRANN]);
        assert_eq!(dump(&from), before);
    }

    #[test]
    fn portable_plan_restore_export_takes_only_what_was_selected_and_only_named_pilots() {
        let from = source();
        // A plan whose owner is not among the pilots asked for is not listed.
        let found = archive::inventory(&from, &[BRANN]).unwrap();
        assert_eq!(found.plans.len(), 1);
        assert!(found.variants.is_empty() && found.goals.is_empty());
        assert_eq!(found.left_out, 0);

        let found = archive::inventory(&from, &[ARIA, BRANN]).unwrap();
        assert_eq!(
            (found.plans.len(), found.variants.len(), found.goals.len()),
            (3, 1, 1)
        );
        // Nothing ticked is nothing to write.
        let (empty, locals) = archive::compose(&found, &Selection::default());
        assert!(empty.is_empty() && locals.is_empty());
        assert_eq!(archive::encode(&empty), Err(Rejection::Contents));

        // Only Brann's plan: one position, and it is Brann.
        let only = Selection {
            plans: BTreeSet::from([2]),
            ..Default::default()
        };
        let (content, locals) = archive::compose(&found, &only);
        assert_eq!(locals, [BRANN]);
        assert_eq!(content.pilots, ["Pilot 1"]);
        assert_eq!(content.len(), 1);
        assert_eq!(content.skill_plans[0].item.name, "Hauler basics");

        // A variant saved with spaces around its name travels under the
        // trimmed name every list shows.
        variants::save(&from, BRANN, None, &variant("  Padded name ", "Online")).unwrap();
        let found = archive::inventory(&from, &[ARIA, BRANN]).unwrap();
        assert_eq!(found.left_out, 0);
        assert_eq!(found.variants[1].1.name, "Padded name");
        let padded = Selection {
            variants: BTreeSet::from([1]),
            ..Default::default()
        };
        let (content, _) = archive::compose(&found, &padded);
        let to = destination();
        restore(
            &to,
            &archive::decode(&archive::encode(&content).unwrap()).unwrap(),
            &[Target::Pilot(NEW_BRANN)],
        );
        let (id, name) = variants::list(&to, NEW_BRANN).unwrap().remove(0);
        assert_eq!(name, "Padded name");
        assert_eq!(
            variants::open(&to, NEW_BRANN, id).unwrap().name,
            "Padded name"
        );
        let (again, added) = restore(&to, &content, &[Target::Pilot(NEW_BRANN)]);
        assert_eq!((added, &again.variants[0]), (0, &Fate::Duplicate));

        // A stored row that cannot be read back is left out and counted.
        from.execute(
            "INSERT INTO local_fit_variants(character_id, name, payload) VALUES (?1, 'Broken', '{')",
            [ARIA],
        )
        .unwrap();
        let found = archive::inventory(&from, &[ARIA, BRANN]).unwrap();
        assert_eq!(found.variants.len(), 2);
        assert_eq!((found.left_out, found.withheld), (1, 0));

        // A pilot whose sign-in the game revoked contributes nothing, as an
        // owner or as a member of another pilot's goal, and is counted. So
        // does a pilot this installation has no sign-in for.
        assert_eq!((found.plans.len(), found.goals.len()), (3, 1));
        coverage(&from, BRANN, "jobs", "revoked");
        let found = archive::inventory(&from, &[ARIA, BRANN, 999]).unwrap();
        assert_eq!((found.left_out, found.withheld), (1, 2));
        assert!(found.plans.iter().all(|(owner, _)| *owner == ARIA));
        assert!(found.variants.iter().all(|(owner, _)| *owner == ARIA));
        assert_eq!((found.plans.len(), found.variants.len()), (2, 1));
        assert!(found.goals.is_empty(), "the shared goal names Brann");
        let all = Selection {
            plans: (0..found.plans.len()).collect(),
            variants: (0..found.variants.len()).collect(),
            goals: BTreeSet::new(),
        };
        let (content, locals) = archive::compose(&found, &all);
        assert_eq!(locals, [ARIA]);
        assert_eq!(content.pilots, ["Pilot 1"]);
    }

    /// The pilot who saved a goal owns it and need not be one of the pilots
    /// it compares. Both travel, each under their own position.
    #[test]
    fn portable_plan_restore_keeps_a_goal_owner_who_is_not_one_of_its_pilots() {
        let from = store([(ARIA, "Aria Voss"), (BRANN, "Brann Kade")]);
        let mut solo = goal(ARIA, BRANN, 90);
        solo.pilots.remove(&BRANN);
        save_goal(&from, BRANN, &solo);
        let (_, content) = export(&from, &[BRANN, ARIA]);
        let sent = &content.session_goals[0];
        assert_eq!(content.pilots, ["Pilot 1", "Pilot 2"]);
        assert_eq!(sent.owner, 0);
        assert_eq!(sent.pilots.keys().copied().collect::<Vec<_>>(), [1]);

        let to = destination();
        // Brann's position goes to the new Brann, Aria's to the new Aria.
        let mapping = [Target::Pilot(NEW_BRANN), Target::Pilot(NEW_ARIA)];
        restore(&to, &content, &mapping);
        assert!(goals(&to, NEW_ARIA).is_empty());
        let (members, checkpoint, _) = goals(&to, NEW_BRANN).remove(0);
        assert_eq!(members, BTreeSet::from([NEW_ARIA]));
        assert_eq!(
            checkpoint.goal.pilots.keys().copied().collect::<Vec<_>>(),
            [NEW_ARIA]
        );
        // Skipping the owner skips the goal, even though its pilot is mapped.
        let fresh = destination();
        let skip = [Target::Skip, Target::Pilot(NEW_ARIA)];
        let (preview, added) = restore(&fresh, &content, &skip);
        assert_eq!((added, &preview.goals[0]), (0, &Fate::Skipped));
    }

    /// The rule for a destination pilot holds for every pilot who receives
    /// anything, and holds at both checks: before the write lock is asked
    /// for, and again inside the transaction.
    #[test]
    fn portable_plan_restore_refuses_revoked_pilots_and_refused_queues_before_and_inside_the_lock()
    {
        let from = source();
        let (_, content) = export(&from, &[ARIA, BRANN]);
        // An archive with nothing but one skill plan.
        let found = archive::inventory(&from, &[ARIA, BRANN]).unwrap();
        let only = Selection {
            plans: BTreeSet::from([2]),
            ..Default::default()
        };
        let (plan_only, _) = archive::compose(&found, &only);
        assert_eq!((plan_only.len(), plan_only.skill_plans.len()), (1, 1));
        let to_brann = [Target::Pilot(NEW_BRANN)];
        let known = Known::default();

        // Before the lock. Another connection holds the write lock, so a
        // refusal that is not "storage busy" was decided without it.
        let dir = tempfile::tempdir().unwrap();
        let (to, path) = destination_file(&dir);
        to.busy_timeout(std::time::Duration::ZERO).unwrap();
        let good_plan = archive::preview(&to, &plan_only, &to_brann, &known).unwrap();
        let good = archive::preview(&to, &content, &BOTH, &known).unwrap();
        let holder = db::open_db(&path).unwrap();

        // The game revoked Brann's sign-in for a source that neither plans
        // nor session goals read. Their stored scopes are untouched.
        coverage(&to, NEW_BRANN, "jobs", "revoked");
        let before = dump(&to);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(matches!(
            archive::preview(&to, &plan_only, &to_brann, &known),
            Err(Refusal::Revoked(0))
        ));
        assert!(matches!(
            archive::restore(&to, &plan_only, &to_brann, &known, &good_plan, when()),
            Err(Refusal::Revoked(0))
        ));
        assert!(matches!(
            archive::restore(&to, &content, &BOTH, &known, &good, when()),
            Err(Refusal::Revoked(1))
        ));
        holder.execute_batch("ROLLBACK").unwrap();
        assert!(plans(&to, NEW_BRANN).is_empty());
        assert_eq!(dump(&to), before);
        // The other pilot can still be chosen for the same plan.
        let (_, added) = restore(&to, &plan_only, &[Target::Pilot(NEW_ARIA)]);
        assert_eq!(added, 1);

        // A refused skill queue blocks a session goal even though every
        // stored scope and coverage row still allows it.
        let dir = tempfile::tempdir().unwrap();
        let (to, path) = destination_file(&dir);
        to.busy_timeout(std::time::Duration::ZERO).unwrap();
        let good = archive::preview(&to, &content, &BOTH, &known).unwrap();
        let before = dump(&to);
        let refused = Known {
            refused: BTreeSet::from([NEW_BRANN]),
            ..Default::default()
        };
        let holder = db::open_db(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(matches!(
            archive::preview(&to, &content, &BOTH, &refused),
            Err(Refusal::Unauthorized(1))
        ));
        assert!(matches!(
            archive::restore(&to, &content, &BOTH, &refused, &good, when()),
            Err(Refusal::Unauthorized(1))
        ));
        holder.execute_batch("ROLLBACK").unwrap();
        assert_eq!(dump(&to), before);
        // A plan needs no skill queue, so the plan-only archive still goes.
        let dir_plan = tempfile::tempdir().unwrap();
        let (plain, _) = destination_file(&dir_plan);
        let preview = archive::preview(&plain, &plan_only, &to_brann, &refused).unwrap();
        let receipt = archive::restore(&plain, &plan_only, &to_brann, &refused, &preview, when());
        assert_eq!(receipt.unwrap().total(), 1);

        // Inside the lock. The refusal arrives after the checks made before
        // the lock have passed: the goal has two pilots, so those checks ask
        // twice. The third question is the first one asked under the lock.
        let late = Known {
            refuse_after: Some(2),
            ..Default::default()
        };
        assert!(matches!(
            archive::restore(&to, &content, &BOTH, &late, &good, when()),
            Err(Refusal::Unauthorized(0))
        ));
        assert_eq!(late.asked.get(), 3);
        assert!(to.is_autocommit());
        assert_eq!(dump(&to), before);
        // Later still: both checks pass and the insert itself asks last.
        // Everything already inserted in the transaction is rolled back.
        let latest = Known {
            refuse_after: Some(4),
            ..Default::default()
        };
        assert!(matches!(
            archive::restore(&to, &content, &BOTH, &latest, &good, when()),
            Err(Refusal::Storage(_))
        ));
        assert_eq!(latest.asked.get(), 5);
        assert!(to.is_autocommit());
        assert_eq!(dump(&to), before);

        // A sign-in revoked between the first check and the lock is seen by
        // the check inside the lock. A second connection records it at that
        // moment.
        let other = db::open_db(&path).unwrap();
        let revoking = Known::with_event(move || coverage(&other, NEW_BRANN, "jobs", "revoked"));
        let good_plan = archive::preview(&to, &plan_only, &to_brann, &known).unwrap();
        let result = archive::restore(&to, &plan_only, &to_brann, &revoking, &good_plan, when());
        assert!(revoking.fired());
        assert!(matches!(result, Err(Refusal::Revoked(0))), "{result:?}");
        assert!(plans(&to, NEW_BRANN).is_empty());
        let rows: i64 = to
            .query_row("SELECT COUNT(*) FROM skill_plans", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// A preview answers for one archive and one set of pilot choices. It
    /// confirms nothing else, however alike the outcome looks.
    #[test]
    fn portable_plan_restore_confirmation_is_bound_to_contents_and_exact_pilot_choices() {
        let (_, content) = export(&source(), &[ARIA, BRANN]);
        let dir = tempfile::tempdir().unwrap();
        let (to, path) = destination_file(&dir);
        to.busy_timeout(std::time::Duration::ZERO).unwrap();
        let known = Known::default();
        let swapped = [Target::Pilot(NEW_BRANN), Target::Pilot(NEW_ARIA)];

        // Either way round, every item would be added: the outcomes are
        // identical, item for item.
        let confirmed = archive::preview(&to, &content, &BOTH, &known).unwrap();
        let other_way = archive::preview(&to, &content, &swapped, &known).unwrap();
        let fates = |preview: &Preview| preview.all().cloned().collect::<Vec<_>>();
        assert_eq!(fates(&confirmed), fates(&other_way));
        assert_eq!(fates(&confirmed), vec![Fate::Add; 5]);
        assert_ne!(confirmed, other_way);
        // A preview is the same each time it is worked out for the same thing.
        assert_eq!(
            confirmed,
            archive::preview(&to, &content, &BOTH, &known).unwrap()
        );

        // Different contents with the same outcome, too.
        let mut edited = content.clone();
        edited.skill_plans[0].item.entries[0].level = 1;
        let for_edited = archive::preview(&to, &edited, &BOTH, &known).unwrap();
        assert_eq!(fates(&confirmed), fates(&for_edited));
        assert_ne!(confirmed, for_edited);

        // Each mismatch is refused before the write lock is asked for, which
        // another connection is holding.
        let before = dump(&to);
        let holder = db::open_db(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        for (what, contents, choices) in [
            ("the pilots swapped", &content, &swapped[..]),
            ("other contents", &edited, &BOTH[..]),
            ("a pilot skipped", &content, &[BOTH[0], Target::Skip][..]),
        ] {
            let result = archive::restore(&to, contents, choices, &known, &confirmed, when());
            assert!(
                matches!(result, Err(Refusal::Changed)),
                "{what}: {result:?}"
            );
        }
        // The confirmed archive and choices get as far as the lock.
        assert!(matches!(
            archive::restore(&to, &content, &BOTH, &known, &confirmed, when()),
            Err(Refusal::Storage(_))
        ));
        holder.execute_batch("ROLLBACK").unwrap();
        assert_eq!(dump(&to), before);

        // Storage that changed after the preview is also caught before the
        // lock: the change is committed, then the lock is held.
        plan(&to, NEW_ARIA, "Tackle", "", &[(GUNNERY, 1)]);
        let changed = dump(&to);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(matches!(
            archive::restore(&to, &content, &BOTH, &known, &confirmed, when()),
            Err(Refusal::Changed)
        ));
        holder.execute_batch("ROLLBACK").unwrap();
        assert_eq!(dump(&to), changed);

        // And caught inside the lock when it changes between the first check
        // and the lock. A second connection saves a plan under a name the
        // archive also uses, at that moment.
        let confirmed = archive::preview(&to, &content, &BOTH, &known).unwrap();
        assert_eq!(confirmed.plans[0], Fate::Rename("Tackle (imported)".into()));
        let other = db::open_db(&path).unwrap();
        let racing = Known::with_event(move || {
            plan(&other, NEW_BRANN, "Hauler basics", "", &[(GUNNERY, 2)]);
        });
        let result = archive::restore(&to, &content, &BOTH, &racing, &confirmed, when());
        assert!(racing.fired());
        assert!(matches!(result, Err(Refusal::Changed)), "{result:?}");
        assert!(to.is_autocommit());
        // Only the racing plan is new. Nothing from the archive went in.
        assert_eq!(plans(&to, NEW_ARIA).len(), 1);
        assert_eq!(
            plans(&to, NEW_BRANN),
            [(
                "Hauler basics".to_string(),
                String::new(),
                vec![(GUNNERY, 2)]
            )]
        );
        assert!(variants::list(&to, NEW_ARIA).unwrap().is_empty());
        assert!(goals(&to, NEW_ARIA).is_empty());

        // The confirmed choices, checked against storage as it now is, go in.
        let (current, added) = restore(&to, &content, &BOTH);
        assert_eq!(added, 5);
        assert_eq!(
            current.plans[2],
            Fate::Rename("Hauler basics (imported)".into())
        );
    }

    #[cfg(unix)]
    fn link(target: &std::path::Path, at: &std::path::Path) -> bool {
        std::os::unix::fs::symlink(target, at).unwrap();
        true
    }

    /// Windows lets only some accounts make links. False when it refused.
    #[cfg(windows)]
    fn link(target: &std::path::Path, at: &std::path::Path) -> bool {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let made = if target.is_dir() {
            symlink_dir(target, at)
        } else {
            symlink_file(target, at)
        };
        made.is_ok() && at.symlink_metadata().is_ok_and(|meta| meta.is_symlink())
    }

    #[test]
    fn portable_plan_restore_files_refuse_links_unsafe_paths_and_overwrites() {
        let (bytes, _) = export(&source(), &[ARIA, BRANN]);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();

        // What the pilot types must be a full path to a .json file.
        for typed in [
            "",
            "  ",
            "plans.json",
            "./plans.json",
            "../plans.json",
            "/tmp/../etc/plans.json",
            "/tmp/plans",
            "/tmp/plans.txt",
            "/tmp/.json",
            "/",
            "/tmp/a\nb.json",
            "~plans.json",
        ] {
            assert_eq!(
                archive::checked_path(typed, Some(&home)),
                Err(FileError::Path),
                "{typed:?}"
            );
        }
        assert_eq!(
            archive::checked_path(" ~/plans.JSON ", Some(&home)),
            Ok(home.join("plans.JSON"))
        );
        assert_eq!(
            archive::checked_path("~/plans.json", None),
            Err(FileError::Path)
        );

        // A new file is created for its owner only, and is read back intact.
        let file = home.join("plans.json");
        archive::write_file(&file, &bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(archive::read_file(&file).unwrap(), bytes);

        // An existing file is never replaced.
        assert_eq!(archive::write_file(&file, b"other"), Err(FileError::Exists));
        assert_eq!(std::fs::read(&file).unwrap(), bytes);

        // Links are refused as the file and anywhere above it, existing or dangling.
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let victim = outside.join("victim.json");
        std::fs::write(&victim, &bytes).unwrap();
        for (target, at, inside) in [
            (victim.clone(), "link.json", ""),
            (outside.join("absent.json"), "dangling.json", ""),
            (outside.clone(), "linked-folder", "victim.json"),
        ] {
            if !link(&target, &home.join(at)) {
                eprintln!("this account cannot make links; {at} not checked");
                continue;
            }
            let mut through = home.join(at);
            if !inside.is_empty() {
                through.push(inside);
            }
            assert_eq!(
                archive::write_file(&through, b"x"),
                Err(FileError::Unsafe),
                "{at}"
            );
            assert_eq!(archive::read_file(&through), Err(FileError::Unsafe), "{at}");
        }
        assert_eq!(std::fs::read(&victim).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);

        // A folder is not a file, a missing file is missing, and a missing
        // folder is not created.
        std::fs::create_dir(home.join("folder.json")).unwrap();
        assert_eq!(
            archive::read_file(&home.join("folder.json")),
            Err(FileError::Unsafe)
        );
        assert_eq!(
            archive::write_file(&home.join("folder.json"), b"x"),
            Err(FileError::Unsafe)
        );
        assert_eq!(
            archive::read_file(&home.join("none.json")),
            Err(FileError::Missing)
        );
        assert_eq!(
            archive::write_file(&home.join("new-folder/plans.json"), b"x"),
            Err(FileError::NoFolder)
        );
        assert!(!home.join("new-folder").exists());

        // A file past the size bound is refused without being parsed.
        let big = home.join("big.json");
        std::fs::write(&big, vec![b' '; archive::MAX_BYTES + 1]).unwrap();
        assert_eq!(archive::read_file(&big), Err(FileError::TooLarge));

        // A folder that cannot be written reports a failure and leaves no file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = home.join("locked");
            std::fs::create_dir(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
            if std::fs::write(locked.join("probe"), b"").is_err() {
                assert_eq!(
                    archive::write_file(&locked.join("plans.json"), &bytes),
                    Err(FileError::Io)
                );
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(std::fs::read_dir(&locked).unwrap().count(), 0);
        }
    }
}
