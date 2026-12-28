//! Rewrite `meta.sqlite` without the rows of `pos_key` (docs/projection.md 6).
//!
//! `pos_key` held 64-character keys (1 to 2 GB on 22-Dec-2026), a copy of
//! what the graph already answers: the key is the sha256 of the stored FEN.
//! The service no longer writes it ([`crate::Resolver::answers_all`]).
//! Dropping the table in place would leave the file as large as before, so the
//! file is copied instead: every other table, then its indexes, from one read
//! snapshot of the live file.
//!
//! The copy stands at the `applied_seq` of that snapshot.  Put in the file's
//! place with the service stopped, the projector carries on from there out of
//! `log/` and `archive/`, as after any restart.

use crate::schema;
use rusqlite::{Connection, OptionalExtension};
use std::path::Path;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Default)]
pub struct Report {
    pub applied_seq: u64,
    /// `(table, rows copied)`.
    pub tables: Vec<(String, u64)>,
    /// Rows of `pos_key` compared with `key_of`.
    pub sampled: u64,
}

/// `path` as a read-only SQLite URI.
fn read_only_uri(path: &Path) -> Result<String> {
    let p = std::path::absolute(path)?.to_string_lossy().replace('\\', "/");
    let p = p.replace('%', "%25").replace('?', "%3f").replace('#', "%23");
    Ok(format!("file://{}{p}?mode=ro", if p.starts_with('/') { "" } else { "/" }))
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Compare up to `sample` rows of `src.pos_key`, spread over the ids, with
/// `key_of`.  Any difference is an error: that key could not be recomputed.
fn check_keys(c: &Connection, key_of: &dyn Fn(u64) -> Option<String>, sample: u64) -> Result<u64> {
    let Some(max) = c.query_row("SELECT MAX(id) FROM src.pos_key", [], |r| r.get::<_, Option<i64>>(0))? else {
        return Ok(0);
    };
    let mut st = c.prepare("SELECT id, key FROM src.pos_key WHERE id >= ?1 ORDER BY id LIMIT 1")?;
    let (mut n, mut last) = (0, -1i64);
    for i in 0..sample.max(1) {
        let at = (max as u128 * i as u128 / sample.max(2).saturating_sub(1) as u128) as i64;
        let Some((id, key)) = st.query_row([at.max(last + 1)], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).optional()? else {
            break;
        };
        last = id;
        match key_of(id as u64) {
            Some(k) if k == key => n += 1,
            other => return Err(format!("position {id}: pos_key has {key}, the graph gives {other:?}: nothing written").into()),
        }
    }
    Ok(n)
}

/// Copy `src` into the new file `out`, leaving `pos_key` empty, after checking
/// `sample` of its rows against `key_of` (the graph).  `src` is only read and
/// may be in use.  A failure leaves `out` behind, incomplete: delete it.
pub fn compact(
    src: &Path,
    out: &Path,
    key_of: &dyn Fn(u64) -> Option<String>,
    sample: u64,
    mut progress: impl FnMut(&str, u64),
) -> Result<Report> {
    if out.exists() {
        return Err(format!("{} exists: compact into a new file", out.display()).into());
    }
    if !src.exists() {
        return Err(format!("{}: no such file", src.display()).into());
    }
    let c = Connection::open(out)?;
    // A file that a failure throws away: no journal, no syncs until the end.
    // `temp_store` stays on disk: the index sorts do not fit in memory.
    c.pragma_update(None, "journal_mode", "OFF")?;
    c.pragma_update(None, "synchronous", "OFF")?;
    c.pragma_update(None, "cache_size", -262_144)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    c.execute("ATTACH DATABASE ?1 AS src", [read_only_uri(src)?])?;
    // One transaction: every read below sees the same snapshot of `src`.
    c.execute_batch("BEGIN")?;
    let version: String = c.query_row("SELECT value FROM src.meta WHERE name = 'schema_version'", [], |r| r.get(0))?;
    if version != schema::SCHEMA_VERSION.to_string() {
        return Err(format!("{} has schema {version}, this build writes {}", src.display(), schema::SCHEMA_VERSION).into());
    }
    let mut rep = Report { sampled: check_keys(&c, key_of, sample)?, ..Default::default() };
    progress("pos_key (checked against the graph)", rep.sampled);
    let ddl = |kind: &str| -> rusqlite::Result<Vec<(String, String)>> {
        c.prepare("SELECT name, sql FROM src.sqlite_master WHERE type = ?1 AND sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY rowid")?
            .query_map([kind], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    };
    for (name, sql) in ddl("table")? {
        c.execute_batch(&sql)?;
        if name == "pos_key" {
            continue;
        }
        let t = quoted(&name);
        let n = c.execute(&format!("INSERT INTO main.{t} SELECT * FROM src.{t}"), [])? as u64;
        progress(&name, n);
        rep.tables.push((name, n));
    }
    // The triggers last: the rows they keep are copied, not counted again.
    for (name, sql) in ddl("index")?.into_iter().chain(ddl("trigger")?) {
        c.execute_batch(&sql)?;
        progress(&name, 0);
    }
    c.execute_batch("COMMIT")?;
    c.execute_batch("DETACH DATABASE src")?;
    rep.applied_seq = schema::get_u64(&c, "applied_seq")?.unwrap_or(0);
    let ok: String = c.query_row("PRAGMA main.quick_check", [], |r| r.get(0))?;
    if ok != "ok" {
        return Err(format!("{} fails quick_check: {ok}", out.display()).into());
    }
    // As the projector expects to find it, and movable alone.
    c.pragma_update(None, "synchronous", "FULL")?;
    c.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    c.close().map_err(|(_, e)| e)?;
    std::fs::OpenOptions::new().write(true).open(out)?.sync_all()?;
    Ok(rep)
}
