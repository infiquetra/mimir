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
            {"typeId":1006,"activityId":1,"time":3600}]}"#,
    )
    .expect("fixture loads")
}

/// The polymer reaction needs Reactions 3; nothing else is gated.
fn required(blueprint: i64, _activity: i64) -> Vec<(i64, i64)> {
    if blueprint == POLYMER_BP {
        vec![(REACTIONS, 3)]
    } else {
        Vec::new()
    }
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
        time_bonus: 0.0,
    }
}

fn run(problem: &Problem) -> Schedule {
    solve(&industry(), problem, &required)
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
        seen: NOW - 60,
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
        seen: NOW - 600,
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
        seen: later - 60,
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
        seen: later - 60,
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
            added: vec![(POLYMER, 2)],
            removed: vec![(GAS, 4)],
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
    let schedule = solve(&untimed, &order, &required);
    assert_eq!(schedule.blocked[0].reason, Block::NoJobTime);
    assert_eq!(schedule.finish, None);
    // A product nothing makes is bought, and is ready when the
    // purchase arrives.
    let mut raw = problem(&[(ORE, 100)], Vec::new(), Vec::new());
    raw.purchase_lead = HOUR;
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
    order.time_bonus = 0.25;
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
        blueprints.push(Blueprint {
            item_id: 500 + item,
            type_id,
            owner,
            runs: (dice.roll(3) == 0).then(|| 1 + dice.roll(6)),
            me: dice.roll(11),
            te: dice.roll(11) * 2,
        });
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
        time_bonus: [0.0, 0.15][dice.roll(2) as usize],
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
    for seed in 0..400 {
        let problem = random_problem(seed);
        let schedule = solve(&industry, &problem, &required);
        // Identical inputs give the identical schedule.
        assert_eq!(
            schedule,
            solve(&industry, &problem, &required),
            "seed {seed}"
        );
        placed += schedule.jobs.len();
        blocked += usize::from(schedule.finish.is_none());

        for (at, job) in schedule.jobs.iter().enumerate() {
            assert!(job.start >= NOW && job.finish > job.start, "seed {seed}");
            let copy = problem
                .blueprints
                .iter()
                .find(|copy| copy.item_id == job.blueprint_item_id)
                .expect("job uses a known copy");
            // A job runs on its owner's copy, in a slot the owner has.
            assert_eq!(copy.owner, job.pilot, "seed {seed}");
            assert_eq!(copy.type_id, job.blueprint_type_id, "seed {seed}");
            let owner = problem
                .pilots
                .iter()
                .find(|pilot| pilot.id == job.pilot)
                .expect("job uses a scheduled pilot");
            assert!(job.slot < owner.slots(job.kind), "seed {seed}");
            for (skill, need) in required(job.blueprint_type_id, job.activity_id) {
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
                }
            }
        }
        // A limited-run copy is never asked for more than it holds.
        for copy in &problem.blueprints {
            let used: i64 = schedule
                .jobs
                .iter()
                .filter(|job| job.blueprint_item_id == copy.item_id)
                .map(|job| job.runs)
                .sum();
            assert!(copy.runs.is_none_or(|left| used <= left), "seed {seed}");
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
    assert!((40..360).contains(&blocked), "blocked {blocked}");
}
