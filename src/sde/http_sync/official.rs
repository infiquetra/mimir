//! CCP release discovery and table-level deltas. Only the index may
//! redirect from latest to a dated release. Every subsequent URL is pinned.
use super::download::Redirect;
use super::download::{safe_link, Body, INDEX_LIMIT, RELEASE_LIMIT, TABLE_LIMIT};
use super::{error, FetchOutcome, FetchedBuild, LocalSdeSnapshot, SdeSync};
use crate::error::AppResult;
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const TABLES: &[(&str, &str)] = &[
    ("categories", "categoryID"),
    ("groups", "groupID"),
    ("types", "typeID"),
    ("mapSolarSystems", "solarSystemID"),
    ("mapStargates", "stargateID"),
    ("dogmaAttributes", "attributeID"),
    ("dogmaEffects", "effectID"),
    ("typeDogma", "typeID"),
    ("blueprints", "blueprintTypeID"),
    ("planetSchematics", "schematicID"),
    ("mapStars", "starID"),
    ("mapPlanets", "planetID"),
    ("mapMoons", "moonID"),
    ("mapAsteroidBelts", "asteroidBeltID"),
    ("npcCorporations", "corporationID"),
    ("stationOperations", "operationID"),
    ("npcStations", "stationID"),
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    release: String,
    build_number: i64,
    tables: BTreeMap<String, Table>,
}
#[derive(Deserialize)]
struct Table {
    version: String,
    jsonl: Link,
    record: Option<Record>,
}
#[derive(Deserialize)]
struct Link {
    url: String,
}
#[derive(Deserialize)]
struct Record {
    #[serde(rename = "urlTemplate")]
    url_template: String,
}

#[derive(Deserialize)]
struct ChangeSet {
    #[serde(rename = "comparedWith")]
    compared_with: String,
    tables: Vec<Change>,
}
#[derive(Deserialize)]
struct Change {
    table: String,
}
#[derive(Deserialize)]
struct SchemaChange {
    #[serde(rename = "afterBuildNumber")]
    after: i64,
    tables: Vec<Change>,
}

#[derive(Debug)]
pub(super) struct Release {
    pub id: String,
    pub has_change_index: bool,
    pub versions: BTreeMap<String, String>,
    pub files: BTreeMap<&'static str, Body>,
}

fn valid_release(id: &str) -> bool {
    id.len() == 16
        && id.is_ascii()
        && chrono::NaiveDateTime::parse_from_str(id, "%Y%m%dT%H%M%SZ").is_ok()
}

pub(super) fn release_path(latest: &Url, target: &Url) -> bool {
    let Some(parent) = latest.path().strip_suffix("latest/") else {
        return false;
    };
    target
        .path()
        .strip_prefix(parent)
        .and_then(|path| path.strip_suffix('/'))
        .is_some_and(valid_release)
}

fn pinned(root: &Url, link: &str) -> AppResult<Url> {
    let url = root.join(link).map_err(|_| error("invalid table link"))?;
    if url.origin() != root.origin()
        || !safe_link(&url)
        || !url.path().starts_with(root.path())
        || url.path() == root.path()
        || url.path().contains("/latest/")
    {
        return Err(error("untrusted or unpinned table link"));
    }
    Ok(url)
}

