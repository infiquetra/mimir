use super::*;

const HOUR: i64 = 3600;
const NOW: i64 = 1_796_040_000;

// Products.
const HULL: i64 = 3001;
const RIG: i64 = 3002;
const POLYMER: i64 = 3003;
const PART: i64 = 3004;
// Bought inputs.
const ORE: i64 = 34;
const GAS: i64 = 35;
// Blueprint types.
const HULL_BP: i64 = 1001;
const RIG_BP: i64 = 1002;
const POLYMER_BP: i64 = 1003;
const PART_BP: i64 = 1004;

const REACTIONS: i64 = 45746;
const ARIA: i64 = 7;
const MARCUS: i64 = 8;

/// A hull needs two polymers and a rig needs three; one reaction
/// run makes five. Every manufacturing run takes an hour and the
/// reaction takes two. A part is a one-hour job from ore alone.
fn industry() -> IndustryRef {
    IndustryRef::from_json(
        r#"{"materials":[
            {"typeId":1001,"activityId":1,"materialTypeId":3003,"quantity":2},
            {"typeId":1001,"activityId":1,"materialTypeId":34,"quantity":10},
            {"typeId":1002,"activityId":1,"materialTypeId":3003,"quantity":3},
            {"typeId":1002,"activityId":1,"materialTypeId":34,"quantity":5},
            {"typeId":1003,"activityId":11,"materialTypeId":35,"quantity":4},
            {"typeId":1004,"activityId":1,"materialTypeId":34,"quantity":1},
            {"typeId":1005,"activityId":1,"materialTypeId":3006,"quantity":1},
            {"typeId":1006,"activityId":1,"materialTypeId":3005,"quantity":1}],
        "products":[
            {"typeId":1001,"activityId":1,"productTypeId":3001,"quantity":1},
            {"typeId":1002,"activityId":1,"productTypeId":3002,"quantity":1},
            {"typeId":1003,"activityId":11,"productTypeId":3003,"quantity":5},
            {"typeId":1004,"activityId":1,"productTypeId":3004,"quantity":1},
            {"typeId":1005,"activityId":1,"productTypeId":3005,"quantity":1},
            {"typeId":1006,"activityId":1,"productTypeId":3006,"quantity":1}],
        "activities":[
            {"typeId":1001,"activityId":1,"time":3600},
            {"typeId":1002,"activityId":1,"time":3600},
            {"typeId":1003,"activityId":11,"time":7200},
            {"typeId":1004,"activityId":1,"time":3600},
            {"typeId":1005,"activityId":1,"time":3600},
            {"typeId":1006,"activityId":1,"time":3600}],
        "skills":[
            {"typeId":1003,"activityId":11,"skillId":45746,"level":3}]}"#,
    )
    .expect("fixture loads")
}

fn pilot(id: i64, skills: &[(i64, i64)]) -> Pilot {
    Pilot {
        id,
        skills: skills.iter().copied().collect(),
    }
}

fn original(item_id: i64, type_id: i64, owner: i64) -> Blueprint {
    Blueprint {
        item_id,
        type_id,
        owner,
        runs: None,
        me: 0,
        te: 0,
        seen: NOW,
        here: true,
    }
}

fn copy(item_id: i64, type_id: i64, owner: i64, runs: i64) -> Blueprint {
    Blueprint {
        runs: Some(runs),
        ..original(item_id, type_id, owner)
    }
}

fn live(owner: i64, activity_id: i64, blueprint_item_id: i64, end: i64) -> LiveJob {
    LiveJob {
        owner,
        activity_id,
        blueprint_item_id,
        blueprint_type_id: 0,
        product_type_id: None,
        runs: 1,
        end: Some(end),
        state: LiveState::Active,
        output_here: true,
    }
}

fn problem(orders: &[(i64, i64)], pilots: Vec<Pilot>, blueprints: Vec<Blueprint>) -> Problem {
    Problem {
        now: NOW,
        orders: orders
            .iter()
            .map(|&(product, quantity)| Order { product, quantity })
            .collect(),
        buy: BTreeSet::new(),
        pilots,
        blueprints,
        live: Vec::new(),
        stock: None,
        purchase_lead: 0,
        time_bonus: Some(0.0),
        assume_transfer: false,
    }
}

fn run(problem: &Problem) -> Schedule {
    solve(&industry(), problem)
}

fn jobs_for(schedule: &Schedule, product: i64) -> Vec<&Job> {
    schedule
        .jobs
        .iter()
        .filter(|job| job.product == product)
        .collect()
}

#[test]
fn production_deadline_one_original_serialises_runs_and_a_second_halves_the_time() {
    // Two slots are free, but both runs need the same original.
    let two_slots = pilot(ARIA, &[(MASS_PRODUCTION, 1)]);
    assert_eq!(two_slots.slots(SlotKind::Manufacturing), 2);
    let one = problem(
        &[(PART, 2)],
        vec![two_slots.clone()],
        vec![original(1, PART_BP, ARIA)],
    );
    let schedule = run(&one);
    assert!(schedule.blocked.is_empty(), "{:?}", schedule.blocked);
    assert_eq!(schedule.jobs.len(), 1);
    assert_eq!(schedule.jobs[0].runs, 2);
    assert_eq!(schedule.finish, Some(NOW + 2 * HOUR));
    assert_eq!(
        schedule.verdict(Some(NOW + HOUR)),
        Verdict::Late { by: HOUR }
    );

    // A second original lets the two runs go side by side.
    let mut two = one.clone();
    two.blueprints.push(original(2, PART_BP, ARIA));
    let schedule = run(&two);
    assert_eq!(schedule.jobs.len(), 2);
    assert!(schedule.jobs.iter().all(|job| job.runs == 1));
    assert_ne!(schedule.jobs[0].slot, schedule.jobs[1].slot);
    assert_ne!(
        schedule.jobs[0].blueprint_item_id,
        schedule.jobs[1].blueprint_item_id
    );
    assert_eq!(schedule.finish, Some(NOW + HOUR));
    assert_eq!(
        schedule.verdict(Some(NOW + HOUR)),
        Verdict::OnTime { spare: 0 }
    );

    // The second original may belong to another pilot.
    let mut shared = one.clone();
    shared.pilots.push(pilot(MARCUS, &[]));
    shared.blueprints.push(original(2, PART_BP, MARCUS));
    let schedule = run(&shared);
    assert_eq!(schedule.finish, Some(NOW + HOUR));
    let owners: BTreeSet<i64> = schedule.jobs.iter().map(|job| job.pilot).collect();
    assert_eq!(owners, BTreeSet::from([ARIA, MARCUS]));

    // With one slot a second original does not help.
    let mut one_slot = two.clone();
    one_slot.pilots = vec![pilot(ARIA, &[])];
    assert_eq!(run(&one_slot).finish, Some(NOW + 2 * HOUR));
}

#[test]
fn production_deadline_limited_run_copy_cannot_schedule_more_runs_than_it_holds() {
    let aria = pilot(ARIA, &[(MASS_PRODUCTION, 1)]);
    // A one-run copy cannot schedule two runs.
    let short = problem(
        &[(PART, 2)],
        vec![aria.clone()],
        vec![copy(1, PART_BP, ARIA, 1)],
    );
    let schedule = run(&short);
    assert_eq!(
        schedule.blocked,
        vec![Blocked {
            product: PART,
            runs: 2,
            reason: Block::RunsShort { have: 1, need: 2 }
        }]
    );
    assert!(schedule.jobs.is_empty());
    assert_eq!(schedule.finish, None);
    assert_eq!(schedule.lines[0].ready, None);
    assert_eq!(schedule.verdict(Some(NOW + 99 * HOUR)), Verdict::Blocked);

    // One run on it is fine.
    let exact = problem(
        &[(PART, 1)],
        vec![aria.clone()],
        vec![copy(1, PART_BP, ARIA, 1)],
    );
    let schedule = run(&exact);
    assert_eq!(schedule.finish, Some(NOW + HOUR));
    assert!(!schedule.jobs[0].original);

    // Three runs and two runs on separate copies cover five, and
    // neither copy is asked for more than it holds.
    let pair = problem(
        &[(PART, 5)],
        vec![aria.clone()],
        vec![copy(1, PART_BP, ARIA, 3), copy(2, PART_BP, ARIA, 2)],
    );
    let schedule = run(&pair);
    let mut runs: Vec<(i64, i64)> = schedule
        .jobs
        .iter()
        .map(|job| (job.blueprint_item_id, job.runs))
        .collect();
    runs.sort_unstable();
    assert_eq!(runs, vec![(1, 3), (2, 2)]);
    assert_eq!(schedule.finish, Some(NOW + 3 * HOUR));

    // On one slot the second copy joins only because the first
    // cannot hold the runs, and the two run one after the other.
    let mut queued = pair.clone();
    queued.pilots = vec![pilot(ARIA, &[])];
    let schedule = run(&queued);
    assert_eq!(schedule.jobs.len(), 2);
    assert_eq!(schedule.finish, Some(NOW + 5 * HOUR));

    // A copy inside a running job is left out: its remaining runs
    // are not known until that job is delivered.
    let mut busy = exact.clone();
    busy.live.push(live(ARIA, 1, 1, NOW + HOUR));
    let schedule = run(&busy);
    assert_eq!(schedule.copies_in_use, 1);
    assert_eq!(schedule.blocked[0].reason, Block::NoBlueprint);
    assert_eq!(schedule.finish, None);
}

