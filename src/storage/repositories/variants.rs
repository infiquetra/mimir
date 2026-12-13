//! The source fit and the pilot snapshot travel together in one SQLite row.
//! No operation in this repository touches the EVE fittings cache.
use crate::{
    error::{AppError, AppResult},
    fitting::variants::Variant,
};
use rusqlite::{params, Connection};

fn missing() -> AppError {
    AppError::Message("Local variant unavailable for this pilot".into())
}

pub fn list(db: &Connection, pilot: i64) -> AppResult<Vec<(i64, String)>> {
    let mut query=db.prepare("SELECT variant_id,name FROM local_fit_variants WHERE character_id=? ORDER BY variant_id DESC")?;
    let rows = query.query_map([pilot], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn open(db: &Connection, pilot: i64, id: i64) -> AppResult<Variant> {
    let data: String = db.query_row(
        "SELECT payload FROM local_fit_variants WHERE character_id=? AND variant_id=?",
        [pilot, id],
        |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&data)?)
}

pub fn save(db: &Connection, pilot: i64, id: Option<i64>, variant: &Variant) -> AppResult<i64> {
    let name = variant.name.trim();
    if name.is_empty() || name.chars().count() > 90 || name.chars().any(char::is_control) {
        return Err(AppError::Message("Choose a short variant name".into()));
    }
    let data = serde_json::to_string(variant)?;
    let saved = if let Some(id) = id {
        if db.execute(
            "UPDATE local_fit_variants SET name=?,payload=? WHERE character_id=? AND variant_id=?",
            params![name, data, pilot, id],
        )? != 1
        {
            return Err(missing());
        }
        id
    } else {
        db.execute(
            "INSERT INTO local_fit_variants(character_id,name,payload) VALUES(?,?,?)",
            params![pilot, name, data],
        )?;
        db.last_insert_rowid()
    };
    tracing::debug!("[FITTING] saved local variant");
    Ok(saved)
}

pub fn delete(db: &Connection, pilot: i64, id: i64) -> AppResult<()> {
    if db.execute(
        "DELETE FROM local_fit_variants WHERE character_id=? AND variant_id=?",
        [pilot, id],
    )? != 1
    {
        return Err(missing());
    }
    tracing::debug!("[FITTING] deleted local variant");
    Ok(())
}
