//! Character-scoped inputs. Publishing runs inside the reference transaction.
//! A failed download or commit cannot separate the visible report from its rules.
use super::*;
use crate::error::{AppError, AppResult};
use crate::sde::{read_snapshot, reference::ReferenceData, LocalSdeSnapshot};
use crate::storage::{db, repositories};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

fn unavailable() -> AppError {
    AppError::Message("[SDE] saved plan inputs unavailable".into())
}

impl Catalogue {
    pub(super) fn embedded() -> AppResult<Self> {
        Ok(Self {
            revision: Revision::embedded(),
            names: HashMap::new(),
            fittings: FittingTypes::shared_bundled().ok_or_else(unavailable)?,
            dogma: crate::fitting::dogma_catalogue::shared_bundled_dogma(),
            industry: IndustryRef::shared_bundled(),
        })
    }

    fn installed(conn: &Connection, snapshot: &LocalSdeSnapshot) -> AppResult<Self> {
        if snapshot.release.is_empty() {
            return Self::embedded();
        }
        let mut stmt = conn.prepare("SELECT type_id,name FROM sde_types")?;
        let names = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let dogma = DogmaCatalogue::from_synced(conn)?;
        Ok(Self {
            revision: Revision {
                source: snapshot.source.clone(),
                ..Revision::official(snapshot.release.clone(), snapshot.build_number)
            },
            fittings: Arc::new(FittingTypes::for_impact(&dogma, &names)),
            names,
            dogma: Some(Arc::new(dogma)),
            industry: Some(Arc::new(IndustryRef::from_synced(conn)?)),
        })
    }
}