#[test]
fn production_deadline_two_order_lines_share_one_intermediate_batch() {
    // A hull needs two polymers and a rig three: five in all, which
    // is one reaction run. Sized per line it would be two runs.
    let aria = pilot(ARIA, &[(MASS_PRODUCTION, 1), (REACTIONS, 3)]);
    let order = problem(
        &[(HULL, 1), (RIG, 1)],
        vec![aria],
        vec![
            original(1, HULL_BP, ARIA),
            original(2, RIG_BP, ARIA),
            original(3, POLYMER_BP, ARIA),
        ],
    );
    let schedule = run(&order);
    assert!(schedule.blocked.is_empty(), "{:?}", schedule.blocked);
    let polymer = jobs_for(&schedule, POLYMER);
    assert_eq!(polymer.len(), 1);
    assert_eq!((polymer[0].runs, polymer[0].output), (1, 5));
    assert_eq!(polymer[0].kind, SlotKind::Reaction);
    assert_eq!((polymer[0].start, polymer[0].finish), (NOW, NOW + 2 * HOUR));
    assert_eq!(schedule.purchases, vec![(ORE, 15), (GAS, 4)]);

    // Neither consumer starts before the batch is done, and each
    // names the batch as what it waited for.
    let producer = schedule
        .jobs
        .iter()
        .position(|job| job.product == POLYMER)
        .expect("polymer job");
    for product in [HULL, RIG] {
        let job = jobs_for(&schedule, product)[0];
        assert_eq!(job.start, NOW + 2 * HOUR);
        assert_eq!(
            job.wait,
            Wait::Material {
                type_id: POLYMER,
                source: Supply::Job(producer),
                at: NOW + 2 * HOUR
            }
        );
    }
    assert_eq!(schedule.finish, Some(NOW + 3 * HOUR));
    assert_eq!(
        schedule
            .lines
            .iter()
            .map(|line| line.ready)
            .collect::<Vec<_>>(),
        vec![Some(NOW + 3 * HOUR), Some(NOW + 3 * HOUR)]
    );
    // The path is the hull and the batch it waited for, with no
    // idle time: the chain's own work is the limit.
    let path = schedule.critical.as_ref().expect("critical path");
    assert_eq!(path.jobs.len(), 2);
    assert_eq!(schedule.jobs[path.jobs[1]].product, POLYMER);
    assert_eq!((path.control, path.idle), (Control::Work, 0));

    // On one manufacturing slot the two final jobs queue.
    let mut one_slot = order.clone();
    one_slot.pilots = vec![pilot(ARIA, &[(REACTIONS, 3)])];
    let schedule = run(&one_slot);
    assert_eq!(schedule.finish, Some(NOW + 4 * HOUR));
    let second = jobs_for(&schedule, RIG)[0];
    assert!(matches!(
        second.wait,
        Wait::Slot {
            by: Occupant::Job(_),
            ..
        }
    ));
}

#[test]
fn production_deadline_two_pilots_with_asymmetric_slots_and_skills() {
    // Aria has one manufacturing slot, Marcus three. Each has as
    // many originals as slots.
    let aria = pilot(ARIA, &[]);
    let marcus = pilot(MARCUS, &[(MASS_PRODUCTION, 2), (REACTIONS, 4)]);
    assert_eq!(aria.slots(SlotKind::Manufacturing), 1);
    assert_eq!(marcus.slots(SlotKind::Manufacturing), 3);
    let order = problem(
        &[(PART, 8)],
        vec![aria.clone(), marcus.clone()],
        vec![
            original(1, PART_BP, ARIA),
            original(2, PART_BP, ARIA),
            original(11, PART_BP, MARCUS),
            original(12, PART_BP, MARCUS),
            original(13, PART_BP, MARCUS),
        ],
    );
    let schedule = run(&order);
    // Four lanes of two runs: Aria's second original would only
    // queue behind her one slot, so it is not used.
    assert_eq!(schedule.finish, Some(NOW + 2 * HOUR));
    assert_eq!(schedule.jobs.len(), 4);
    assert_eq!(
        jobs_for(&schedule, PART)
            .iter()
            .map(|j| j.runs)
            .sum::<i64>(),
        8
    );
    let by_pilot = |id: i64| -> Vec<usize> {
        let mut slots: Vec<usize> = schedule
            .jobs
            .iter()
            .filter(|job| job.pilot == id)
            .map(|job| job.slot)
            .collect();
        slots.sort_unstable();
        slots
    };
    assert_eq!(by_pilot(ARIA), vec![0]);
    assert_eq!(by_pilot(MARCUS), vec![0, 1, 2]);

    // Only Marcus has Reactions 3, so the polymer runs on his copy
    // even though Aria owns one too.
    let mut reaction = problem(
        &[(POLYMER, 5)],
        vec![aria.clone(), marcus],
        vec![
            original(1, POLYMER_BP, ARIA),
            original(2, POLYMER_BP, MARCUS),
        ],
    );
    let schedule = run(&reaction);
    assert_eq!(schedule.jobs.len(), 1);
    assert_eq!(schedule.jobs[0].pilot, MARCUS);
    // If the only copy is Aria's, the stage is blocked on her skill
    // and no finish time is given.
    reaction.blueprints.truncate(1);
    let schedule = run(&reaction);
    assert_eq!(
        schedule.blocked,
        vec![Blocked {
            product: POLYMER,
            runs: 1,
            reason: Block::SkillShort {
                pilot: ARIA,
                skill: REACTIONS,
                need: 3,
                have: 0
            }
        }]
    );
    assert_eq!(schedule.finish, None);
}

#[test]
fn production_deadline_occupied_slot_or_blueprint_delays_the_start() {
    let base = problem(
        &[(PART, 1)],
        vec![pilot(ARIA, &[])],
        vec![original(1, PART_BP, ARIA)],
    );
    assert_eq!(run(&base).jobs[0].wait, Wait::None);

    // Aria's one manufacturing slot is running another job.
    let mut slot = base.clone();
    slot.live.push(live(ARIA, 1, 900, NOW + 5_000));
    let schedule = run(&slot);
    assert_eq!(schedule.jobs[0].start, NOW + 5_000);
    assert_eq!(
        schedule.jobs[0].wait,
        Wait::Slot {
            by: Occupant::Running,
            until: NOW + 5_000
        }
    );
    assert_eq!(schedule.finish, Some(NOW + 5_000 + HOUR));
    let path = schedule.critical.as_ref().expect("critical path");
    assert_eq!(
        path.control,
        Control::SlotBusy {
            pilot: ARIA,
            kind: SlotKind::Manufacturing,
            until: NOW + 5_000
        }
    );
    assert_eq!(path.idle, 5_000);

    // A reaction or a research job does not use a manufacturing
    // slot, so neither delays the part.
    for activity in [11, 3] {
        let mut other = base.clone();
        other.live.push(live(ARIA, activity, 900, NOW + 5_000));
        assert_eq!(run(&other).jobs[0].start, NOW);
    }

    // The original itself is being researched: the slot is free but
    // the copy is not.
    let mut research = base.clone();
    research.live.push(live(ARIA, 3, 1, NOW + 9_000));
    let schedule = run(&research);
    assert_eq!(schedule.jobs[0].start, NOW + 9_000);
    assert_eq!(
        schedule.critical.as_ref().map(|path| path.control),
        Some(Control::BlueprintBusy {
            item_id: 1,
            type_id: PART_BP,
            until: NOW + 9_000
        })
    );

    // A finished job still holds its slot until it is delivered.
    // The schedule assumes that happens now and says so.
    let mut finished = base.clone();
    finished.live.push(live(ARIA, 1, 900, NOW - 60));
    let schedule = run(&finished);
    assert_eq!(schedule.jobs[0].start, NOW);
    assert_eq!(schedule.deliver_first, BTreeMap::from([(ARIA, 1)]));

    // A paused job holds the slot for a time nobody knows.
    let mut paused = base.clone();
    paused.live.push(LiveJob {
        state: LiveState::Paused,
        ..live(ARIA, 1, 900, NOW + 60)
    });
    let schedule = run(&paused);
    assert_eq!(schedule.blocked[0].reason, Block::SlotsHeld { pilot: ARIA });
    assert_eq!(schedule.finish, None);
    // Paused on the copy itself, with a slot free.
    let mut held = base.clone();
    held.live.push(LiveJob {
        state: LiveState::Paused,
        ..live(ARIA, 3, 1, NOW + 60)
    });
    assert_eq!(run(&held).blocked[0].reason, Block::BlueprintHeld);
}

