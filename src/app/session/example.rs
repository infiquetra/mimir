//! A disposable, fictional session. No authentication, storage, or network.
use super::*;
use crate::{
    app::state::LoadState,
    esi::{
        endpoints::basket::Book,
        models::{CharacterSkills, RegionalOrder, Skill, SkillQueueItem},
    },
    pantry::{indexer::PantryItem, PantrySnapshot},
    storage::repositories::CharacterRow,
};

pub(super) const VALE: i64 = 1;
pub(super) const SOL: i64 = 2;

pub fn example(types: &FittingTypes, sde: &Sde, dogma: &DogmaCatalogue) -> Option<AppState> {
    let mut app = AppState::new(true);
    let now = app.now_utc();
    let station = HUBS[0].destination.station;
    let p = &mut app.session;
    p.paste = "[Rifter, Fictional]\nDamage Control II".into();
    p.import(types).ok()?;
    p.goal.budget = 20;
    p.goal.preparation = 12;
    p.goal.station = station;
    p.goal.ceiling = Some(100);
    let requirements = fit_requirements(
        sde,
        dogma,
        &p.goal.parts.keys().copied().collect::<Vec<_>>(),
    );
    let last = requirements.entries.last()?;
    if !requirements.gaps.is_empty() || !p.goal.parts.contains_key(&2048) {
        return None;
    }
    let mut stock = Vec::new();
    for (id, name) in [(VALE, "Vale"), (SOL, "Sol")] {
        app.characters.push(CharacterRow {
            character_id: id,
            name: name.into(),
            ..Default::default()
        });
        p.goal.pilots.insert(
            id,
            Choice {
                origin: Some(station),
                deferred: false,
            },
        );
        p.confirmed.insert(id);
        let skills = requirements
            .entries
            .iter()
            .map(|entry| {
                let level = entry.target_level - i32::from(id == VALE && entry == last);
                Skill {
                    skill_id: entry.skill_id,
                    active_skill_level: level,
                    trained_skill_level: level,
                    ..Default::default()
                }
            })
            .collect();
        let queue = if id == VALE {
            vec![SkillQueueItem {
                skill_id: last.skill_id,
                finished_level: last.target_level,
                start_date: Some(now.to_rfc3339()),
                finish_date: Some((now + chrono::Duration::hours(2)).to_rfc3339()),
                ..Default::default()
            }]
        } else {
            vec![]
        };
        p.queues.insert(
            id,
            Training {
                at: now.timestamp(),
                data: PilotSnapshot {
                    skills: Some(CharacterSkills {
                        skills,
                        ..Default::default()
                    }),
                    queue: Some(queue),
                    attributes: None,
                },
            },
        );
        for (&kind, &quantity) in &p.goal.parts {
            stock.push(PantryItem {
                character_id: id,
                item_id: id * 10000 + kind,
                type_id: kind,
                location_id: if id == SOL && kind == 2048 {
                    HUBS[1].destination.station
                } else {
                    station
                },
                location_type: "station".into(),
                location_flag: "Hangar".into(),
                quantity,
                ..Default::default()
            });
        }
    }
    let mut pantry = PantrySnapshot::new(stock, vec![]);
    pantry.observed = [(VALE, now.timestamp()), (SOL, now.timestamp())].into();
    app.pantry = LoadState::Ready(pantry);
    app.station_ledger = Some(vec![]);
    p.quotes = Some(Snapshot {
        destination: HUBS[0].destination,
        books: [(
            2048,
            Book {
                pages: 1,
                expected: 1,
                observed_at: now.timestamp(),
                expires_at: now.timestamp() + 300,
                orders: vec![RegionalOrder {
                    type_id: 2048,
                    location_id: station,
                    price: 65.0,
                    volume_total: 1,
                    volume_remain: 1,
                    min_volume: 1,
                    ..Default::default()
                }],
                ..Default::default()
            },
        )]
        .into(),
    });
    Some(app)
}
