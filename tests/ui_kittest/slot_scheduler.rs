//! Order schedule panel in the Industry view (#693): AccessKit
//! labels and Tier 1 snapshots for an order that meets its
//! deadline, one that misses it, one that cannot run, and one
//! whose evidence cannot be trusted. Demo state only: no
//! backends, no database, and the demo clock (28 Nov 2026 12:00
//! UTC) so every time is stable.

use std::sync::Arc;

use crate::harness;
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use mimir::{
    app::state::{
        AppState, BlueprintsData, IndustryData, IndustryJobsData, LoadState, SectionError,
        SkillsData, View,
    },
    esi::{
        endpoints::basket::Book,
        models::{CharacterBlueprint, CharacterSkills, IndustryJob, RegionalOrder, Skill},
    },
    industry_dag::make_vs_buy::basket::Snapshot,
    names::{fitting_types::FittingTypes, industry_ref::IndustryRef, sde::Sde},
    storage::repositories::CharacterRow,
};

const ARIA: i64 = 910000001;
const MARCUS: i64 = 910000002;

/// Bundled chain: a Small Blaster Battery is built from one Light
/// Neutron Blaster I and a bought part; the blaster is built from
/// minerals.
const BATTERY: i64 = 17404;
const BATTERY_BLUEPRINT: i64 = 2813;
const BLASTER: i64 = 564;
const BLASTER_BLUEPRINT: i64 = 1115;
const MINERALS: [i64; 3] = [34, 35, 36];

const INDUSTRY: i64 = 3380;
const MASS_PRODUCTION: i64 = 3387;

const ADVANCED_MASS_PRODUCTION: i64 = 24625;
/// A station that is not the one the order is built in.
const OTHER_STATION: i64 = 60_008_494;

#[derive(Clone, Copy, PartialEq)]
enum Scene {
    /// Both pilots are read and the order has three days.
    OnTime,
    /// The on-time order before the facility bonus is entered.
    NoBonus,
    /// The on-time order with Marcus's blaster copy in another station.
    Away,
    /// Aria has every slot and forty one-run blaster copies.
    ManyJobs,
    /// The same order with two days, and the basket priced.
    Late,
    /// The battery copy is short of runs and one pilot is unread.
    Blocked,
    /// The on-time order while the app is offline.
    Offline,
}

struct Panel {
    state: AppState,
    industry: Arc<IndustryRef>,
    types: Arc<FittingTypes>,
    sde: Sde,
}

/// The station the order is built in: the basket's default hub.
fn station() -> i64 {
    AppState::new(true).basket.hub.destination.station
}

/// A blueprint in the hangar of the station the order is built in.
fn blueprint(item_id: i64, type_id: i64, runs: i64, me: i64, te: i64) -> CharacterBlueprint {
    CharacterBlueprint {
        item_id,
        type_id,
        location_id: station(),
        quantity: if runs == -1 { -1 } else { -2 },
        runs,
        material_efficiency: me,
        time_efficiency: te,
        ..Default::default()
    }
}