#[test]
fn production_deadline_delayed_material_arrival_shifts_the_downstream_start() {
    let aria = pilot(ARIA, &[(REACTIONS, 3)]);
    let mut order = problem(
        &[(HULL, 1)],
        vec![aria],
        vec![original(1, HULL_BP, ARIA), original(3, POLYMER_BP, ARIA)],
    );
    // Everything bought is on hand at once: the reaction starts
    // now and the hull follows it.
    let prompt = run(&order);
    assert_eq!(jobs_for(&prompt, POLYMER)[0].start, NOW);
    assert_eq!(jobs_for(&prompt, HULL)[0].start, NOW + 2 * HOUR);
    assert_eq!(prompt.finish, Some(NOW + 3 * HOUR));

    // Purchases take four hours to arrive. The reaction waits for
    // its gas, and the hull start moves by the same four hours.
    order.purchase_lead = 4 * HOUR;
    let late = run(&order);
    assert_eq!(late.purchase_at, NOW + 4 * HOUR);
    let polymer = jobs_for(&late, POLYMER)[0];
    assert_eq!(polymer.start, NOW + 4 * HOUR);
    assert_eq!(
        polymer.wait,
        Wait::Material {
            type_id: GAS,
            source: Supply::Purchase,
            at: NOW + 4 * HOUR
        }
    );
    assert_eq!(jobs_for(&late, HULL)[0].start, NOW + 6 * HOUR);
    assert_eq!(late.finish, Some(NOW + 7 * HOUR));
    let path = late.critical.as_ref().expect("critical path");
    assert_eq!(
        path.control,
        Control::Purchase {
            type_id: GAS,
            at: NOW + 4 * HOUR
        }
    );
    assert_eq!(path.idle, 4 * HOUR);

    // Gas already in free stock: the reaction no longer waits, but
    // the hull still waits for its ore.
    order.stock = Some(Stock {
        units: BTreeMap::from([(GAS, 4)]),
        seen: BTreeMap::from([(ARIA, NOW - 60)]),
        jobs_seen: BTreeMap::new(),
    });
    let stocked = run(&order);
    assert_eq!(jobs_for(&stocked, POLYMER)[0].start, NOW);
    assert_eq!(stocked.from_stock, BTreeMap::from([(GAS, 4)]));
    assert_eq!(stocked.purchases, vec![(ORE, 10)]);
    let hull = jobs_for(&stocked, HULL)[0];
    assert_eq!(hull.start, NOW + 4 * HOUR);
    assert!(matches!(
        hull.wait,
        Wait::Material {
            type_id: ORE,
            source: Supply::Purchase,
            ..
        }
    ));
}

/// A running reaction that will deliver five polymers.
fn polymer_run(end: i64) -> LiveJob {
    LiveJob {
        blueprint_type_id: POLYMER_BP,
        product_type_id: Some(POLYMER),
        ..live(ARIA, 11, 3, end)
    }
}

#[test]
fn production_deadline_live_job_completion_is_not_counted_twice() {
    let aria = pilot(ARIA, &[(MASS_REACTIONS, 1), (REACTIONS, 3)]);
    let mut order = problem(
        &[(HULL, 4)],
        vec![aria],
        vec![original(1, HULL_BP, ARIA), original(3, POLYMER_BP, ARIA)],
    );
    let polymer_runs = |schedule: &Schedule| -> i64 {
        jobs_for(schedule, POLYMER).iter().map(|job| job.runs).sum()
    };
    // Four hulls need eight polymers: two runs from nothing.
    assert_eq!(polymer_runs(&run(&order)), 2);

    // A reaction already running will deliver five in half an
    // hour. One more run covers the rest, and the hull waits for
    // whichever comes last.
    let end = NOW + HOUR / 2;
    order.live.push(polymer_run(end));
    order.stock = Some(Stock {
        units: BTreeMap::new(),
        seen: BTreeMap::from([(ARIA, NOW - 600)]),
        jobs_seen: BTreeMap::from([(ARIA, NOW - 300)]),
    });
    let running = run(&order);
    assert_eq!(polymer_runs(&running), 1);
    assert_eq!(running.from_running, BTreeMap::from([(POLYMER, 5)]));
    assert_eq!(running.output_withheld, 0);
    assert!(running.finish.is_some());

    // The job is delivered and the stock is read again: the five
    // polymers are now in stock. The job list is older than that
    // stock and still shows the job. Its output is withheld, not
    // added to the five already counted.
    let later = end + 600;
    let mut delivered = order.clone();
    delivered.now = later;
    delivered.stock = Some(Stock {
        units: BTreeMap::from([(POLYMER, 5)]),
        seen: BTreeMap::from([(ARIA, later - 60)]),
        jobs_seen: BTreeMap::from([(ARIA, NOW - 300)]),
    });
    let schedule = run(&delivered);
    assert_eq!(schedule.output_withheld, 1);
    assert_eq!(schedule.from_running, BTreeMap::new());
    assert_eq!(schedule.from_stock, BTreeMap::from([(POLYMER, 5)]));
    assert_eq!(polymer_runs(&schedule), 1);

    // Once the job list is refreshed the job is gone, and the
    // answer is the same.
    let mut refreshed = delivered.clone();
    refreshed.live.clear();
    let again = run(&refreshed);
    assert_eq!(again.output_withheld, 0);
    assert_eq!(polymer_runs(&again), 1);
    assert_eq!(again.purchases, schedule.purchases);

    // A job that finished but was read undelivered after the stock
    // is not in that stock, so its output does count.
    let mut waiting = delivered.clone();
    waiting.stock = Some(Stock {
        units: BTreeMap::new(),
        seen: BTreeMap::from([(ARIA, later - 60)]),
        jobs_seen: BTreeMap::from([(ARIA, later - 30)]),
    });
    let schedule = run(&waiting);
    assert_eq!(schedule.output_withheld, 0);
    assert_eq!(schedule.from_running, BTreeMap::from([(POLYMER, 5)]));
    assert_eq!(schedule.deliver_first, BTreeMap::from([(ARIA, 1)]));

    // Without the stock option nothing on hand is counted at all.
    let mut scratch = order.clone();
    scratch.stock = None;
    assert_eq!(polymer_runs(&run(&scratch)), 2);
}

#[test]
fn production_deadline_buying_a_late_intermediate_is_compared_with_waiting() {
    let aria = pilot(ARIA, &[(REACTIONS, 3)]);
    let mut order = problem(
        &[(HULL, 1)],
        vec![aria.clone()],
        vec![original(1, HULL_BP, ARIA), original(3, POLYMER_BP, ARIA)],
    );
    order.purchase_lead = HOUR / 2;
    let schedule = run(&order);
    // Waiting: half an hour for gas, two hours of reaction, one of
    // manufacturing.
    assert_eq!(schedule.finish, Some(NOW + 3 * HOUR + HOUR / 2));
    // Buying the two polymers instead: half an hour, then the hull.
    assert_eq!(
        schedule.alternatives,
        vec![Alternative {
            buy: POLYMER,
            quantity: 2,
            finish: Some(NOW + HOUR + HOUR / 2),
            saved: Some(2 * HOUR),
            bought: vec![(POLYMER, 2)],
            waited: vec![(GAS, 4)],
        }]
    );
    // The ordered product itself is never offered as a purchase.
    assert!(schedule.alternatives.iter().all(|a| a.buy != HULL));

    // Applying the alternative is the same schedule it promised.
    let mut bought = order.clone();
    bought.buy.insert(POLYMER);
    let applied = run(&bought);
    assert_eq!(applied.finish, schedule.alternatives[0].finish);
    assert_eq!(applied.purchases, vec![(ORE, 10), (POLYMER, 2)]);
    assert!(applied.alternatives.is_empty());

    // With no polymer blueprint the stage is blocked, the hull is
    // blocked behind it, and no finish time is given. Buying the
    // polymer is offered as the way through.
    let mut blocked = order.clone();
    blocked.blueprints.truncate(1);
    let schedule = run(&blocked);
    assert_eq!(schedule.finish, None);
    assert_eq!(
        schedule.blocked,
        vec![
            Blocked {
                product: HULL,
                runs: 1,
                reason: Block::Upstream { product: POLYMER }
            },
            Blocked {
                product: POLYMER,
                runs: 1,
                reason: Block::NoBlueprint
            },
        ]
    );
    assert!(schedule.jobs.is_empty());
    assert_eq!(schedule.critical, None);
    assert_eq!(schedule.alternatives.len(), 1);
    assert_eq!(schedule.alternatives[0].buy, POLYMER);
    assert_eq!(schedule.alternatives[0].finish, Some(NOW + HOUR + HOUR / 2));
    assert_eq!(schedule.alternatives[0].saved, None);
}

