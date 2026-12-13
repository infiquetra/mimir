//! Rusqlite open/migrate and per-OS app-data path resolution.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};

use super::{create_private_file, private_file_exists};
use crate::config::EveConfig;
use crate::error::AppResult;

pub const SCHEMA_SQL: &str = include_str!("schema.sql");
pub const SCHEMA_VERSION: i64 = 3;

pub fn app_data_dir() -> PathBuf {
    tracing::debug!("[DB] resolving app data dir");
    data_dir("vardis")
}

pub(crate) fn legacy_app_data_dir() -> PathBuf {
    data_dir("mimir")
}

fn data_dir(application: &str) -> PathBuf {
    if let Some(dirs) = directories::ProjectDirs::from("com", "infiquetra", application) {
        dirs.data_dir().to_path_buf()
    } else {
        tracing::warn!("[DB] no per-OS data dir available; falling back to working directory");
        PathBuf::from(".")
    }
}

/// Cache directory (portrait/icon image cache lives here, never the DB).
pub fn app_cache_dir() -> PathBuf {
    tracing::debug!("[DB] resolving app cache dir");
    if let Some(dirs) = directories::ProjectDirs::from("com", "infiquetra", "vardis") {
        dirs.cache_dir().to_path_buf()
    } else {
        app_data_dir()
    }
}

pub fn db_path() -> PathBuf {
    app_data_dir().join(EveConfig::DB_FILENAME)
}

pub fn open_for_mode(demo: bool) -> AppResult<Connection> {
    open_for_paths(demo, || {
        (
            db_path(),
            legacy_app_data_dir().join(EveConfig::LEGACY_DB_FILENAME),
        )
    })
}

fn open_for_paths(
    demo: bool,
    resolve_paths: impl FnOnce() -> (PathBuf, PathBuf),
) -> AppResult<Connection> {
    if demo {
        tracing::debug!("[DB] demo bypasses live profile lookup");
        return open_in_memory();
    }
    let (primary, legacy) = resolve_paths();
    if !database_exists(&primary)? && database_exists(&legacy)? {
        copy_legacy_database(&legacy, &primary)?;
    }
    open_db(&primary)
}

pub(crate) fn database_exists(path: &Path) -> io::Result<bool> {
    let exists = private_file_exists(path)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        if private_file_exists(Path::new(&sidecar))? && !exists {
            return Err(io::Error::other("SQLite sidecar without a database"));
        }
    }
    Ok(exists)
}

pub(crate) fn connect(path: &Path, mode: OpenFlags) -> rusqlite::Result<Connection> {
    // Resolve only the system temp aliases permitted by private_file_exists.
    #[cfg(target_os = "macos")]
    let path = if path.starts_with("/var") || path.starts_with("/tmp") {
        Path::new("/private").join(path.strip_prefix("/").unwrap())
    } else {
        path.to_path_buf()
    };
    Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NOFOLLOW)
}