fn skills(levels: &[(i64, i32)]) -> CharacterSkills {
    CharacterSkills {
        skills: levels
            .iter()
            .map(|&(skill_id, level)| Skill {
                skill_id,
                active_skill_level: level,
                trained_skill_level: level,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn bundle(jobs: Vec<IndustryJob>, blueprints: Vec<CharacterBlueprint>) -> IndustryData {
    IndustryData {
        jobs: Ok(IndustryJobsData {
            jobs,
            truncated: false,
        }),
        blueprints: Ok(BlueprintsData {
            blueprints,
            truncated: false,
        }),
    }
}

fn panel(scene: Scene, size: (f32, f32)) -> Harness<'static, Panel> {
    let mut state = AppState::new(true);
    state.characters = vec![
        CharacterRow {
            character_id: ARIA,
            name: "Aria Voss".into(),
            ..Default::default()
        },
        CharacterRow {
            character_id: MARCUS,
            name: "Marcus Hale".into(),
            ..Default::default()
        },
    ];
    state.active_character_id = Some(ARIA);
    state.offline = scene == Scene::Offline;
    state.industry_chain_selected_type_id = Some(BATTERY);
    state.industry_chain_quantity = "40".into();
    let now = state.now_utc().timestamp();

    // Aria: Industry V and one level of Mass Production, so two
    // manufacturing slots. She holds the only battery blueprint.
    state.skills = LoadState::Ready(SkillsData {
        skills: if scene == Scene::ManyJobs {
            skills(&[
                (INDUSTRY, 5),
                (MASS_PRODUCTION, 5),
                (ADVANCED_MASS_PRODUCTION, 5),
            ])
        } else {
            skills(&[(INDUSTRY, 5), (MASS_PRODUCTION, 1)])
        },
        queue: Vec::new(),
    });
    let battery = if scene == Scene::Blocked {
        blueprint(1_040_000_000_001, BATTERY_BLUEPRINT, 10, 10, 20)
    } else {
        blueprint(1_040_000_000_001, BATTERY_BLUEPRINT, -1, 10, 20)
    };
    let aria = bundle(
        Vec::new(),
        if scene == Scene::ManyJobs {
            // Forty one-run copies: one job each.
            std::iter::once(battery)
                .chain(
                    (0..40)
                        .map(|at| blueprint(1_040_000_000_100 + at, BLASTER_BLUEPRINT, 1, 10, 20)),
                )
                .collect()
        } else {
            vec![
                battery,
                blueprint(1_040_000_000_002, BLASTER_BLUEPRINT, -1, 10, 20),
            ]
        },
    );
    // Marcus: one manufacturing slot, busy for two more hours, and
    // a two-run blaster copy.
    let marcus = if scene == Scene::Blocked {
        IndustryData {
            jobs: Err(SectionError {
                message: "Industry jobs need access".into(),
                needs_reauthorize: true,
            }),
            blueprints: Ok(BlueprintsData::default()),
        }
    } else {
        bundle(
            vec![IndustryJob {
                job_id: 1,
                installer_id: MARCUS,
                activity_id: 1,
                blueprint_id: 1_040_000_000_009,
                blueprint_type_id: 683,
                runs: 1,
                product_type_id: Some(582),
                status: "active".into(),
                end_date: "2026-11-28T14:00:00Z".into(),
                ..Default::default()
            }],
            vec![CharacterBlueprint {
                location_id: if scene == Scene::Away {
                    OTHER_STATION
                } else {
                    station()
                },
                ..blueprint(1_040_000_000_003, BLASTER_BLUEPRINT, 2, 0, 0)
            }],
        )
    };
    let scheduler = &mut state.slot_scheduler;
    scheduler.open = true;
    if scene != Scene::NoBonus {
        scheduler.time_bonus_percent = "0".into();
    }
    scheduler.lead_hours = 6;
    scheduler.deadline = match scene {
        Scene::Late => "2026-11-30 12:00".into(),
        _ => "2026-12-01 12:00".into(),
    };
    scheduler.note_industry(ARIA, &aria, now, now);
    scheduler.note_industry(MARCUS, &marcus, now, now);
    scheduler.note_skills(MARCUS, &skills(&[(INDUSTRY, 3)]));
    state.industry = LoadState::Ready(aria);

    if scene == Scene::Late {
        let destination = state.basket.hub.destination;
        let books = MINERALS
            .into_iter()
            .map(|id| (id, 8.0))
            .chain([(BLASTER, 420_000.0)])
            .map(|(type_id, price)| {
                (
                    type_id,
                    Book {
                        orders: vec![RegionalOrder {
                            type_id,
                            location_id: destination.station,
                            is_buy_order: false,
                            price,
                            volume_remain: 5_000_000,
                            min_volume: 1,
                            ..Default::default()
                        }],
                        observed_at: now - 60,
                        expires_at: now + 240,
                        pages: 1,
                        expected: 1,
                        issue: None,
                    },
                )
            })
            .collect();
        state.basket.snapshot = Some(Arc::new(Snapshot { destination, books }));
    }

    let mut harness = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            |ui, panel: &mut Panel| {
                // The shell keeps the schedule current before each
                // paint; this harness stands in for that pass.
                let now = panel.state.now_utc().timestamp();
                let sde = &panel.sde;
                panel.state.sync_slot_scheduler(
                    Some(&panel.industry),
                    &|skill| sde.skill_name_quiet(skill),
                    now,
                );
                let types = panel.types.clone();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    mimir::ui::widgets::card(ui, |ui| {
                        mimir::ui::industry::schedule::show(ui, &mut panel.state, &|type_id| {
                            types
                                .lookup_by_id(type_id)
                                .map_or_else(|| "Unknown Item".to_owned(), |row| row.name.clone())
                        });
                    });
                });
            },
            Panel {
                state,
                industry: IndustryRef::shared_bundled().expect("bundled industry data"),
                types: FittingTypes::shared_bundled().expect("bundled item names"),
                sde: Sde::load_bundled().expect("bundled skills"),
            },
        );
    harness.run_steps(3);
    harness
}