#[test]
fn production_deadline_missing_inputs_block_instead_of_inventing_a_finish() {
    let aria = pilot(ARIA, &[]);
    // No pilots at all, or a blueprint whose owner is not in the
    // order: nothing can be placed.
    let nobody = problem(&[(PART, 1)], Vec::new(), vec![original(1, PART_BP, ARIA)]);
    assert_eq!(run(&nobody).blocked[0].reason, Block::NoBlueprint);
    assert_eq!(run(&nobody).finish, None);
    // A blueprint with no bundled job time has no duration.
    let untimed = IndustryRef::from_json(
        r#"{"materials":[{"typeId":1004,"activityId":1,"materialTypeId":34,"quantity":1}],
            "products":[{"typeId":1004,"activityId":1,"productTypeId":3004,"quantity":1}]}"#,
    )
    .expect("fixture loads");
    let order = problem(&[(PART, 1)], vec![aria], vec![original(1, PART_BP, ARIA)]);
    let schedule = solve(&untimed, &order);
    assert_eq!(schedule.blocked[0].reason, Block::NoJobTime);
    assert_eq!(schedule.finish, None);
    // An ordered product nothing makes is bought only when the
    // pilot chose to buy it, and is then ready when it arrives.
    let mut raw = problem(&[(ORE, 100)], Vec::new(), Vec::new());
    raw.purchase_lead = HOUR;
    raw.buy.insert(ORE);
    let schedule = run(&raw);
    assert_eq!(schedule.purchases, vec![(ORE, 100)]);
    assert_eq!(schedule.finish, Some(NOW + HOUR));
    assert_eq!(
        schedule.critical.as_ref().map(|path| path.control),
        Some(Control::Purchase {
            type_id: ORE,
            at: NOW + HOUR
        })
    );
    // An invalid line blocks the order; an empty order is empty.
    let invalid = problem(&[(PART, 0)], Vec::new(), Vec::new());
    assert_eq!(run(&invalid).blocked[0].reason, Block::Quantity);
    let empty = run(&problem(&[], Vec::new(), Vec::new()));
    assert_eq!((empty.finish, empty.lines.len()), (None, 0));
}

#[test]
fn production_deadline_efficiency_and_job_length_limits_apply_per_job() {
    // Material efficiency 10 on ten ore per run: nine per run, so
    // 18 for a two-run job. Time efficiency 20 and a 25% facility
    // bonus take the hour to 36 minutes a run.
    let mut order = problem(
        &[(HULL, 2)],
        vec![pilot(ARIA, &[])],
        vec![Blueprint {
            me: 10,
            te: 20,
            ..original(1, HULL_BP, ARIA)
        }],
    );
    order.buy.insert(POLYMER);
    order.time_bonus = Some(0.25);
    let schedule = run(&order);
    assert_eq!(schedule.jobs[0].materials, vec![(POLYMER, 4), (ORE, 18)]);
    assert_eq!(schedule.finish, Some(NOW + 2 * 36 * 60));

    // 800 one-hour runs on one original is more than thirty days,
    // so it is cut into consecutive jobs on that original.
    let long = problem(
        &[(PART, 800)],
        vec![pilot(ARIA, &[])],
        vec![original(1, PART_BP, ARIA)],
    );
    let schedule = run(&long);
    let runs: Vec<i64> = schedule.jobs.iter().map(|job| job.runs).collect();
    assert_eq!(runs, vec![720, 80]);
    assert_eq!(schedule.jobs[1].start, schedule.jobs[0].finish);
    assert_eq!(schedule.finish, Some(NOW + 800 * HOUR));

    // Five free slots change nothing: the second job needs the same
    // physical original, so it still waits for the first.
    let wide = problem(
        &[(PART, 800)],
        vec![pilot(ARIA, &[(3387, 4)])],
        vec![original(1, PART_BP, ARIA)],
    );
    assert_eq!(wide.pilots[0].slots(SlotKind::Manufacturing), 5);
    let schedule = run(&wide);
    assert_eq!(schedule.jobs.len(), 2);
    assert_eq!(schedule.jobs[1].start, schedule.jobs[0].finish);
    assert_eq!(
        schedule.jobs[1].wait,
        Wait::Blueprint {
            by: Occupant::Job(0),
            until: schedule.jobs[0].finish
        }
    );
    assert_eq!(schedule.finish, Some(NOW + 800 * HOUR));
}

#[test]
fn production_deadline_a_product_inside_its_own_chain_is_built_once() {
    // A catalyst is made from a carrier, and the carrier from a
    // catalyst. The chain feeds one catalyst back into itself; that
    // unit is bought, and the ordered one is built.
    const CATALYST: i64 = 3005;
    const CARRIER: i64 = 3006;
    let order = problem(
        &[(CATALYST, 1)],
        vec![pilot(ARIA, &[])],
        vec![original(1, 1005, ARIA), original(2, 1006, ARIA)],
    );
    let schedule = run(&order);
    assert!(schedule.blocked.is_empty(), "{:?}", schedule.blocked);
    assert_eq!(schedule.purchases, vec![(CATALYST, 1)]);
    let products: Vec<i64> = schedule.jobs.iter().map(|job| job.product).collect();
    assert_eq!(products, vec![CARRIER, CATALYST]);
    assert_eq!(schedule.finish, Some(NOW + 2 * HOUR));
    assert_eq!(schedule.lines[0].source, Some(Supply::Job(1)));
}

/// A small deterministic generator, so the property test needs no
/// extra dependency and replays the same cases every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % sides) as i64
    }
}

fn random_problem(seed: u64) -> Problem {
    let mut dice = Dice(seed);
    let pilots: Vec<Pilot> = (0..1 + dice.roll(3))
        .map(|at| {
            pilot(
                100 + at,
                &[
                    (MASS_PRODUCTION, dice.roll(4)),
                    (MASS_REACTIONS, dice.roll(3)),
                    (REACTIONS, dice.roll(6)),
                ],
            )
        })
        .collect();
    let mut blueprints = Vec::new();
    for item in 0..dice.roll(9) {
        let owner = 100 + dice.roll(pilots.len() as u64);
        let type_id = [HULL_BP, RIG_BP, POLYMER_BP, PART_BP][dice.roll(4) as usize];
        let listed = Blueprint {
            item_id: 500 + item,
            type_id,
            owner,
            runs: (dice.roll(3) == 0).then(|| 1 + dice.roll(6)),
            me: dice.roll(11),
            te: dice.roll(11) * 2,
            seen: NOW - dice.roll(3) * HOUR,
            here: dice.roll(6) != 0,
        };
        blueprints.push(listed);
        // Now and then another pilot's list shows the same item.
        if dice.roll(6) == 0 {
            blueprints.push(Blueprint {
                owner: 100 + dice.roll(pilots.len() as u64),
                seen: NOW - dice.roll(3) * HOUR,
                ..listed
            });
        }
    }
    let mut live = Vec::new();
    for _ in 0..dice.roll(5) {
        let owner = 100 + dice.roll(pilots.len() as u64);
        let mut job = live_job(&mut dice, owner);
        if dice.roll(8) == 0 {
            job.state = LiveState::Paused;
        }
        live.push(job);
    }
    let orders: Vec<Order> = (0..1 + dice.roll(3))
        .map(|_| Order {
            product: [HULL, RIG, POLYMER, PART][dice.roll(4) as usize],
            quantity: 1 + dice.roll(12),
        })
        .collect();
    Problem {
        now: NOW,
        orders,
        buy: if dice.roll(5) == 0 {
            BTreeSet::from([POLYMER])
        } else {
            BTreeSet::new()
        },
        pilots,
        blueprints,
        live,
        stock: None,
        purchase_lead: dice.roll(4) * HOUR,
        // One case in eight states no facility bonus.
        time_bonus: [
            Some(0.0),
            Some(0.15),
            Some(MAX_TIME_BONUS),
            Some(0.0),
            Some(0.15),
            Some(0.3),
            Some(0.0),
            None,
        ][dice.roll(8) as usize],
        assume_transfer: dice.roll(4) == 0,
    }
}