fn history(conn: &Connection, id: i64) -> AppResult<Option<History>> {
    let body: Option<String> = conn
        .query_row(
            "SELECT baseline FROM saved_plan_impact WHERE character_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(body.map(|s| serde_json::from_str(&s)).transpose()?)
}

pub(crate) fn load_report(conn: &Connection, id: i64) -> AppResult<Option<Report>> {
    let body: Option<String> = conn
        .query_row(
            "SELECT report FROM saved_plan_impact WHERE character_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(body.map(|s| serde_json::from_str(&s)).transpose()?)
}

fn store(conn: &Connection, id: i64, history: &History, rotate: bool) -> AppResult<()> {
    conn.execute(
        "INSERT INTO saved_plan_impact(character_id,baseline,report) VALUES(?1,?2,?3)
        ON CONFLICT(character_id) DO UPDATE SET
        previous=CASE WHEN ?4 THEN baseline ELSE previous END,
        baseline=excluded.baseline,report=excluded.report",
        (
            id,
            serde_json::to_string(history)?,
            history.report.json(),
            rotate,
        ),
    )?;
    Ok(())
}

fn unverified(history: &History, build: i64) -> Report {
    let mut revision = Revision::embedded();
    revision.release = "Custom mirror".into();
    revision.build_number = build;
    let mut report = history.report.clone();
    report.previous = Some(report.revision);
    report.revision = revision;
    report.replay = Replay::Unverified;
    report.rerun = 0;
    for (p, entry) in report.plans.iter_mut().zip(&history.entries) {
        p.status = Status::Unverified;
        p.reason = Some("Mirror omits Dogma and blueprints".into());
        p.values = entry
            .evaluation
            .metrics
            .values()
            .map(|v| ValueChange {
                label: v.label.clone(),
                before: Some(v.value.clone()),
                after: None,
                unit: v.unit.clone(),
            })
            .collect();
    }
    report
}

pub(crate) fn publish(
    conn: &Connection,
    old: &LocalSdeSnapshot,
    data: &ReferenceData,
    release: Option<&str>,
    build: i64,
    source: &str,
    index: Option<&[&str]>,
) -> AppResult<()> {
    let ids = conn
        .prepare("SELECT character_id FROM saved_plan_impact")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    if ids.is_empty() {
        return Ok(());
    }
    let Some(release) = release else {
        for id in ids {
            let history = history(conn, id)?.ok_or_else(unavailable)?;
            conn.execute(
                "UPDATE saved_plan_impact SET report=?1 WHERE character_id=?2",
                (unverified(&history, build).json(), id),
            )?;
        }
        return Ok(());
    };
    let data = Catalogue {
        revision: Revision {
            source: source.to_owned(),
            ..Revision::official(release.to_owned(), build)
        },
        names: data.items.clone(),
        dogma: data.dogma.clone(),
        industry: data.industry.clone(),
        fittings: data.fittings.clone(),
    };
    let changes = match index {
        Some(tables) if source == old.source => snapshot::change_set(
            conn,
            &tables.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            true,
        )?,
        _ => None,
    };
    for id in ids {
        let before = history(conn, id)?.ok_or_else(unavailable)?;
        let index = changes
            .as_ref()
            .filter(|_| before.report.revision.release == old.release);
        let after = before.compare(&data, index);
        store(
            conn,
            id,
            &after,
            after.report.revision != before.report.revision,
        )?;
    }
    Ok(())
}

/// Merge changed saved inputs without discarding an existing patch report
/// when a normal fitting refresh returns the identical plans.
pub(crate) fn refresh(
    conn: &mut Connection,
    id: i64,
    fits: Option<Vec<CharacterFitting>>,
    build: Option<Production>,
) -> AppResult<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let old = history(&tx, id)?;
    let mut plans: Vec<_> = old
        .iter()
        .flat_map(|h| h.entries.iter())
        .map(|e| e.plan.clone())
        .collect();
    if let Some(fits) = fits {
        plans.retain(|p| !matches!(p, Plan::Fit(_)));
        for mut fit in fits {
            fit.description = None;
            fit.items.sort_by(|a, b| {
                (&a.flag, a.type_id, a.quantity).cmp(&(&b.flag, b.type_id, b.quantity))
            });
            plans.push(Plan::Fit(fit));
        }
    }
    if let Some(build) = build {
        plans.retain(|p| !matches!(p,Plan::Build(b) if b.product_type_id==build.product_type_id));
        plans.push(Plan::Build(build));
    }
    plans.sort_by_key(|p| match p {
        Plan::Fit(f) => (0, f.fitting_id),
        Plan::Build(b) => (1, b.product_type_id),
        Plan::Invalid(_) => (2, 0),
    });
    let previous = old
        .iter()
        .flat_map(|h| h.entries.iter())
        .map(|e| &e.plan)
        .collect::<Vec<_>>();
    if serde_json::to_vec(&plans)? == serde_json::to_vec(&previous)? {
        return Ok(());
    }
    if plans.is_empty() {
        tx.execute("DELETE FROM saved_plan_impact WHERE character_id=?1", [id])?;
    } else {
        let current = read_snapshot(&tx)?;
        let data = Catalogue::installed(&tx, &current)?;
        let mut next = History::baseline(plans, &data);
        // Newly saved or edited plans have no prior result at this version.
        // Do not attribute an edit to a rule change on an existing plan.
        if let Some(before) = old
            .as_ref()
            .filter(|h| h.report.revision == next.report.revision)
        {
            let retained = before
                .entries
                .iter()
                .zip(&before.report.plans)
                .map(|(e, r)| Ok((serde_json::to_vec(&e.plan)?, (e, r))))
                .collect::<AppResult<HashMap<_, _>>>()?;
            for (e, r) in next.entries.iter_mut().zip(&mut next.report.plans) {
                if let Some((old, report)) = retained.get(&serde_json::to_vec(&e.plan)?) {
                    e.clone_from(old);
                    r.clone_from(report);
                }
            }
            next.report.previous.clone_from(&before.report.previous);
        }
        store(&tx, id, &next, false)?;
        if current.release.is_empty() && current.build_number > 0 {
            tx.execute(
                "UPDATE saved_plan_impact SET report=?1 WHERE character_id=?2",
                (unverified(&next, current.build_number).json(), id),
            )?;
        }
    }
    tx.commit()?;
    tracing::debug!("[SDE] saved rule inputs refreshed");
    Ok(())
}

pub(super) fn local(pair: Option<snapshot::Pair>) -> AppResult<Report> {
    let path = db::db_path();
    if !db::database_exists(&path)? {
        return Err(unavailable());
    }
    let conn = db::connect(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.unchecked_transaction()?;
    let id = repositories::active_character(&tx)?
        .ok_or_else(unavailable)?
        .character_id;
    if let Some(pair) = pair {
        let saved = history(&tx, id)?.ok_or_else(unavailable)?;
        if pair.before.is_some() || pair.after.revision.release == saved.report.revision.release {
            return Err(unavailable());
        }
        return Ok(saved.compare(&pair.after, None).report);
    }
    load_report(&tx, id)?.ok_or_else(unavailable)
}