/// Every AccessKit label and label value in the frame.
fn texts(h: &Harness<'_, Panel>) -> Vec<String> {
    let mut out = Vec::new();
    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        out.extend(ak.label());
        out.extend(ak.value());
    }
    out
}

fn assert_clean(h: &Harness<'_, Panel>, size: (f32, f32)) {
    h.check_accessibility();
    harness::check_paint_bounds(&h.output().shapes, size).unwrap();
    for text in texts(h)
        .into_iter()
        .chain(harness::painter_texts(&h.output().shapes))
    {
        assert!(
            !harness::contains_raw_eve_id(&text),
            "raw EVE id in {text:?}"
        );
        for id in ["910000001", "910000002", "1040000000", "17404", "2813"] {
            assert!(!text.contains(id), "identity {id} leaked in {text:?}");
        }
    }
}

const BLASTER_NAME: &str = "Light Neutron Blaster I";
const BATTERY_NAME: &str = "Small Blaster Battery";

/// How many distinct texts in the frame start with `prefix`.
fn starts_with(h: &Harness<'_, Panel>, prefix: &str) -> usize {
    texts(h)
        .into_iter()
        .filter(|text| text.starts_with(prefix))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

#[test]
fn slot_scheduler_on_time_order_labels() {
    for size in harness::VIEWPORTS {
        let h = panel(Scene::OnTime, size);
        h.get_by_label("Order schedule");
        h.get_by_label("On time");
        h.get_by_label("Finishes 01 Dec 06:56 UTC \u{00b7} 5 h 4 m before the deadline");
        h.get_by_label("Schedule timeline \u{00b7} 3 jobs on 2 slots \u{00b7} now to +3 d");
        // The one delay that sets the finish, and how long it idles.
        h.get_by_label(
            "Controlling delay \u{00b7} Tritanium is bought and arrives 28 Nov 18:00 UTC \u{00b7} 6 h idle on the critical path",
        );
        // Each job: when, who, which slot, which kind of blueprint,
        // and what it waited for.
        h.get_by_label("28 Nov 18:00 UTC to 29 Nov 01:36 UTC");
        h.get_by_label(format!("{BLASTER_NAME} \u{00d7} 38 runs").as_str());
        // Her second slot stays free: the battery job needs the
        // blasters first, so both of her jobs share one slot.
        assert_eq!(
            h.query_all_by_label("Aria Voss \u{00b7} slot 1 \u{00b7} original")
                .count(),
            2
        );
        h.get_by_label(format!("{BLASTER_NAME} \u{00d7} 2 runs").as_str());
        h.get_by_label("Marcus Hale \u{00b7} slot 1 \u{00b7} copy");
        h.get_by_label("29 Nov 01:36 UTC to 01 Dec 06:56 UTC");
        h.get_by_label(format!("{BATTERY_NAME} \u{00d7} 40 runs").as_str());
        // The handoff: the battery job starts when the blasters exist.
        h.get_by_label(format!("after {BLASTER_NAME} is built").as_str());
        assert_eq!(h.query_all_by_label("after Tritanium is bought").count(), 2);
        assert_eq!(h.query_all_by_label("Manufacturing").count(), 3);
        h.get_by_label("4 materials to buy \u{00b7} arriving 28 Nov 18:00 UTC");
        h.get_by_label("Manufacturing 2 of 2 free \u{00b7} Reaction 1 of 1 free");
        h.get_by_label("Manufacturing 0 of 1 free \u{00b7} Reaction 1 of 1 free");
        assert!(h.query_by_label("Blocked").is_none());
        assert!(h.query_by_label("Unverified").is_none());
        assert!(h.query_by_label("Deadline missed").is_none());
        assert_clean(&h, size);
    }
}

#[test]
fn slot_scheduler_late_order_compares_buying_with_waiting() {
    for size in harness::VIEWPORTS {
        let mut h = panel(Scene::Late, size);
        h.get_by_label("Deadline missed");
        h.get_by_label("Finishes 01 Dec 06:56 UTC \u{00b7} 18 h 56 m after the deadline");
        assert!(h.query_by_label("On time").is_none());
        // Hours saved against extra ISK, from the basket's asks.
        h.get_by_label(
            format!(
                "Buy 40 \u{00d7} {BLASTER_NAME} \u{00b7} finishes 7 h 36 m sooner \u{00b7} costs 16,096,264.00 ISK more"
            )
            .as_str(),
        );
        assert_clean(&h, size);
        h.get_by_label(format!("Buy {BLASTER_NAME} instead of building it").as_str())
            .click();
        h.run_steps(3);
        // A what-if, named as one, and it can be undone.
        h.get_by_label(format!("Buying {BLASTER_NAME} instead of building it").as_str());
        h.get_by_label("Finishes 30 Nov 23:20 UTC \u{00b7} 11 h 20 m after the deadline");
        h.get_by_label("Schedule timeline \u{00b7} 1 job on 1 slot \u{00b7} now to +2 d 11 h");
        assert!(h
            .query_by_label(format!("{BLASTER_NAME} \u{00d7} 38 runs").as_str())
            .is_none());
        h.get_by_label(format!("Build {BLASTER_NAME} again").as_str())
            .click();
        h.run_steps(3);
        h.get_by_label("Finishes 01 Dec 06:56 UTC \u{00b7} 18 h 56 m after the deadline");
        assert_clean(&h, size);
    }
}

#[test]
fn slot_scheduler_unpriced_alternative_asks_for_a_quote() {
    let size = harness::VIEWPORTS[1];
    let h = panel(Scene::OnTime, size);
    // No basket quote: the time saved is still shown, the ISK is not
    // invented.
    h.get_by_label(
        format!(
            "Buy 40 \u{00d7} {BLASTER_NAME} \u{00b7} finishes 7 h 36 m sooner \u{00b7} Quote needed \u{00b7} price the basket"
        )
        .as_str(),
    );
    assert_eq!(starts_with(&h, "Buy 40"), 1);
}

#[test]
fn slot_scheduler_blocked_order_shows_no_finish_time() {
    for size in harness::VIEWPORTS {
        let h = panel(Scene::Blocked, size);
        // The badge and the row badge.
        assert_eq!(h.query_all_by_label("Blocked").count(), 2);
        h.get_by_label("Blocked \u{00b7} 1 stage cannot run \u{00b7} no finish time");
        h.get_by_label(format!("{BATTERY_NAME} \u{00b7} copies hold 10 of 40 runs").as_str());
        // The unread pilot is named and left out, not assumed idle.
        h.get_by_label("Jobs unread \u{00b7} check industry access");
        assert_eq!(
            starts_with(&h, "Finishes"),
            0,
            "a blocked order has no finish"
        );
        assert!(h.query_by_label("On time").is_none());
        assert!(h.query_by_label("Deadline missed").is_none());
        assert!(h
            .query_by_label("Marcus Hale \u{00b7} slot 1 \u{00b7} copy")
            .is_none());
        assert_clean(&h, size);
    }
}

#[test]
fn slot_scheduler_offline_evidence_is_unverified() {
    for size in harness::VIEWPORTS {
        let h = panel(Scene::Offline, size);
        h.get_by_label("Unverified");
        h.get_by_label("Finishes 01 Dec 06:56 UTC if the evidence below still holds");
        h.get_by_label("Offline \u{00b7} evidence not refreshed");
        assert!(h.query_by_label("On time").is_none());
        assert_eq!(starts_with(&h, "Finishes"), 1);
        assert_clean(&h, size);
    }
}

#[test]
fn slot_scheduler_options_change_the_schedule() {
    let size = harness::VIEWPORTS[0];
    let mut h = panel(Scene::OnTime, size);
    // Purchases on hand now: nothing idles, the job time controls.
    h.get_by_label("0 h").click();
    h.run_steps(3);
    h.get_by_label("Finishes 01 Dec 00:56 UTC \u{00b7} 11 h 4 m before the deadline");
    h.get_by_label("4 materials to buy \u{00b7} no arrival delay set");
    // Leaving a pilot out removes that pilot's jobs.
    h.get_by_label("Schedule Marcus Hale").click();
    h.run_steps(3);
    assert!(h
        .query_by_label("Marcus Hale \u{00b7} slot 1 \u{00b7} copy")
        .is_none());
    h.get_by_label(format!("{BLASTER_NAME} \u{00d7} 40 runs").as_str());
    h.get_by_label("Schedule Marcus Hale").click();
    h.run_steps(3);
    h.get_by_label("Marcus Hale \u{00b7} slot 1 \u{00b7} copy");
    // A second order line shares the same pilots and blueprints.
    h.get_by_label(format!("Add {BATTERY_NAME} to the order").as_str())
        .click();
    h.run_steps(3);
    h.get_by_label(format!("40 \u{00d7} {BATTERY_NAME}").as_str());
    h.get_by_label(format!("Remove {BATTERY_NAME} from the order").as_str())
        .click();
    h.run_steps(3);
    h.get_by_label(
        format!("40 \u{00d7} {BATTERY_NAME} \u{00b7} the product chosen above").as_str(),
    );
    // A deadline that is not a time is said to be one, and no
    // verdict is drawn from it.
    let scheduler = &mut h.state_mut().state.slot_scheduler;
    scheduler.deadline = "next tuesday".into();
    scheduler.touch();
    h.run_steps(3);
    h.get_by_label(mimir::ui::industry::schedule::DEADLINE_HINT);
    h.get_by_label("No deadline");
    assert!(h.query_by_label("On time").is_none());
    h.get_by_label("Hide schedule").click();
    h.run_steps(2);
    assert!(!h.state().state.slot_scheduler.open);
    assert_clean(&h, size);
}

#[test]
fn slot_scheduler_opens_from_the_industry_view_in_the_demo() {
    let size = harness::VIEWPORTS[1];
    let mut h = harness::shell_harness(harness::demo_app(), size);
    harness::show_view(&mut h, View::Industry);
    assert!(h.query_by_label("Order schedule").is_none());
    h.get_by_label("Calculators").click();
    h.run_steps(3);
    h.get_by_label(mimir::ui::industry::schedule::OPEN_LABEL)
        .click();
    h.run_steps(4);
    h.get_by_label("Order schedule");
    // Nothing is scheduled until the facility's bonus is stated.
    h.get_by_label("Blocked \u{00b7} facility time bonus not entered \u{00b7} no finish time");
    h.get_by_label(mimir::ui::industry::schedule::BONUS_HINT);
    let bonus = h.get_by_role_and_label(
        egui::accesskit::Role::TextInput,
        mimir::ui::industry::schedule::BONUS_LABEL,
    );
    bonus.focus();
    bonus.set_text_value_accesskit("0");
    h.run_steps(4);
    assert!(h
        .query_by_label(mimir::ui::industry::schedule::BONUS_HINT)
        .is_none());
    // Neither demo pilot owns the blueprints for the demo product,
    // so the demo says so and shows no finish time.
    h.get_by_label("Blocked \u{00b7} 2 stages cannot run \u{00b7} no finish time");
    // A job that ended before the demo clock still holds its slot
    // until it is delivered, and the panel says so.
    h.get_by_label("Aria Voss must deliver 1 finished job to free a slot");
    // Both demo pilots were read from the bundle without a switch.
    h.get_by_label("Schedule Aria Voss");
    h.get_by_label("Schedule Marcus Hale");
    assert!(h
        .query_by_label(mimir::app::slot_scheduler::Gap::Industry.label())
        .is_none());
    harness::assert_structural(&h, View::Industry, size);
}

#[test]
fn slot_scheduler_needs_the_facility_bonus_before_any_verdict() {
    for size in harness::VIEWPORTS {
        let mut h = panel(Scene::NoBonus, size);
        // The badge, and no row per stage repeating the reason.
        assert_eq!(h.query_all_by_label("Blocked").count(), 1);
        h.get_by_label("Blocked \u{00b7} facility time bonus not entered \u{00b7} no finish time");
        h.get_by_label(mimir::ui::industry::schedule::BONUS_HINT);
        assert_eq!(starts_with(&h, "Finishes"), 0);
        assert_eq!(starts_with(&h, "Schedule timeline"), 0);
        assert!(h.query_by_label("On time").is_none());
        assert_clean(&h, size);
        // A value outside what the game gives is not an answer.
        let bonus = h.get_by_role_and_label(
            egui::accesskit::Role::TextInput,
            mimir::ui::industry::schedule::BONUS_LABEL,
        );
        bonus.focus();
        bonus.set_text_value_accesskit("90");
        h.run_steps(3);
        assert!(h.state().state.text_input_focused);
        h.get_by_label(mimir::ui::industry::schedule::BONUS_HINT);
        assert!(h.query_by_label("On time").is_none());
        // Zero, stated, is one: the schedule is the on-time order.
        let scheduler = &mut h.state_mut().state.slot_scheduler;
        scheduler.time_bonus_percent = "0".into();
        scheduler.touch();
        h.run_steps(3);
        h.get_by_label("On time");
        h.get_by_label("Finishes 01 Dec 06:56 UTC \u{00b7} 5 h 4 m before the deadline");
        assert!(h
            .query_by_label(mimir::ui::industry::schedule::BONUS_HINT)
            .is_none());
        assert_clean(&h, size);
    }
}

#[test]
fn slot_scheduler_a_blueprint_elsewhere_is_left_out_unless_assumed_moved() {
    let size = harness::VIEWPORTS[1];
    let mut h = panel(Scene::Away, size);
    // Marcus's two-run copy is in another station. Aria's original
    // does all forty blaster runs, and the panel says what it left out.
    h.get_by_label("On time");
    h.get_by_label("1 blueprint is at another location \u{00b7} left out");
    h.get_by_label(format!("{BLASTER_NAME} \u{00d7} 40 runs").as_str());
    assert!(h
        .query_by_label("Marcus Hale \u{00b7} slot 1 \u{00b7} copy")
        .is_none());
    // Only the buy-instead comparison is a what-if so far.
    assert_eq!(h.query_all_by_label("What if").count(), 1);
    // The explicit what-if uses it, is labelled as one, and is not
    // a verdict.
    let hub = h.state().state.basket.hub.name;
    h.get_by_label(
        format!("Assume blueprints and job output elsewhere are moved to {hub}").as_str(),
    )
    .click();
    h.run_steps(3);
    h.get_by_label("Unverified");
    h.get_by_label("Assumes 1 item is already moved to the station \u{00b7} the move is not timed");
    h.get_by_label("Marcus Hale \u{00b7} slot 1 \u{00b7} copy");
    // The option's own badge, beside the buy-instead comparison's.
    assert_eq!(h.query_all_by_label("What if").count(), 2);
    assert!(h.query_by_label("On time").is_none());
    assert!(h
        .query_by_label("1 blueprint is at another location \u{00b7} left out")
        .is_none());
    assert_clean(&h, size);
}

#[test]
fn slot_scheduler_lists_every_job_and_numbers_copies_of_one_blueprint() {
    let size = harness::VIEWPORTS[1];
    let mut h = panel(Scene::ManyJobs, size);
    // Marcus's two-run copy takes two blasters; 38 of Aria's
    // one-run copies take the rest, one job each. Then the battery.
    h.get_by_label("40 jobs \u{00b7} scroll the list for all of them");
    h.get_by_label("Schedule timeline \u{00b7} 40 jobs on 12 slots \u{00b7} now to +3 d");
    // Copies of the one blueprint type are told apart by their
    // place among them, never by an item id.
    h.get_by_label("Aria Voss \u{00b7} slot 1 \u{00b7} copy 1 of 38");
    h.get_by_label("Aria Voss \u{00b7} slot 2 \u{00b7} copy 2 of 38");
    assert_clean(&h, size);
    // The battery job starts last, so it is past the rows in view.
    let battery = format!("{BATTERY_NAME} \u{00d7} 40 runs");
    assert!(h.query_by_label(battery.as_str()).is_none());
    // Scrolling the list reaches it: every job is listed.
    h.get_by_label("Aria Voss \u{00b7} slot 1 \u{00b7} copy 1 of 38")
        .hover();
    h.run_steps(2);
    for _ in 0..6 {
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -400.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(2);
    }
    h.get_by_label(battery.as_str());
    h.get_by_label("Aria Voss \u{00b7} slot 1 \u{00b7} original");
    assert!(starts_with(&h, "Aria Voss \u{00b7} slot") > 1);
    assert_clean(&h, size);
}

#[cfg(target_os = "linux")]
#[test]
fn slot_scheduler_state_snapshots() {
    if !harness::adapter_available_or_skip("Order schedule snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, scene) in [
        ("feasible", Scene::OnTime),
        ("deadline_missed", Scene::Late),
        ("blocked", Scene::Blocked),
        ("facility_bonus_needed", Scene::NoBonus),
        ("blueprint_elsewhere", Scene::Away),
        ("many_jobs", Scene::ManyJobs),
    ] {
        for size in harness::VIEWPORTS {
            let mut h = panel(scene, size);
            h.get_by_label("Order schedule");
            h.snapshot_options(
                format!("card_693/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