fn live_job(dice: &mut Dice, owner: i64) -> LiveJob {
    live(
        owner,
        [1, 11, 3][dice.roll(3) as usize],
        500 + dice.roll(12),
        NOW - HOUR + dice.roll(6) * HOUR,
    )
}

#[test]
fn production_deadline_property_no_slot_or_blueprint_ever_holds_two_jobs_at_once() {
    let industry = industry();
    let mut placed = 0;
    let mut blocked = 0;
    for seed in 0..600 {
        let problem = random_problem(seed);
        let schedule = solve(&industry, &problem);
        // Identical inputs give the identical schedule.
        assert_eq!(schedule, solve(&industry, &problem), "seed {seed}");
        placed += schedule.jobs.len();
        blocked += usize::from(schedule.finish.is_none());
        // Nothing is scheduled without a stated facility bonus.
        if problem.time_bonus.is_none() {
            assert!(schedule.jobs.is_empty(), "seed {seed}");
        }

        for (at, job) in schedule.jobs.iter().enumerate() {
            assert!(job.start >= NOW && job.finish > job.start, "seed {seed}");
            // A physical blueprint two lists show belongs to the
            // later list, and to the lower pilot id on a tie.
            let copy = problem
                .blueprints
                .iter()
                .filter(|copy| copy.item_id == job.blueprint_item_id)
                .max_by_key(|copy| (copy.seen, std::cmp::Reverse(copy.owner)))
                .expect("job uses a known copy");
            // A job runs on its owner's copy, in a slot the owner has.
            assert_eq!(copy.owner, job.pilot, "seed {seed}");
            assert_eq!(copy.type_id, job.blueprint_type_id, "seed {seed}");
            // A blueprint somewhere else is used only as a what-if.
            assert!(copy.here || problem.assume_transfer, "seed {seed}");
            let owner = problem
                .pilots
                .iter()
                .find(|pilot| pilot.id == job.pilot)
                .expect("job uses a scheduled pilot");
            assert!(job.slot < owner.slots(job.kind), "seed {seed}");
            let needs = industry
                .job_skills(job.blueprint_type_id, job.activity_id)
                .expect("a scheduled job has known skill requirements");
            for &(skill, need) in needs {
                assert!(owner.level(skill) >= need, "seed {seed}");
            }
            for other in &schedule.jobs[at + 1..] {
                let overlap = job.start < other.finish && other.start < job.finish;
                // One job per (pilot, slot) at a time.
                if (job.pilot, job.kind, job.slot) == (other.pilot, other.kind, other.slot) {
                    assert!(!overlap, "seed {seed}: slot overlap");
                }
                // One job per physical blueprint at a time.
                if job.blueprint_item_id == other.blueprint_item_id {
                    assert!(!overlap, "seed {seed}: blueprint overlap");
                }
            }
            // Jobs already running hold their blueprint and count
            // against the slot cap for as long as they run.
            let running_at = |time: i64, same_kind: bool| -> usize {
                problem
                    .live
                    .iter()
                    .filter(|live| {
                        live.owner == job.pilot
                            && (!same_kind || SlotKind::of(live.activity_id) == Some(job.kind))
                            && live.until().is_none_or(|end| end > time)
                    })
                    .count()
            };
            let planned_at = schedule
                .jobs
                .iter()
                .filter(|other| {
                    (other.pilot, other.kind) == (job.pilot, job.kind)
                        && other.start <= job.start
                        && job.start < other.finish
                })
                .count();
            assert!(
                planned_at + running_at(job.start, true).min(owner.slots(job.kind))
                    <= owner.slots(job.kind),
                "seed {seed}: more jobs than slots"
            );
            for live in &problem.live {
                if live.blueprint_item_id == job.blueprint_item_id {
                    assert!(
                        live.until().is_some_and(|end| end <= job.start),
                        "seed {seed}: blueprint still in a running job"
                    );
                    // A limited-run copy in a job that is not yet
                    // delivered is never scheduled, even after the
                    // job's end time.
                    assert!(copy.runs.is_none(), "seed {seed}: copy not reconciled");
                }
            }
        }
        // A limited-run copy is never asked for more than it holds,
        // however many lists show it.
        for copy in &problem.blueprints {
            let used: i64 = schedule
                .jobs
                .iter()
                .filter(|job| job.blueprint_item_id == copy.item_id)
                .map(|job| job.runs)
                .sum();
            let owner = problem
                .blueprints
                .iter()
                .filter(|other| other.item_id == copy.item_id)
                .max_by_key(|other| (other.seen, std::cmp::Reverse(other.owner)))
                .expect("listed");
            assert!(owner.runs.is_none_or(|left| used <= left), "seed {seed}");
        }
        // Nothing is consumed before it exists: at every job start,
        // what has been used of each type is covered by purchases
        // that have arrived and jobs that have finished.
        for job in &schedule.jobs {
            for &(type_id, _) in &job.materials {
                let used: i64 = schedule
                    .jobs
                    .iter()
                    .filter(|other| other.start <= job.start)
                    .flat_map(|other| &other.materials)
                    .filter(|&&(other, _)| other == type_id)
                    .map(|&(_, units)| units)
                    .sum();
                let bought: i64 = schedule
                    .purchases
                    .iter()
                    .filter(|&&(other, _)| other == type_id && schedule.purchase_at <= job.start)
                    .map(|&(_, units)| units)
                    .sum();
                let made: i64 = schedule
                    .jobs
                    .iter()
                    .filter(|other| other.product == type_id && other.finish <= job.start)
                    .map(|other| other.output)
                    .sum();
                assert!(used <= bought + made, "seed {seed}: input used early");
            }
        }
        match schedule.finish {
            Some(finish) => {
                assert!(schedule.blocked.is_empty(), "seed {seed}");
                assert!(schedule
                    .lines
                    .iter()
                    .all(|line| line.ready.is_some_and(|at| at <= finish)));
                assert!(schedule.jobs.iter().all(|job| job.finish <= finish
                    || !problem.orders.iter().any(|o| o.product == job.product)));
                assert!(schedule.critical.is_some(), "seed {seed}");
            }
            None => {
                assert!(!schedule.blocked.is_empty(), "seed {seed}");
                assert_eq!(schedule.critical, None, "seed {seed}");
            }
        }
    }
    // The generator exercises both outcomes, not one of them.
    assert!(placed > 200, "placed {placed}");
    assert!((60..540).contains(&blocked), "blocked {blocked}");
}

#[test]
fn production_deadline_each_finished_job_is_judged_against_its_own_pilots_stock_read() {
    let aria = pilot(ARIA, &[(REACTIONS, 3)]);
    let marcus = pilot(MARCUS, &[]);
    let mut order = problem(
        &[(HULL, 4)],
        vec![aria, marcus],
        vec![original(1, HULL_BP, ARIA), original(3, POLYMER_BP, ARIA)],
    );
    let polymer_runs = |schedule: &Schedule| -> i64 {
        jobs_for(schedule, POLYMER).iter().map(|job| job.runs).sum()
    };
    // Aria's reaction ended and was delivered: her stock, read
    // after the end, already holds its five polymers. Her job list
    // is older and still shows the job. Marcus's stock was read
    // before the job ended and is empty.
    let end = NOW + HOUR / 2;
    let later = end + 600;
    order.now = later;
    order.live.push(polymer_run(end));
    order.stock = Some(Stock {
        units: BTreeMap::from([(POLYMER, 5)]),
        seen: BTreeMap::from([(ARIA, later - 60), (MARCUS, NOW - HOUR)]),
        jobs_seen: BTreeMap::from([(ARIA, NOW - 300), (MARCUS, later - 30)]),
    });
    // Measured against Marcus's older read the job would look
    // undelivered and its five polymers would be counted on top of
    // the five in Aria's stock. Eight are needed: five are on hand,
    // so one more run is, not none.
    let schedule = run(&order);
    assert_eq!(schedule.output_withheld, 1);
    assert_eq!(schedule.from_running, BTreeMap::new());
    assert_eq!(schedule.from_stock, BTreeMap::from([(POLYMER, 5)]));
    assert_eq!(polymer_runs(&schedule), 1);

    // The other way round: Marcus's job ended after his own stock
    // read, so it cannot be in it, however late Aria's read was.
    let mut his = order.clone();
    his.live[0].owner = MARCUS;
    his.stock = Some(Stock {
        units: BTreeMap::from([(POLYMER, 5)]),
        seen: BTreeMap::from([(ARIA, later - 60), (MARCUS, end - 600)]),
        jobs_seen: BTreeMap::from([(ARIA, later - 30), (MARCUS, NOW - 300)]),
    });
    let schedule = run(&his);
    assert_eq!(schedule.output_withheld, 0);
    assert_eq!(schedule.from_running, BTreeMap::from([(POLYMER, 3)]));
    assert_eq!(polymer_runs(&schedule), 0);

    // A pilot whose stock was never read contributes no output.
    let mut unread = his.clone();
    unread.stock = Some(Stock {
        units: BTreeMap::from([(POLYMER, 5)]),
        seen: BTreeMap::from([(ARIA, later - 60)]),
        jobs_seen: BTreeMap::from([(ARIA, later - 30), (MARCUS, later - 30)]),
    });
    let schedule = run(&unread);
    assert_eq!(schedule.output_withheld, 1);
    assert_eq!(polymer_runs(&schedule), 1);
}

