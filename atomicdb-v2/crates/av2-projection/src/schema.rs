//! The schema of `meta.sqlite` and its bookkeeping (`meta` table).

use rusqlite::{Connection, OptionalExtension};

/// The DDL, idempotent (`CREATE ... IF NOT EXISTS`).
pub const SCHEMA: &str = include_str!("schema.sql");

/// Bumped when a table changes shape.  A projection built with another
/// version is rebuilt, not migrated: it is a view.
pub const SCHEMA_VERSION: u32 = 1;

/// Pragmas of the one writing connection.  WAL so that readers never block
/// the projector nor each other; `synchronous=NORMAL` because a transaction
/// lost at a power cut is replayed from the log (applied_seq is in it).
pub fn prepare_writer(c: &Connection) -> rusqlite::Result<()> {
    c.pragma_update(None, "journal_mode", "WAL")?;
    c.pragma_update(None, "synchronous", "NORMAL")?;
    c.pragma_update(None, "temp_store", "MEMORY")?;
    c.pragma_update(None, "cache_size", -262_144)?; // 256 MiB: the random-key indexes (task.key, event_key) outgrow 64 MiB
    c.pragma_update(None, "wal_autocheckpoint", 4096)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    // Every statement of the projector stays prepared (the default cache
    // of 16 thrashes: about 40 distinct statements).
    c.set_prepared_statement_cache_capacity(256);
    Ok(())
}

/// Pragmas of a reading connection.
pub fn prepare_reader(c: &Connection) -> rusqlite::Result<()> {
    c.pragma_update(None, "temp_store", "MEMORY")?;
    c.pragma_update(None, "cache_size", -16384)?;
    c.pragma_update(None, "mmap_size", 268_435_456)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    c.set_prepared_statement_cache_capacity(128);
    Ok(())
}

/// Create the tables, or check that an existing file has this version.
pub fn migrate(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(SCHEMA)?;
    match get(c, "schema_version")? {
        None => set(c, "schema_version", &SCHEMA_VERSION.to_string())?,
        Some(v) if v == SCHEMA_VERSION.to_string() => {}
        Some(v) => {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "meta.sqlite has schema {v}, this build writes {SCHEMA_VERSION}: rebuild it (delete the file and replay)"
            )));
        }
    }
    let old: bool =
        c.query_row("SELECT NOT EXISTS(SELECT 1 FROM pragma_table_info('notice_pref') WHERE name = 'workers')", [], |r| r.get(0))?;
    if old {
        // An account that wants no notice at all gets none of the new ones.
        c.execute_batch(
            "ALTER TABLE notice_pref ADD COLUMN workers INTEGER NOT NULL DEFAULT 1;
             UPDATE notice_pref SET workers = 0 WHERE NOT (mate OR eval OR batch OR single);",
        )?;
    }
    let old: bool =
        c.query_row("SELECT NOT EXISTS(SELECT 1 FROM pragma_table_info('notice_pref') WHERE name = 'mate_min')", [], |r| r.get(0))?;
    if old {
        c.execute_batch("ALTER TABLE notice_pref ADD COLUMN mate_min INTEGER NOT NULL DEFAULT 0;")?;
    }
    fill_request_totals(c)
}

/// The requests made before `request_total` existed, counted once (one pass
/// over the index `task_requester`).
fn fill_request_totals(c: &Connection) -> rusqlite::Result<()> {
    if get(c, "request_totals")?.is_some() {
        return Ok(());
    }
    let tx = c.unchecked_transaction()?;
    tx.execute_batch(
        "DELETE FROM request_total;
         INSERT INTO request_total(account, asked, done, first)
             SELECT requested_by, SUM(state <> 'CANCELLED'), SUM(state = 'COMPLETED'), MIN(id) FROM task
             WHERE requested_by > '' AND source = 'USER' GROUP BY requested_by;",
    )?;
    set(&tx, "request_totals", "1")?;
    tx.commit()
}

pub fn get(c: &Connection, name: &str) -> rusqlite::Result<Option<String>> {
    c.prepare_cached("SELECT value FROM meta WHERE name = ?1")?.query_row([name], |r| r.get(0)).optional()
}

pub fn get_u64(c: &Connection, name: &str) -> rusqlite::Result<Option<u64>> {
    Ok(get(c, name)?.and_then(|v| v.parse().ok()))
}

pub fn set(c: &Connection, name: &str, value: &str) -> rusqlite::Result<()> {
    c.prepare_cached("INSERT INTO meta(name, value) VALUES (?1, ?2) ON CONFLICT(name) DO UPDATE SET value = ?2")?.execute([name, value])?;
    Ok(())
}
