//! Construct all consumers of the same SQLite snapshot before making any
//! one catalogue visible. A legacy mirror only owns the three core tables.

use crate::error::AppResult;
use crate::fitting::dogma_catalogue::{shared_bundled_dogma, DogmaCatalogue};
use crate::names::{
    industry_ref::IndustryRef, planet_schematics::PlanetSchematicsRef, FittingTypes, Sde,
};
use rusqlite::Connection;
use std::{collections::HashMap, sync::Arc};

pub(crate) struct ReferenceData {
    /// Only a complete release can replace a previously published topology.
    pub universe: Option<Arc<crate::starmap::UniverseGraph>>,
    pub items: HashMap<i64, String>,
    pub locations: HashMap<i64, String>,
    pub skills: Sde,
    pub fittings: Arc<FittingTypes>,
    pub dogma: Option<Arc<DogmaCatalogue>>,
    pub industry: Option<Arc<IndustryRef>>,
    pub planets: Option<Arc<PlanetSchematicsRef>>,
}

impl ReferenceData {
    /// Called off the UI thread for offline recovery before the first network check.
    pub fn installed(conn: &Connection) -> AppResult<Self> {
        let tx = conn.unchecked_transaction()?;
        let official = super::http_sync::local_meta(&tx, "release")?.is_some();
        let names = |sql: &str| -> AppResult<HashMap<i64, String>> {
            let mut stmt = tx.prepare(sql)?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        let items = names("SELECT type_id,name FROM sde_types")?;
        let systems = names("SELECT system_id,name FROM sde_solar_systems")?;
        let mut data = Self::prepare(&tx, official, items, systems)?;
        data.universe = crate::starmap::UniverseGraph::installed(&tx)?;
        tx.commit()?;
        Ok(data)
    }

    pub fn prepare(
        conn: &Connection,
        official: bool,
        items: HashMap<i64, String>,
        systems: HashMap<i64, String>,
    ) -> AppResult<Self> {
        tracing::debug!("[SDE] preparing reference catalogues full={official}");
        let (derived, dogma, industry, planets) = if official {
            (
                super::derived::resolve(conn)?,
                Some(Arc::new(DogmaCatalogue::from_synced(conn)?)),
                Some(Arc::new(IndustryRef::from_synced(conn)?)),
                Some(Arc::new(PlanetSchematicsRef::from_synced(conn)?)),
            )
        } else {
            (
                super::derived::Derived {
                    locations: systems,
                    ..Default::default()
                },
                shared_bundled_dogma(),
                IndustryRef::shared_bundled(),
                PlanetSchematicsRef::shared_bundled(),
            )
        };
        let skills = Sde::with_names(&items)?;
        let fittings = Arc::new(FittingTypes::with_reference(
            &items,
            &derived.volumes,
            derived.packaged_volumes,
        )?);
        Ok(Self {
            universe: None,
            items,
            locations: derived.locations,
            skills,
            fittings,
            dogma,
            industry,
            planets,
        })
    }
}