#[test]
fn production_deadline_a_blueprint_two_pilots_both_list_is_scheduled_once() {
    let pilots = vec![pilot(ARIA, &[]), pilot(MARCUS, &[])];
    // A one-run copy changed hands between the two reads: Aria's
    // older list and Marcus's newer list both show item 9.
    let passed = vec![
        Blueprint {
            seen: NOW - HOUR,
            ..copy(9, PART_BP, ARIA, 1)
        },
        Blueprint {
            seen: NOW - 60,
            ..copy(9, PART_BP, MARCUS, 1)
        },
    ];
    // Two parts need two runs. One physical copy holds one.
    let two = run(&problem(&[(PART, 2)], pilots.clone(), passed.clone()));
    assert_eq!(two.relisted, 1);
    assert!(two.jobs.is_empty());
    assert_eq!(two.finish, None);
    assert_eq!(two.blocked[0].reason, Block::RunsShort { have: 1, need: 2 });
    // One part is one run, by the pilot whose list is the later one.
    let one = run(&problem(&[(PART, 1)], pilots.clone(), passed.clone()));
    assert_eq!(one.jobs.len(), 1);
    assert_eq!((one.jobs[0].pilot, one.jobs[0].runs), (MARCUS, 1));
    // The order of the lists does not matter.
    let mut reversed = passed.clone();
    reversed.reverse();
    assert_eq!(run(&problem(&[(PART, 1)], pilots.clone(), reversed)), one);
    // Two lists read at the same moment: the lower pilot id.
    let tie: Vec<Blueprint> = passed
        .iter()
        .map(|listed| Blueprint {
            seen: NOW,
            ..*listed
        })
        .collect();
    let tied = run(&problem(&[(PART, 1)], pilots.clone(), tie));
    assert_eq!(tied.jobs[0].pilot, ARIA);

    // An original two lists both show is still one blueprint: two
    // runs go one after the other, not side by side on two pilots.
    let shared = vec![
        Blueprint {
            seen: NOW - HOUR,
            ..original(4, PART_BP, ARIA)
        },
        original(4, PART_BP, MARCUS),
    ];
    let schedule = run(&problem(&[(PART, 2)], pilots, shared));
    assert_eq!(schedule.relisted, 1);
    assert_eq!(schedule.jobs.len(), 1);
    assert_eq!((schedule.jobs[0].pilot, schedule.jobs[0].runs), (MARCUS, 2));
    assert_eq!(schedule.finish, Some(NOW + 2 * HOUR));
}

#[test]
fn production_deadline_a_copy_in_an_undelivered_job_is_held_until_its_list_is_read_again() {
    let order = |job: LiveJob| {
        let mut order = problem(
            &[(PART, 1)],
            vec![pilot(ARIA, &[(MASS_PRODUCTION, 4)])],
            vec![copy(9, PART_BP, ARIA, 5)],
        );
        order.live.push(job);
        order
    };
    // An active job that has reached its end time. The copy listed
    // five runs, but how many it has left is not known until the
    // job is delivered and the list is read again.
    let ended = run(&order(live(ARIA, 1, 9, NOW - 60)));
    assert!(ended.jobs.is_empty());
    assert_eq!(ended.finish, None);
    assert_eq!(ended.copies_in_use, 1);
    assert_eq!(ended.blocked[0].reason, Block::NoBlueprint);

    // A finished job waiting for delivery that used the last run.
    let ready = run(&order(LiveJob {
        state: LiveState::Ready,
        runs: 5,
        ..live(ARIA, 1, 9, NOW - HOUR)
    }));
    assert!(ready.jobs.is_empty());
    assert_eq!(ready.finish, None);
    assert_eq!(ready.copies_in_use, 1);

    // A job still running: the copy does not come back at its end.
    let running = run(&order(live(ARIA, 1, 9, NOW + HOUR)));
    assert!(running.jobs.is_empty());
    assert_eq!(running.finish, None);
    assert_eq!(running.copies_in_use, 1);

    // An original in a finished job is the same blueprint as
    // before and is usable now.
    let mut original_done = order(live(ARIA, 1, 9, NOW - 60));
    original_done.blueprints = vec![original(9, PART_BP, ARIA)];
    let schedule = run(&original_done);
    assert_eq!(schedule.copies_in_use, 0);
    assert_eq!(schedule.finish, Some(NOW + HOUR));

    // A second copy that is in no job carries the order.
    let mut spare = order(live(ARIA, 1, 9, NOW - 60));
    spare.blueprints.push(copy(10, PART_BP, ARIA, 1));
    let schedule = run(&spare);
    assert_eq!(schedule.jobs.len(), 1);
    assert_eq!(schedule.jobs[0].blueprint_item_id, 10);
}

#[test]
fn production_deadline_a_product_with_no_recipe_is_not_bought_without_intent() {
    // Ordering something nothing makes is not a purchase order.
    let mut raw = problem(&[(ORE, 100)], Vec::new(), Vec::new());
    let schedule = run(&raw);
    assert_eq!(
        schedule.blocked,
        vec![Blocked {
            product: ORE,
            runs: 0,
            reason: Block::NoRecipe
        }]
    );
    assert!(schedule.purchases.is_empty() && schedule.jobs.is_empty());
    assert_eq!(schedule.finish, None);
    assert_eq!(schedule.verdict(Some(NOW + 100 * HOUR)), Verdict::Blocked);
    // Stock that covers the line needs no recipe and no purchase.
    raw.stock = Some(Stock {
        units: BTreeMap::from([(ORE, 100)]),
        ..Default::default()
    });
    let stocked = run(&raw);
    assert!(stocked.blocked.is_empty());
    assert_eq!(stocked.finish, Some(NOW));

    // A catalogue update removed the hull's recipe. The same order
    // that built it before is blocked, not finished with no jobs.
    let removed = IndustryRef::from_json(
        r#"{"materials":[{"typeId":1004,"activityId":1,"materialTypeId":34,"quantity":1}],
            "products":[{"typeId":1004,"activityId":1,"productTypeId":3004,"quantity":1}],
            "activities":[{"typeId":1004,"activityId":1,"time":3600}],
            "skills":[]}"#,
    )
    .expect("fixture loads");
    let mut hull = problem(
        &[(HULL, 1)],
        vec![pilot(ARIA, &[])],
        vec![original(1, HULL_BP, ARIA)],
    );
    let schedule = solve(&removed, &hull);
    assert_eq!(schedule.blocked[0].reason, Block::NoRecipe);
    assert!(schedule.jobs.is_empty() && schedule.purchases.is_empty());
    assert_eq!(schedule.verdict(None), Verdict::Blocked);
    // Choosing to buy it is the explicit way through.
    hull.buy.insert(HULL);
    hull.purchase_lead = HOUR;
    let bought = solve(&removed, &hull);
    assert_eq!(bought.purchases, vec![(HULL, 1)]);
    assert_eq!(bought.finish, Some(NOW + HOUR));

    // An intermediate two blueprints make has no one recipe. It
    // is not a raw material, so it is not silently bought either.
    let ambiguous = IndustryRef::from_json(
        r#"{"materials":[
              {"typeId":1001,"activityId":1,"materialTypeId":3003,"quantity":2},
              {"typeId":1003,"activityId":1,"materialTypeId":35,"quantity":4},
              {"typeId":1013,"activityId":1,"materialTypeId":35,"quantity":6}],
            "products":[
              {"typeId":1001,"activityId":1,"productTypeId":3001,"quantity":1},
              {"typeId":1003,"activityId":1,"productTypeId":3003,"quantity":5},
              {"typeId":1013,"activityId":1,"productTypeId":3003,"quantity":5}],
            "activities":[
              {"typeId":1001,"activityId":1,"time":3600},
              {"typeId":1003,"activityId":1,"time":3600},
              {"typeId":1013,"activityId":1,"time":3600}],
            "skills":[]}"#,
    )
    .expect("fixture loads");
    let mut order = problem(
        &[(HULL, 1)],
        vec![pilot(ARIA, &[])],
        vec![original(1, HULL_BP, ARIA), original(3, POLYMER_BP, ARIA)],
    );
    let schedule = solve(&ambiguous, &order);
    assert_eq!(
        schedule.blocked,
        vec![
            Blocked {
                product: HULL,
                runs: 1,
                reason: Block::Upstream { product: POLYMER }
            },
            Blocked {
                product: POLYMER,
                runs: 0,
                reason: Block::NoRecipe
            },
        ]
    );
    assert_eq!(schedule.finish, None);
    assert!(schedule.purchases.iter().all(|&(kind, _)| kind != POLYMER));
    // Buying it is offered, and is the pilot's choice to make.
    assert_eq!(schedule.alternatives.len(), 1);
    assert_eq!(schedule.alternatives[0].buy, POLYMER);
    order.buy.insert(POLYMER);
    let chosen = solve(&ambiguous, &order);
    assert!(chosen.blocked.is_empty());
    assert_eq!(chosen.purchases, vec![(POLYMER, 2)]);
    assert_eq!(chosen.finish, Some(NOW + HOUR));
}

