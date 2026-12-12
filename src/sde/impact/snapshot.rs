//! Portable snapshots contain the same CCP rows consumed by desktop sync.
//! Never attach, execute or migrate a user-supplied SQLite file.
use super::*;
use crate::error::{AppError, AppResult};
use rusqlite::Connection;
use serde_json::Value;

const INVALID: &str = "Invalid or incomplete rule snapshot";
const TABLES: &[(&str, &str)] = &[
    ("types", "typeID"),
    ("groups", "groupID"),
    ("categories", "categoryID"),
    ("typeDogma", "typeID"),
    ("dogmaAttributes", "attributeID"),
    ("dogmaEffects", "effectID"),
    ("blueprints", "blueprintTypeID"),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Source {
    release: String,
    build_number: i64,
    tables: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    previous: Option<Box<Source>>,
    #[serde(default)]
    changes: Option<Vec<String>>,
}

pub(super) fn valid_release(release: &str) -> bool {
    release.len() == 16
        && release.is_ascii()
        && chrono::NaiveDateTime::parse_from_str(release, "%Y%m%dT%H%M%SZ").is_ok()
}

fn invalid() -> AppError {
    AppError::Message(INVALID.into())
}

impl Source {
    fn load(self, conn: &Connection) -> AppResult<Catalogue> {
        if !valid_release(&self.release)
            || self.build_number <= 0
            || self.previous.is_some()
            || !self.tables.contains_key("types")
        {
            return Err(invalid());
        }
        let mut names = HashMap::new();
        let mut insert = conn.prepare("INSERT INTO sde_records VALUES(?1,?2,?3)")?;
        for (name, rows) in &self.tables {
            let (_, key) = TABLES
                .iter()
                .find(|(table, _)| table == name)
                .ok_or_else(invalid)?;
            if rows.is_empty() {
                return Err(invalid());
            }
            for row in rows {
                let id = row[*key]
                    .as_i64()
                    .filter(|id| (1..=i64::from(i32::MAX)).contains(id))
                    .ok_or_else(invalid)?;
                let body = serde_json::to_string(row)?;
                if body.len() > 256 * 1024 {
                    return Err(invalid());
                }
                if name == "dogmaEffects"
                    && row["name"].as_str().is_none_or(|s| label(s, "").is_empty())
                {
                    return Err(invalid());
                }
                if name == "types" {
                    let text = row["name"]["en"]
                        .as_str()
                        .or_else(|| row["name"].as_str())
                        .ok_or_else(invalid)?;
                    if label(text, "").is_empty() {
                        return Err(invalid());
                    }
                    names.insert(id, text.to_owned());
                }
                insert.execute((name, id, body))?;
            }
        }
        let dogma = TABLES[1..6]
            .iter()
            .all(|(name, _)| self.tables.contains_key(*name))
            .then(|| DogmaCatalogue::from_synced(conn))
            .transpose()?
            .map(Arc::new);
        let industry = self
            .tables
            .contains_key("blueprints")
            .then(|| IndustryRef::from_synced(conn))
            .transpose()?
            .map(Arc::new);
        let fittings = match dogma.as_deref() {
            Some(d) => Arc::new(FittingTypes::for_impact(d, &names)),
            None => FittingTypes::shared_bundled().ok_or_else(invalid)?,
        };
        let mut revision = Revision::official(self.release, self.build_number);
        if dogma.is_none() {
            revision.fitting = "Unverified".into();
        }
        if industry.is_none() {
            revision.industry = "Unverified".into();
        }
        Ok(Catalogue {
            revision,
            names,
            dogma,
            industry,
            fittings,
        })
    }
}

pub(super) struct Pair {
    pub before: Option<Catalogue>,
    pub after: Catalogue,
    pub changed: Option<BTreeSet<Dependency>>,
}

pub(super) fn read(text: &str) -> AppResult<Pair> {
    // Bound collection overhead as well as raw bytes before allocating the DOM.
    if text.len() > 32 * 1024 * 1024
        || text
            .bytes()
            .filter(|b| matches!(b, b'[' | b'{' | b','))
            .take(1_000_001)
            .count()
            > 1_000_000
    {
        return Err(invalid());
    }
    let mut src: Source = serde_json::from_str(text)?;
    let conn = crate::storage::db::open_in_memory()?;
    let changes = src.changes.take();
    let before = if let Some(prev) = src.previous.take() {
        if src.release <= prev.release || prev.changes.is_some() {
            return Err(invalid());
        }
        let data = prev.load(&conn)?;
        conn.execute_batch(
            "ALTER TABLE sde_records RENAME TO prior_records;
            CREATE TABLE sde_records(table_name TEXT,record_id INTEGER,data TEXT,
            PRIMARY KEY(table_name,record_id)) WITHOUT ROWID;",
        )?;
        Some(data)
    } else {
        None
    };
    let after = src.load(&conn)?;
    let changed = match (before.as_ref(), changes) {
        (Some(_), Some(tables)) if after.industry.is_some() && after.dogma.is_some() => {
            change_set(&conn, &tables, false)?
        }
        _ => None,
    };
    Ok(Pair {
        before,
        after,
        changed,
    })
}

/// Verify the index against both versions. Include old and new blueprint
/// outputs so a formerly raw item becoming buildable is also rechecked.
/// An absent, incomplete or overly broad index just costs a full replay.
pub(super) fn change_set(
    conn: &Connection,
    tables: &[String],
    staged: bool,
) -> AppResult<Option<BTreeSet<Dependency>>> {
    let (old, new) = if staged {
        ("main.sde_records", "temp.pending_sde")
    } else {
        ("prior_records", "sde_records")
    };
    let mut changes = BTreeSet::new();
    let sql = format!(
        "SELECT a.record_id,a.data,b.data FROM {old} a LEFT JOIN {new} b
        USING(table_name,record_id) WHERE a.table_name=?1 AND a.data IS NOT b.data
        UNION ALL SELECT b.record_id,NULL,b.data FROM {new} b LEFT JOIN {old} a
        USING(table_name,record_id) WHERE b.table_name=?1 AND a.record_id IS NULL"
    );
    let mut stmt = conn.prepare(&sql)?;
    for &(table, _) in TABLES {
        let declared = tables.iter().any(|s| s == table);
        // A staged delta only downloads whole replacements of changed
        // tables. All others are the very same rows in the temporary view.
        if staged && !declared {
            continue;
        }
        let mut rows = stmt.query([table])?;
        while let Some(row) = rows.next()? {
            if !declared || changes.len() > 50_000 {
                return Ok(None);
            }
            let id = row.get(0)?;
            match table {
                "types" | "typeDogma" => {
                    changes.insert(Dependency::Type(id));
                }
                "dogmaEffects" => {
                    changes.insert(Dependency::Effect(id));
                }
                "blueprints" => {
                    changes.insert(Dependency::Blueprint(id));
                    for col in [1, 2] {
                        if let Some(text) = row.get::<_, Option<String>>(col)? {
                            let bp: Value = serde_json::from_str(&text)?;
                            for activity in ["manufacturing", "reaction"] {
                                if let Some(products) =
                                    bp["activities"][activity]["products"].as_array()
                                {
                                    for product in products {
                                        changes.insert(Dependency::Type(
                                            product["typeID"].as_i64().ok_or_else(invalid)?,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                _ => return Ok(None),
            }
        }
    }
    Ok(Some(changes))
}

pub(super) fn inputs(files: Vec<(String, String)>, data: &Catalogue) -> Vec<Plan> {
    files
        .into_iter()
        .enumerate()
        .map(|(i, (ext, text))| {
            let plan = match ext.as_str() {
                "eft" | "dna" => fit::parse(&text, ext == "dna", &data.fittings).map(Plan::Fit),
                "json" => serde_json::from_str::<Production>(&text)
                    .ok()
                    .filter(|p| {
                        p.name.len() <= 192
                            && !p.name.chars().any(char::is_control)
                            && p.buy_type_ids.len() <= 5000
                            && p.buy_type_ids.iter().all(|&id| id > 0)
                    })
                    .map(Plan::Build),
                _ => None,
            };
            plan.unwrap_or_else(|| Plan::Invalid(format!("Input {}", i + 1)))
        })
        .collect()
}

/// Folder validation is independent of the live profile. Omitting the
/// folder explicitly selects the active character's offline saved inputs.
pub fn check_plans(
    files: Option<Vec<(String, String)>>,
    snapshot: Option<String>,
    json: bool,
) -> Result<(String, bool), &'static str> {
    let pair = snapshot
        .as_deref()
        .map(read)
        .transpose()
        .map_err(|_| INVALID)?;
    let report = if let Some(files) = files {
        if files.is_empty()
            || files.len() > 256
            || files.iter().any(|(_, s)| s.len() > 256 * 1024)
            || files.iter().map(|(_, s)| s.len()).sum::<usize>() > 16 * 1024 * 1024
        {
            return Err("Invalid plan batch");
        }
        let pair = match pair {
            Some(p) => p,
            None => Pair {
                before: None,
                after: Catalogue::embedded().map_err(|_| INVALID)?,
                changed: None,
            },
        };
        let first = pair.before.as_ref().unwrap_or(&pair.after);
        let baseline = History::baseline(inputs(files, first), first);
        if pair.before.is_some() {
            baseline.compare(&pair.after, pair.changed.as_ref()).report
        } else {
            baseline.report
        }
    } else {
        saved::local(pair).map_err(|_| "No readable saved plans for the active character")?
    };
    Ok((
        if json { report.json() } else { report.text() },
        report.verified(),
    ))
}