impl SdeSync {
    pub(super) async fn official(&self, snapshot: &LocalSdeSnapshot) -> AppResult<FetchOutcome> {
        let latest =
            Url::parse(&format!("{}/", self.base_url)).map_err(|_| error("invalid release URL"))?;
        let same_source = snapshot.source == self.source_key() && valid_release(&snapshot.release);
        let tag = if same_source {
            snapshot.etag.as_deref()
        } else {
            None
        };
        let response = self
            .download(
                latest.clone(),
                tag,
                INDEX_LIMIT,
                Redirect::Latest(&snapshot.release),
            )
            .await?;
        if response.status == StatusCode::NOT_MODIFIED
            && tag.is_some()
            && response
                .url
                .path()
                .ends_with(&format!("/{}/", snapshot.release))
        {
            return Ok(FetchOutcome::NotModified {
                build_number: snapshot.build_number,
            });
        }
        let url = response.url.clone();
        let etag = response.etag.clone();
        let index: Index =
            serde_json::from_str(&response.success("release index")?.text(INDEX_LIMIT)?)
                .map_err(|_| error("invalid release index"))?;
        if !valid_release(&index.release) || index.build_number <= 0 {
            return Err(error("invalid release identity"));
        }
        let root = latest
            .join(&format!("../{}/", index.release))
            .map_err(|_| error("invalid release path"))?;
        if url != root && url != latest {
            return Err(error("index did not match pinned release"));
        }
        let mut links = BTreeMap::new();
        let mut versions = BTreeMap::new();
        for name in TABLES
            .iter()
            .map(|&(key, _)| key)
            .chain(["_changes", "_schemaChangelog"])
        {
            let table = index
                .tables
                .get(name)
                .ok_or_else(|| error(&format!("release missing {name}")))?;
            if table.version.is_empty() || table.version.len() > 128 {
                return Err(error("invalid table version"));
            }
            links.insert(name, pinned(&root, &table.jsonl.url)?);
            if !name.starts_with('_') {
                versions.insert(name.to_owned(), table.version.clone());
            }
        }
        if same_source && index.release < snapshot.release {
            return Err(error("refusing older release"));
        }
        if same_source && index.release == snapshot.release {
            if snapshot.versions != versions || snapshot.build_number != index.build_number {
                return Err(error("immutable release changed unexpectedly"));
            }
            return Ok(FetchOutcome::NotModified {
                build_number: index.build_number,
            });
        }
        let changes = if same_source {
            let link = match &index.tables["_changes"].record {
                Some(record) if record.url_template.contains("{key}") => pinned(
                    &root,
                    &record
                        .url_template
                        .replace("{key}", &format!("tranquility@{}", snapshot.release)),
                )?,
                _ => links["_changes"].clone(),
            };
            self.delta(snapshot, link, links["_schemaChangelog"].clone(), &index)
                .await?
        } else {
            None
        };
        let mut files = BTreeMap::new();
        let mut remaining = RELEASE_LIMIT;
        for &(name, _) in TABLES {
            if changes.as_ref().is_some_and(|set| !set.contains(name))
                && snapshot.versions.get(name) == versions.get(name)
            {
                continue;
            }
            tracing::debug!("[SDE] fetching release table {name}");
            let file = self
                .download(
                    links[name].clone(),
                    None,
                    remaining.min(TABLE_LIMIT),
                    Redirect::Table(&index.tables[name].version),
                )
                .await
                .map_err(|e| error(&format!("{name} download failed: {e}")))?
                .success(name)?;
            remaining -= file.wire_bytes;
            files.insert(name, file);
        }
        tracing::info!(
            "[SDE] release fetched delta={} tables={}",
            changes.is_some(),
            files.len()
        );
        Ok(FetchOutcome::Ready(Box::new(FetchedBuild {
            build_number: index.build_number,
            etag,
            source: self.source_key(),
            official: Some(Release {
                id: index.release,
                has_change_index: changes.is_some(),
                versions,
                files,
            }),
            types: vec![],
            solar_systems: vec![],
            stargates: vec![],
        })))
    }

    async fn delta(
        &self,
        previous: &LocalSdeSnapshot,
        link: Url,
        schema: Url,
        index: &Index,
    ) -> AppResult<Option<BTreeSet<String>>> {
        const LIMIT: usize = 8 * 1024 * 1024;
        let reply = self
            .download(
                link,
                None,
                LIMIT,
                Redirect::Table(&index.tables["_changes"].version),
            )
            .await?;
        if reply.status == StatusCode::NOT_FOUND {
            tracing::debug!("[SDE] previous release expired, downloading full snapshot");
            return Ok(None);
        }
        let body = reply.success("_changes")?.text(LIMIT)?;
        let expected = format!("tranquility@{}", previous.release);
        let mut affected = None;
        for line in body.lines().filter(|l| !l.trim().is_empty()) {
            let row: ChangeSet =
                serde_json::from_str(line).map_err(|_| error("invalid _changes data"))?;
            if row.compared_with == expected {
                affected = Some(
                    row.tables
                        .into_iter()
                        .map(|c| c.table)
                        .collect::<BTreeSet<_>>(),
                );
            }
        }
        let Some(mut affected) = affected else {
            return Ok(None);
        };
        let reply = self
            .download(
                schema,
                None,
                LIMIT,
                Redirect::Table(&index.tables["_schemaChangelog"].version),
            )
            .await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        for line in reply
            .success("_schemaChangelog")?
            .text(LIMIT)?
            .lines()
            .filter(|l| !l.trim().is_empty())
        {
            let row: SchemaChange =
                serde_json::from_str(line).map_err(|_| error("invalid _schemaChangelog data"))?;
            if row.after >= previous.build_number {
                affected.extend(row.tables.into_iter().map(|change| change.table));
            }
        }
        Ok(Some(affected))
    }
}