#[test]
fn production_deadline_buying_is_compared_with_waiting_for_a_running_job() {
    // The two polymers the hull needs are inside a reaction that
    // delivers in ten hours.
    let mut order = problem(
        &[(HULL, 1)],
        vec![pilot(ARIA, &[(REACTIONS, 3)])],
        vec![original(1, HULL_BP, ARIA)],
    );
    order.purchase_lead = HOUR / 2;
    let end = NOW + 10 * HOUR;
    order.live.push(polymer_run(end));
    order.stock = Some(Stock {
        units: BTreeMap::new(),
        seen: BTreeMap::from([(ARIA, NOW - 600)]),
        jobs_seen: BTreeMap::from([(ARIA, NOW - 300)]),
    });
    let waiting = run(&order);
    assert_eq!(waiting.finish, Some(end + HOUR));
    assert_eq!(
        waiting.critical.as_ref().map(|path| path.control),
        Some(Control::Arrival {
            type_id: POLYMER,
            at: end
        })
    );
    assert_eq!(waiting.purchases, vec![(ORE, 10)]);
    // Buying the two polymers now is offered against that wait.
    assert_eq!(
        waiting.alternatives,
        vec![Alternative {
            buy: POLYMER,
            quantity: 2,
            finish: Some(NOW + HOUR / 2 + HOUR),
            saved: Some(end + HOUR - (NOW + HOUR / 2 + HOUR)),
            bought: vec![(POLYMER, 2)],
            waited: Vec::new(),
        }]
    );
    // Choosing it really does stop waiting: the arriving output is
    // not spent on the units that were bought.
    let mut bought = order.clone();
    bought.buy.insert(POLYMER);
    let schedule = run(&bought);
    assert_eq!(schedule.finish, waiting.alternatives[0].finish);
    assert_eq!(schedule.from_running, BTreeMap::new());
    assert_eq!(schedule.purchases, vec![(ORE, 10), (POLYMER, 2)]);
    assert_eq!(
        schedule.jobs[0].wait,
        Wait::Material {
            type_id: POLYMER,
            source: Supply::Purchase,
            at: NOW + HOUR / 2
        }
    );
}

#[test]
fn production_deadline_cost_lists_carry_each_plans_whole_purchase() {
    // Waiting buys 24 ore. Buying four parts buys 20 ore and the
    // parts. Ore differs, so both whole ore amounts are listed:
    // pricing only the four-ore difference would price it at the
    // cheapest asks, which the other 20 already use.
    assert_eq!(
        changed(&[(ORE, 20), (PART, 4)], &[(ORE, 24)]),
        (vec![(ORE, 20), (PART, 4)], vec![(ORE, 24)])
    );
    // A type both plans buy in the same amount costs the same in
    // both and is left out.
    assert_eq!(
        changed(&[(ORE, 10), (POLYMER, 2)], &[(GAS, 4), (ORE, 10)]),
        (vec![(POLYMER, 2)], vec![(GAS, 4)])
    );
    assert_eq!(changed(&[(ORE, 10)], &[(ORE, 10)]), (vec![], vec![]));
}

#[test]
fn production_deadline_the_exact_second_decides_a_deadline() {
    // A one-hour job started at 12:00:59 ends at 13:00:59. A
    // 13:00:00 deadline is missed by 59 seconds; starting the
    // schedule from 12:00:00 would have called it met.
    let noon = NOW;
    let mut order = problem(
        &[(PART, 1)],
        vec![pilot(ARIA, &[])],
        vec![original(1, PART_BP, ARIA)],
    );
    order.now = noon + 59;
    let schedule = run(&order);
    assert_eq!(schedule.jobs[0].start, noon + 59);
    assert_eq!(schedule.finish, Some(noon + HOUR + 59));
    assert_eq!(
        schedule.verdict(Some(noon + HOUR)),
        Verdict::Late { by: 59 }
    );
}

#[test]
fn production_deadline_blueprints_and_output_elsewhere_need_an_explicit_what_if() {
    let aria = pilot(ARIA, &[(REACTIONS, 3)]);
    // The only part blueprint is at another station.
    let mut away = problem(
        &[(PART, 1)],
        vec![aria.clone()],
        vec![Blueprint {
            here: false,
            ..original(1, PART_BP, ARIA)
        }],
    );
    let schedule = run(&away);
    assert_eq!(schedule.blocked[0].reason, Block::Elsewhere);
    assert_eq!((schedule.elsewhere, schedule.assumed_here), (1, 0));
    assert!(schedule.jobs.is_empty());
    assert_eq!(schedule.finish, None);
    // A second blueprint at the facility carries the order alone.
    let mut mixed = away.clone();
    mixed.pilots[0] = pilot(ARIA, &[(MASS_PRODUCTION, 1)]);
    mixed.orders[0].quantity = 2;
    mixed.blueprints.push(original(2, PART_BP, ARIA));
    let schedule = run(&mixed);
    assert_eq!(schedule.elsewhere, 1);
    assert_eq!(schedule.jobs.len(), 1);
    assert_eq!(schedule.jobs[0].blueprint_item_id, 2);
    assert_eq!(schedule.finish, Some(NOW + 2 * HOUR));
    // Only the explicit what-if uses it, and says how much it assumed.
    away.assume_transfer = true;
    let assumed = run(&away);
    assert_eq!((assumed.elsewhere, assumed.assumed_here), (0, 1));
    assert_eq!(assumed.finish, Some(NOW + HOUR));

    // A reaction running at another facility delivers there, not here.
    let mut order = problem(
        &[(HULL, 1)],
        vec![aria],
        vec![original(1, HULL_BP, ARIA), original(3, POLYMER_BP, ARIA)],
    );
    order.live.push(LiveJob {
        output_here: false,
        blueprint_item_id: 77,
        ..polymer_run(NOW + HOUR / 2)
    });
    order.stock = Some(Stock {
        units: BTreeMap::new(),
        seen: BTreeMap::from([(ARIA, NOW - 600)]),
        jobs_seen: BTreeMap::from([(ARIA, NOW - 300)]),
    });
    let schedule = run(&order);
    assert_eq!(schedule.output_elsewhere, 1);
    assert_eq!(schedule.from_running, BTreeMap::new());
    assert_eq!(jobs_for(&schedule, POLYMER).len(), 1);
    order.assume_transfer = true;
    let assumed = run(&order);
    assert_eq!((assumed.output_elsewhere, assumed.assumed_here), (0, 1));
    assert_eq!(assumed.from_running, BTreeMap::from([(POLYMER, 2)]));
    assert!(jobs_for(&assumed, POLYMER).is_empty());
}