/// SQLite's online backup reads a consistent snapshot including committed
/// WAL pages. A read-only source never runs our schema migrations or a
/// checkpoint. Publish the closed sibling without replacing another launch.
fn copy_legacy_database(legacy: &Path, primary: &Path) -> AppResult<()> {
    tracing::debug!("[DB] backing up legacy database for first live launch");
    let source = connect(legacy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source.busy_timeout(std::time::Duration::from_secs(5))?;
    let tmp = primary.with_file_name(format!(".vardis-{:032x}.tmp", rand::random::<u128>()));
    let file = create_private_file(&tmp)?;
    let result = (|| -> AppResult<()> {
        let mut copy = connect(&tmp, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        if Backup::new(&source, &mut copy)?.step(-1)? != StepResult::Done {
            return Err(io::Error::other("legacy database busy during backup").into());
        }
        // Finish any schema changes in the copy, with no WAL to publish.
        copy.pragma_update(None, "journal_mode", "DELETE")?;
        migrate(&copy)?;
        copy.close().map_err(|(_, error)| error)?;
        file.sync_all()?;
        match fs::hard_link(&tmp, primary) {
            Ok(()) => tracing::info!("[DB] legacy database copied to Vardis"),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                tracing::debug!("[DB] another launch published the database");
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    })();
    drop(file);
    if fs::remove_file(&tmp).is_err() {
        tracing::warn!("[DB] could not remove temporary database backup");
    }
    result
}

/// Path of the F1 plaintext token fallback file (created with mode 0600 by
/// the token store only when no OS keyring backend answers). The storage
/// layer itself never reads or writes token values.
pub fn token_fallback_path() -> PathBuf {
    app_data_dir().join(EveConfig::TOKEN_FILE_FILENAME)
}

/// Open (creating if needed) the database and run migrations.
pub fn open_db(path: &Path) -> AppResult<Connection> {
    tracing::info!("[DB] opening database at {}", path.display());
    if !database_exists(path)? {
        match create_private_file(path) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let conn = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    configure(&conn)?;
    migrate(&conn)?;
    tracing::debug!("[DB] database ready version={}", SCHEMA_VERSION);
    Ok(conn)
}

pub fn open_in_memory() -> AppResult<rusqlite::Connection> {
    tracing::debug!("[DB] opening in-memory database");
    let conn = rusqlite::Connection::open_in_memory()?;
    configure(&conn)?;
    migrate(&conn)?;
    Ok(conn)
}

fn configure(conn: &rusqlite::Connection) -> AppResult<()> {
    tracing::debug!("[DB] applying connection pragmas");
    // WAL lets the UI read while a refresh task writes; it is a no-op for
    // in-memory databases. busy_timeout avoids spurious "database is
    // locked" failures when refresh and render overlap.
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // SQLite ships with foreign-key enforcement OFF per connection;
    // character_assets relies on ON DELETE CASCADE from characters.
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(())
}

/// Current `user_version` recorded in the database file (0 when unset).
pub fn schema_version(conn: &rusqlite::Connection) -> AppResult<i64> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    tracing::debug!("[DB] schema_version read version={}", version);
    Ok(version)
}

fn pk_col_count(conn: &rusqlite::Connection, table: &str) -> AppResult<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE pk > 0",
        [table],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

fn column_exists(conn: &rusqlite::Connection, table: &str, column: &str) -> AppResult<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        rusqlite::params![table, column],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Additive Pantry columns for `character_assets` tables created
/// before `location_type` / blueprint flags were persisted: the
/// `CREATE TABLE IF NOT EXISTS` in `SCHEMA_SQL` cannot add columns
/// to an existing table, so each missing column is added with an
/// idempotent `ALTER TABLE` (defaults match the fresh DDL).
fn migrate_character_assets_columns(conn: &rusqlite::Connection) -> AppResult<()> {
    for (column, ddl) in [
        (
            "location_type",
            "ALTER TABLE character_assets ADD COLUMN location_type TEXT NOT NULL DEFAULT ''",
        ),
        (
            "is_blueprint_copy",
            "ALTER TABLE character_assets ADD COLUMN is_blueprint_copy INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "is_blueprint",
            "ALTER TABLE character_assets ADD COLUMN is_blueprint INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        if !column_exists(conn, "character_assets", column)? {
            tracing::info!("[DB] migrating character_assets: adding column {}", column);
            conn.execute(ddl, [])?;
        }
    }
    Ok(())
}

/// Additive Star Map position columns (#645) for
/// `sde_solar_systems` tables created before galactic
/// coordinates were persisted. Nullable REALs: rows from
/// older SDE builds simply carry no position and the
/// star map keeps the bundled extract's coordinates.
fn migrate_sde_solar_system_position_columns(conn: &rusqlite::Connection) -> AppResult<()> {
    for (column, ddl) in [
        ("x", "ALTER TABLE sde_solar_systems ADD COLUMN x REAL"),
        ("y", "ALTER TABLE sde_solar_systems ADD COLUMN y REAL"),
        ("z", "ALTER TABLE sde_solar_systems ADD COLUMN z REAL"),
    ] {
        if !column_exists(conn, "sde_solar_systems", column)? {
            tracing::info!("[DB] migrating sde_solar_systems: adding column {}", column);
            conn.execute(ddl, [])?;
        }
    }
    Ok(())
}

/// Upgrade v1/v2 single-column wallet PKs (`id` / `transaction_id`) to composite
/// `(character_id, ...)` PKs so two characters trading together keep both rows.
fn migrate_wallet_composite_pks(conn: &rusqlite::Connection) -> AppResult<()> {
    if pk_col_count(conn, "wallet_journal")? == 1 {
        tracing::info!("[DB] migrating wallet_journal to composite primary key (v3)");
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE wallet_journal_v3 (
                id INTEGER NOT NULL,
                character_id INTEGER NOT NULL DEFAULT 0,
                amount REAL NOT NULL DEFAULT 0,
                balance REAL NOT NULL DEFAULT 0,
                date TEXT NOT NULL DEFAULT '',
                description TEXT NOT NULL DEFAULT '',
                ref_type TEXT NOT NULL DEFAULT '',
                first_party_id INTEGER,
                second_party_id INTEGER,
                PRIMARY KEY (character_id, id)
            );
            INSERT OR REPLACE INTO wallet_journal_v3
                (id, character_id, amount, balance, date, description, ref_type, first_party_id, second_party_id)
                SELECT id, character_id, amount, balance, date, description, ref_type, first_party_id, second_party_id
                FROM wallet_journal;
            DROP TABLE wallet_journal;
            ALTER TABLE wallet_journal_v3 RENAME TO wallet_journal;
            CREATE INDEX IF NOT EXISTS idx_wallet_journal_character_date
                ON wallet_journal (character_id, date DESC);
            CREATE INDEX IF NOT EXISTS idx_wallet_journal_ref_type
                ON wallet_journal (character_id, ref_type);",
        )?;
        tx.commit()?;
    }
    if pk_col_count(conn, "wallet_transactions")? == 1 {
        tracing::info!("[DB] migrating wallet_transactions to composite primary key (v3)");
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE wallet_transactions_v3 (
                transaction_id INTEGER NOT NULL,
                character_id INTEGER NOT NULL DEFAULT 0,
                journal_ref_id INTEGER NOT NULL DEFAULT 0,
                date TEXT NOT NULL DEFAULT '',
                type_id INTEGER NOT NULL DEFAULT 0,
                quantity INTEGER NOT NULL DEFAULT 0,
                unit_price REAL NOT NULL DEFAULT 0,
                is_buy INTEGER NOT NULL DEFAULT 0,
                is_personal INTEGER NOT NULL DEFAULT 0,
                client_id INTEGER NOT NULL DEFAULT 0,
                location_id INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (character_id, transaction_id)
            );
            INSERT OR REPLACE INTO wallet_transactions_v3
                (transaction_id, character_id, journal_ref_id, date, type_id, quantity, unit_price, is_buy, is_personal, client_id, location_id)
                SELECT transaction_id, character_id, journal_ref_id, date, type_id, quantity, unit_price, is_buy, is_personal, client_id, location_id
                FROM wallet_transactions;
            DROP TABLE wallet_transactions;
            ALTER TABLE wallet_transactions_v3 RENAME TO wallet_transactions;
            CREATE INDEX IF NOT EXISTS idx_wallet_transactions_character_date
                ON wallet_transactions (character_id, date DESC);",
        )?;
        tx.commit()?;
    }
    Ok(())
}

pub fn migrate(conn: &rusqlite::Connection) -> AppResult<()> {
    tracing::debug!("[DB] migrate to version {}", SCHEMA_VERSION);
    let current = schema_version(conn)?;
    if current > SCHEMA_VERSION {
        // A newer build wrote this file. The DDL below is additive
        // (IF NOT EXISTS), so running it is still safe, but say so loudly.
        tracing::warn!(
            "[DB] database schema version {} is newer than supported {}; continuing",
            current,
            SCHEMA_VERSION
        );
    }
    conn.execute_batch(SCHEMA_SQL)?;
    migrate_wallet_composite_pks(conn)?;
    migrate_character_assets_columns(conn)?;
    migrate_sde_solar_system_position_columns(conn)?;
    if current <= SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    tracing::debug!("[DB] migrate complete version={}", SCHEMA_VERSION);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::repositories::{
        get_setting, list_characters, list_skill_plans, set_setting,
    };

    fn profile_paths(home: &Path) -> (PathBuf, PathBuf) {
        let support = home.join("Synthetic Pilot/Library/Application Support");
        (
            support.join("com.infiquetra.vardis/vardis.db"),
            support.join("com.infiquetra.mimir/mimir.db"),
        )
    }

    #[test]
    fn packaged_demo_skips_live_path_resolution() {
        let demo = open_for_paths(true, || panic!("demo requested live paths")).unwrap();
        assert_eq!(demo.path(), Some(""));
        set_setting(&demo, "startup_view", "fittings").unwrap();
        let next = open_for_mode(true).unwrap();
        assert_eq!(next.path(), Some(""));
        assert_eq!(get_setting(&next, "startup_view").unwrap(), None);
    }

    #[test]
    fn packaged_demo_never_creates_or_opens_inaccessible_live_profiles() {
        let root = tempfile::tempdir().unwrap();
        let paths = || profile_paths(root.path());
        let (primary, legacy) = paths();
        drop(open_for_paths(true, paths).unwrap());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);

        // A regular file at the parent blocks access even for privileged test users.
        for path in [&legacy, &primary] {
            let parent = path.parent().unwrap();
            fs::create_dir_all(parent.parent().unwrap()).unwrap();
            fs::write(parent, b"blocked").unwrap();
            assert!(database_exists(path).is_err());
            assert!(open_for_paths(false, paths).is_err());
            let demo = open_for_paths(true, paths).unwrap();
            assert!(list_characters(&demo).unwrap().is_empty());
            assert_eq!(fs::read(parent).unwrap(), b"blocked");
        }
    }

    #[test]
    fn packaged_demo_upgrade_preserves_plans_and_prefers_existing_vardis_profile() {
        let root = tempfile::tempdir().unwrap();
        let paths = || profile_paths(root.path());
        let (primary, legacy) = paths();
        // Only the v2 character and plan tables exist before the first Vardis launch.
        create_private_file(&legacy).unwrap();
        let old = connect(&legacy, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        old.execute_batch(
            "PRAGMA user_version=2;
             CREATE TABLE characters (
                 character_id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
                 corporation_id INTEGER NOT NULL DEFAULT 0, alliance_id INTEGER,
                 is_active INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL DEFAULT '');
             CREATE TABLE skill_plans (
                 plan_id INTEGER PRIMARY KEY AUTOINCREMENT, character_id INTEGER NOT NULL,
                 name TEXT NOT NULL DEFAULT '', description TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '');
             CREATE TABLE skill_plan_entries (
                 character_id INTEGER NOT NULL, plan_id INTEGER NOT NULL,
                 sort_position INTEGER NOT NULL, skill_id INTEGER NOT NULL,
                 target_level INTEGER NOT NULL DEFAULT 1,
                 PRIMARY KEY (character_id, plan_id, sort_position));
             INSERT INTO characters VALUES(1,'Ada',11,12,1,'2026-11-15T00:00:00Z');
             INSERT INTO skill_plans VALUES(10,1,'Scout','Route planning',
                 '2026-11-13T00:00:00Z','2026-11-14T00:00:00Z');
             INSERT INTO skill_plan_entries VALUES(1,10,0,3436,3),(1,10,1,3300,4);",
        )
        .unwrap();
        let profile = |conn: &Connection| {
            let characters = list_characters(conn).unwrap();
            let plans = list_skill_plans(conn, 1).unwrap();
            assert_eq!(characters.len(), 1);
            assert_eq!(plans.len(), 1);
            assert_eq!(plans[0].entries.len(), 2);
            let updated: String = conn
                .query_row("SELECT updated_at FROM characters", [], |row| row.get(0))
                .unwrap();
            (characters, updated, plans)
        };
        let original = profile(&old);
        drop(old);
        let legacy_bytes = fs::read(&legacy).unwrap();
        let live = open_for_paths(false, paths).unwrap();
        assert_eq!(schema_version(&live).unwrap(), SCHEMA_VERSION);
        assert_eq!(profile(&live), original);
        live.execute_batch(
            "UPDATE characters SET name='Lin', alliance_id=NULL;
             UPDATE skill_plans SET name='Industry';
             UPDATE skill_plan_entries SET target_level=5 WHERE sort_position=1;",
        )
        .unwrap();
        let current = profile(&live);
        assert_ne!(current, original);
        drop(live);

        let primary_bytes = fs::read(&primary).unwrap();
        let demo = open_for_paths(true, paths).unwrap();
        assert!(list_characters(&demo).unwrap().is_empty());
        assert!(list_skill_plans(&demo, 1).unwrap().is_empty());
        set_setting(&demo, "startup_view", "fittings").unwrap();
        drop(demo);
        assert_eq!(fs::read(&primary).unwrap(), primary_bytes);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
        let reopened = open_for_paths(false, paths).unwrap();
        assert_eq!(get_setting(&reopened, "startup_view").unwrap(), None);
        assert_eq!(profile(&reopened), current);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
    }

    #[test]
    fn vardis_data_dir_migrates_or_falls_back_from_legacy_mimir_dir() {
        let root = tempfile::tempdir().unwrap();
        let paths = || profile_paths(root.path());
        let (primary, legacy) = paths();
        let old = open_db(&legacy).unwrap();
        old.execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             PRAGMA wal_checkpoint(TRUNCATE);
             BEGIN;
             INSERT INTO characters(character_id, name) VALUES(1, 'Ada'), (2, 'Lin');
             INSERT INTO skill_plans(plan_id, character_id, name) VALUES(10, 1, 'Scout'), (20, 2, 'Industry');
             INSERT INTO skill_plan_entries VALUES(1, 10, 0, 42, 3), (2, 20, 0, 43, 4);
             COMMIT;"
        ).unwrap();
        let wal = legacy.with_extension("db-wal");
        let original = std::fs::read(&legacy).unwrap();
        let pages = std::fs::read(&wal).unwrap();
        assert!(!pages.is_empty());
        let rows = |conn: &rusqlite::Connection| {
            conn.prepare(
                "SELECT c.name, p.name, e.skill_id, e.target_level
                          FROM characters c JOIN skill_plans p USING(character_id)
                          JOIN skill_plan_entries e USING(character_id, plan_id)
                          ORDER BY c.character_id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let demo = open_for_paths(true, paths).unwrap();
        assert!(rows(&demo).is_empty());
        assert!(!primary.parent().unwrap().exists());
        assert_eq!(std::fs::read(&legacy).unwrap(), original);
        assert_eq!(std::fs::read(&wal).unwrap(), pages);

        let live = open_for_paths(false, paths).unwrap();
        assert_eq!(rows(&old).len(), 2);
        assert_eq!(rows(&live), rows(&old));
        assert_eq!(std::fs::read(&legacy).unwrap(), original);
        assert_eq!(std::fs::read(&wal).unwrap(), pages);
        live.execute(
            "UPDATE characters SET name = 'New' WHERE character_id = 1",
            [],
        )
        .unwrap();
        drop(live);
        let reopened = open_for_paths(false, paths).unwrap();
        assert_eq!(rows(&reopened)[0].0, "New");
        assert_eq!(rows(&old)[0].0, "Ada");
        #[cfg(unix)]
        for path in [&legacy, &primary] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn invalid_legacy_database_does_not_publish_an_empty_replacement() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("mimir.db");
        let primary = root.path().join("vardis.db");
        std::fs::write(&legacy, b"invalid database").unwrap();
        assert!(open_for_paths(false, || (primary.clone(), legacy.clone())).is_err());
        assert!(!primary.exists());
        assert_eq!(std::fs::read(&legacy).unwrap(), b"invalid database");
    }

    #[cfg(unix)]
    #[test]
    fn database_rejects_symlinks_in_either_location() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("mimir.db");
        let primary = root.path().join("vardis.db");
        let other = root.path().join("other.db");
        symlink(&other, &legacy).unwrap();
        assert!(open_for_paths(false, || (primary.clone(), legacy)).is_err());
        assert!(!primary.exists());
        symlink(&other, &primary).unwrap();
        assert!(open_db(&primary).is_err());
        assert!(!other.exists());
        let link = root.path().join("redirected");
        symlink(root.path(), &link).unwrap();
        assert!(open_db(&link.join("target.db")).is_err());
        assert!(!root.path().join("target.db").exists());
    }

    #[test]
    fn migrate_is_idempotent_and_sets_version() {
        let conn = open_in_memory().expect("in-memory db opens");
        migrate(&conn).expect("second migrate is a no-op success");
        assert_eq!(schema_version(&conn).expect("version readable"), 3);
    }

    #[test]
    fn schema_creates_contract_tables_plus_f2_additions() {
        let conn = open_in_memory().expect("in-memory db opens");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN \
                 ('characters','skill_queue','character_skills','wallet_balances',\
                  'wallet_journal','wallet_transactions','loyalty_points',\
                  'universe_names','app_settings','esi_cache','token_meta')",
                [],
                |row| row.get(0),
            )
            .expect("table count readable");
        assert_eq!(count, 11);
    }

    #[test]
    fn schema_creates_plan_tables() {
        let conn = open_in_memory().expect("in-memory db opens");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN \
                 ('skill_plans','skill_plan_entries')",
                [],
                |row| row.get(0),
            )
            .expect("plan table count readable");
        assert_eq!(count, 2);
    }

    // T11: migrate_from_v1_adds_plan_tables_and_keeps_rows (design section 5.2).
    #[test]
    fn migrate_from_v1_adds_plan_tables_and_keeps_rows() {
        // Simulate a v1 file: open in-memory, migrate fully, then strip
        // back to v1 shape (stamp user_version = 1, drop the plan
        // tables), insert one character, then re-run migrate(). This is
        // the only honest way to test an upgrade when open_in_memory()
        // always migrates to current.
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory db opens");
        conn.pragma_update(None, "user_version", 1_i64)
            .expect("stamp v1");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS characters (\
               character_id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '', \
               corporation_id INTEGER NOT NULL DEFAULT 0, alliance_id INTEGER, \
               is_active INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL DEFAULT '');\
             INSERT INTO characters (character_id, name, corporation_id, is_active, updated_at) \
               VALUES (90000001, 'Aria', 1000166, 1, '2026-11-15T00:00:00Z');",
        )
        .expect("v1 character row");
        // No plan tables exist yet on a v1 file; migrate() adds them.
        migrate(&conn).expect("upgrade migrate");
        assert_eq!(schema_version(&conn).expect("version readable"), 3);
        let plan_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN \
                 ('skill_plans','skill_plan_entries')",
                [],
                |row| row.get(0),
            )
            .expect("plan table count readable after upgrade");
        assert_eq!(plan_tables, 2);
        let name: String = conn
            .query_row(
                "SELECT name FROM characters WHERE character_id = 90000001",
                [],
                |row| row.get(0),
            )
            .expect("character row survived");
        assert_eq!(name, "Aria");
    }

    #[test]
    fn migrate_from_v2_rebuilds_wallet_composite_pks_and_keeps_rows() {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory db opens");
        conn.pragma_update(None, "user_version", 2_i64)
            .expect("stamp v2");
        conn.execute_batch(
            "CREATE TABLE wallet_journal (
                id INTEGER PRIMARY KEY,
                character_id INTEGER NOT NULL DEFAULT 0,
                amount REAL NOT NULL DEFAULT 0,
                balance REAL NOT NULL DEFAULT 0,
                date TEXT NOT NULL DEFAULT '',
                description TEXT NOT NULL DEFAULT '',
                ref_type TEXT NOT NULL DEFAULT '',
                first_party_id INTEGER,
                second_party_id INTEGER
            );
            CREATE TABLE wallet_transactions (
                transaction_id INTEGER PRIMARY KEY,
                character_id INTEGER NOT NULL DEFAULT 0,
                journal_ref_id INTEGER NOT NULL DEFAULT 0,
                date TEXT NOT NULL DEFAULT '',
                type_id INTEGER NOT NULL DEFAULT 0,
                quantity INTEGER NOT NULL DEFAULT 0,
                unit_price REAL NOT NULL DEFAULT 0,
                is_buy INTEGER NOT NULL DEFAULT 0,
                is_personal INTEGER NOT NULL DEFAULT 0,
                client_id INTEGER NOT NULL DEFAULT 0,
                location_id INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO wallet_journal (id, character_id, amount, balance, date, description, ref_type)
                VALUES (500, 1, 100.0, 1000.0, '2026-11-15T00:00:00Z', 'Trade', 'market_escrow');
            INSERT INTO wallet_transactions (transaction_id, character_id, journal_ref_id, date, type_id, quantity, unit_price, is_buy, is_personal, client_id, location_id)
                VALUES (900, 1, 500, '2026-11-15T00:00:00Z', 34, 10, 5.0, 1, 1, 2, 60003760);",
        )
        .expect("v2 wallet tables");

        migrate(&conn).expect("upgrade to v3");
        assert_eq!(schema_version(&conn).expect("v3"), 3);
        assert_eq!(pk_col_count(&conn, "wallet_journal").expect("pk"), 2);
        assert_eq!(pk_col_count(&conn, "wallet_transactions").expect("pk"), 2);

        // Existing rows preserved AND character 2 can share the exact same id/transaction_id.
        crate::storage::repositories::upsert_journal(
            &conn,
            &[crate::storage::repositories::WalletJournalRow {
                id: 500,
                character_id: 2,
                amount: -100.0,
                balance: 500.0,
                date: "2026-11-15T00:00:00Z".to_string(),
                description: "Trade".to_string(),
                ref_type: "market_escrow".to_string(),
                first_party_id: Some(1),
                second_party_id: Some(2),
            }],
        )
        .expect("insert char 2 journal");
        crate::storage::repositories::upsert_transactions(
            &conn,
            &[crate::storage::repositories::WalletTransactionRow {
                transaction_id: 900,
                character_id: 2,
                journal_ref_id: 500,
                date: "2026-11-15T00:00:00Z".to_string(),
                type_id: 34,
                quantity: 10,
                unit_price: 5.0,
                is_buy: false,
                is_personal: true,
                client_id: 1,
                location_id: 60003760,
            }],
        )
        .expect("insert char 2 tx");

        assert_eq!(
            crate::storage::repositories::list_journal(&conn, 1)
                .expect("j1")
                .len(),
            1
        );
        assert_eq!(
            crate::storage::repositories::list_journal(&conn, 2)
                .expect("j2")
                .len(),
            1
        );
        assert_eq!(
            crate::storage::repositories::list_transactions(&conn, 1)
                .expect("t1")
                .len(),
            1
        );
        assert_eq!(
            crate::storage::repositories::list_transactions(&conn, 2)
                .expect("t2")
                .len(),
            1
        );
    }

    #[test]
    fn migrate_adds_pantry_columns_to_old_shape_character_assets() {
        // Pre-repair table shape (seven columns, no location_type
        // or blueprint flags) with one live row: migrate() must
        // add the columns in place, keep the row, and apply the
        // documented defaults. A second migrate stays a no-op.
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory db opens");
        conn.execute_batch(
            "CREATE TABLE characters (\
               character_id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '', \
               corporation_id INTEGER NOT NULL DEFAULT 0, alliance_id INTEGER, \
               is_active INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL DEFAULT '');\
             INSERT INTO characters (character_id, name) VALUES (7, 'Tester');\
             CREATE TABLE character_assets (\
               character_id INTEGER NOT NULL, item_id INTEGER NOT NULL, \
               type_id INTEGER NOT NULL, location_id INTEGER NOT NULL, \
               location_flag TEXT NOT NULL, quantity INTEGER NOT NULL, \
               is_singleton INTEGER NOT NULL, \
               PRIMARY KEY (character_id, item_id), \
               FOREIGN KEY (character_id) REFERENCES characters(character_id) ON DELETE CASCADE);\
             INSERT INTO character_assets \
               (character_id, item_id, type_id, location_id, location_flag, quantity, is_singleton) \
               VALUES (7, 100, 34, 60003760, 'Hangar', 10, 0);",
        )
        .expect("old-shape table");
        migrate(&conn).expect("upgrade migrate");
        for column in ["location_type", "is_blueprint_copy", "is_blueprint"] {
            assert!(
                column_exists(&conn, "character_assets", column).expect("column check"),
                "column {column} must exist after migrate"
            );
        }
        let (location_type, copy, blueprint, quantity): (String, i64, i64, i64) = conn
            .query_row(
                "SELECT location_type, is_blueprint_copy, is_blueprint, quantity \
                 FROM character_assets WHERE character_id = 7 AND item_id = 100",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("row survived with defaults");
        assert_eq!(location_type, "");
        assert_eq!(copy, 0);
        assert_eq!(blueprint, 0);
        assert_eq!(quantity, 10);
        migrate(&conn).expect("second migrate is idempotent");
    }

    #[test]
    fn migrate_adds_sde_position_columns_to_old_shape_systems() {
        // Pre-#645 table shape (no galactic coordinates)
        // with one live row: migrate() must add nullable
        // x/y/z in place and keep the row readable.
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory db opens");
        conn.execute_batch(
            "CREATE TABLE sde_solar_systems (\
               system_id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '', \
               region_id INTEGER, security_status REAL);\
             INSERT INTO sde_solar_systems (system_id, name, region_id, security_status) \
               VALUES (30000142, 'Jita', 10000002, 0.945);",
        )
        .expect("old-shape table");
        migrate(&conn).expect("upgrade migrate");
        for column in ["x", "y", "z"] {
            assert!(
                column_exists(&conn, "sde_solar_systems", column).expect("column check"),
                "column {column} must exist after migrate"
            );
        }
        let (name, x): (String, Option<f64>) = conn
            .query_row(
                "SELECT name, x FROM sde_solar_systems WHERE system_id = 30000142",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row survived");
        assert_eq!(name, "Jita");
        assert_eq!(x, None, "old rows carry no position");
        migrate(&conn).expect("second migrate is idempotent");
    }
}