#[test]
fn production_deadline_no_facility_bonus_or_unknown_skill_needs_block_every_stage() {
    let order = problem(
        &[(PART, 1)],
        vec![pilot(ARIA, &[])],
        vec![original(1, PART_BP, ARIA)],
    );
    // A bonus that was not stated, or is not one the game gives.
    for bonus in [
        None,
        Some(f64::NAN),
        Some(-0.01),
        Some(MAX_TIME_BONUS + 0.0001),
        Some(0.999_999),
        Some(1.0),
        Some(f64::INFINITY),
    ] {
        let mut unstated = order.clone();
        unstated.time_bonus = bonus;
        let schedule = run(&unstated);
        assert_eq!(schedule.blocked[0].reason, Block::Facility, "{bonus:?}");
        assert!(schedule.jobs.is_empty(), "{bonus:?}");
        assert_eq!(schedule.verdict(Some(NOW + 100 * HOUR)), Verdict::Blocked);
        // Buying the product does not answer the question.
        assert!(schedule.alternatives.is_empty(), "{bonus:?}");
    }
    let mut best = order.clone();
    best.time_bonus = Some(MAX_TIME_BONUS);
    assert_eq!(run(&best).finish, Some(NOW + 1_250));

    // A catalogue with no skill section cannot say what a job
    // needs. That is not the same as needing nothing.
    let recipe = r#""materials":[{"typeId":1004,"activityId":1,"materialTypeId":34,"quantity":1}],
        "products":[{"typeId":1004,"activityId":1,"productTypeId":3004,"quantity":1}],
        "activities":[{"typeId":1004,"activityId":1,"time":3600}]"#;
    let silent = IndustryRef::from_json(&format!("{{{recipe}}}")).expect("fixture loads");
    let schedule = solve(&silent, &order);
    assert_eq!(schedule.blocked[0].reason, Block::SkillsUnknown);
    assert_eq!(schedule.finish, None);
    assert_eq!(schedule.verdict(None), Verdict::Blocked);
    // Nor can one whose row for this blueprint is malformed.
    let broken = IndustryRef::from_json(&format!(
        r#"{{{recipe},"skills":[{{"typeId":1004,"activityId":1,"skillId":3380,"level":7}}]}}"#
    ))
    .expect("fixture loads");
    assert_eq!(
        solve(&broken, &order).blocked[0].reason,
        Block::SkillsUnknown
    );
    // A stated requirement is enforced, and an empty list passes.
    let gated = IndustryRef::from_json(&format!(
        r#"{{{recipe},"skills":[{{"typeId":1004,"activityId":1,"skillId":3380,"level":4}}]}}"#
    ))
    .expect("fixture loads");
    assert_eq!(
        solve(&gated, &order).blocked[0].reason,
        Block::SkillShort {
            pilot: ARIA,
            skill: 3380,
            need: 4,
            have: 0
        }
    );
    let mut trained = order.clone();
    trained.pilots[0] = pilot(ARIA, &[(3380, 4)]);
    assert_eq!(solve(&gated, &trained).finish, Some(NOW + HOUR));
    let open = IndustryRef::from_json(&format!(r#"{{{recipe},"skills":[]}}"#)).expect("loads");
    assert_eq!(solve(&open, &order).finish, Some(NOW + HOUR));
}

#[test]
fn production_deadline_synced_catalogue_skill_requirements_gate_a_job() {
    use crate::sde::catalogue::test_records;
    // A synced catalogue: the part needs Industry 4 here, which the
    // bundled file does not say.
    let conn = test_records(&[
        ("types", 1004, r#"{"typeID":1004}"#),
        ("types", 34, r#"{"typeID":34}"#),
        ("types", 3004, r#"{"typeID":3004}"#),
        ("types", 3380, r#"{"typeID":3380}"#),
        (
            "blueprints",
            1004,
            r#"{"blueprintTypeID":1004,"maxProductionLimit":300,"activities":{"manufacturing":{"time":3600,"materials":[{"typeID":34,"quantity":1}],"products":[{"typeID":3004,"quantity":1}],"skills":[{"typeID":3380,"level":4}]}}}"#,
        ),
    ]);
    let synced = IndustryRef::from_synced(&conn).expect("synced catalogue loads");
    let mut order = problem(
        &[(PART, 1)],
        vec![pilot(ARIA, &[(3380, 3)])],
        vec![original(1, PART_BP, ARIA)],
    );
    let schedule = solve(&synced, &order);
    assert_eq!(
        schedule.blocked[0].reason,
        Block::SkillShort {
            pilot: ARIA,
            skill: 3380,
            need: 4,
            have: 3
        }
    );
    assert_eq!(schedule.finish, None);
    order.pilots[0] = pilot(ARIA, &[(3380, 4)]);
    assert_eq!(solve(&synced, &order).finish, Some(NOW + HOUR));
}

#[test]
fn production_deadline_extreme_quantities_are_refused_without_being_expanded() {
    // Each of these would once have looped once per run or per job.
    let started = std::time::Instant::now();
    let pilots = vec![pilot(ARIA, &[(MASS_PRODUCTION, 5), (24625, 5)])];
    assert_eq!(pilots[0].slots(SlotKind::Manufacturing), 11);
    let originals: Vec<Blueprint> = (1..=11).map(|at| original(at, PART_BP, ARIA)).collect();
    for quantity in [1_000_000_000, i64::MAX / 4, i64::MAX] {
        let schedule = run(&problem(
            &[(PART, quantity)],
            pilots.clone(),
            originals.clone(),
        ));
        assert_eq!(schedule.blocked[0].reason, Block::Quantity, "{quantity}");
        assert!(schedule.jobs.is_empty(), "{quantity}");
        assert_eq!(schedule.finish, None, "{quantity}");
    }
    // The most a stage may hold is still scheduled in full: eleven
    // originals side by side, 23 thirty-day jobs on each.
    let most = 11 * 23 * 720;
    let schedule = run(&problem(&[(PART, most)], pilots.clone(), originals.clone()));
    assert!(schedule.blocked.is_empty(), "{:?}", schedule.blocked);
    assert_eq!(schedule.jobs.len(), 11 * 23);
    assert_eq!(schedule.jobs.iter().map(|job| job.runs).sum::<i64>(), most);
    assert_eq!(schedule.finish, Some(NOW + 23 * 720 * HOUR));
    // One more thirty-day job on each original is 264 jobs in the
    // stage: over the stage limit of 256, though under the limit of
    // 1,024 for a whole schedule. The stage is refused on its own
    // count, before any job is made.
    let over = most + 11 * 720;
    let schedule = run(&problem(&[(PART, over)], pilots.clone(), originals.clone()));
    assert_eq!(schedule.blocked[0].reason, Block::Quantity);
    assert!(schedule.jobs.is_empty());
    // Runs are shared out by arithmetic. Lanes of different speed
    // finish within one run of each other, and no run is lost.
    let mut mixed = originals[..3].to_vec();
    mixed[1].te = 20;
    mixed[2].te = 10;
    let schedule = run(&problem(&[(PART, 100_003)], pilots, mixed));
    assert_eq!(
        schedule.jobs.iter().map(|job| job.runs).sum::<i64>(),
        100_003
    );
    let ends: Vec<i64> = (1..=3)
        .map(|item| {
            schedule
                .jobs
                .iter()
                .filter(|job| job.blueprint_item_id == item)
                .map(|job| job.finish)
                .max()
                .expect("every original is used")
        })
        .collect();
    let spread = ends.iter().max().unwrap() - ends.iter().min().unwrap();
    assert!(spread <= HOUR, "{ends:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn production_deadline_a_single_run_longer_than_thirty_days_is_one_job() {
    // One run of this hull takes 125 days. A run cannot be split,
    // so it is one job longer than the thirty-day limit, which
    // only cuts jobs of several runs.
    const DAY: i64 = 86_400;
    let slow = IndustryRef::from_json(
        r#"{"materials":[{"typeId":1001,"activityId":1,"materialTypeId":34,"quantity":10}],
            "products":[{"typeId":1001,"activityId":1,"productTypeId":3001,"quantity":1}],
            "activities":[{"typeId":1001,"activityId":1,"time":10800000}],
            "skills":[]}"#,
    )
    .expect("fixture loads");
    let one = problem(
        &[(HULL, 1)],
        vec![pilot(ARIA, &[(MASS_PRODUCTION, 1)])],
        vec![original(1, HULL_BP, ARIA)],
    );
    let schedule = solve(&slow, &one);
    assert!(schedule.blocked.is_empty(), "{:?}", schedule.blocked);
    assert_eq!(schedule.jobs.len(), 1);
    assert_eq!(schedule.jobs[0].runs, 1);
    let length = schedule.jobs[0].finish - schedule.jobs[0].start;
    assert_eq!(length, 125 * DAY);
    assert!(length > MAX_JOB_SECS);
    assert_eq!(schedule.finish, Some(NOW + 125 * DAY));
    // Two runs are two such jobs, one after the other on the one
    // original, even with a second slot free.
    let mut two = one.clone();
    two.orders[0].quantity = 2;
    let schedule = solve(&slow, &two);
    let runs: Vec<i64> = schedule.jobs.iter().map(|job| job.runs).collect();
    assert_eq!(runs, vec![1, 1]);
    assert_eq!(schedule.jobs[1].start, schedule.jobs[0].finish);
    assert_eq!(schedule.finish, Some(NOW + 250 * DAY));
}
