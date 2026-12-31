//! Rewrite `meta.sqlite` smaller (docs/projection.md 6).
//!
//! Two things written before their packed form existed go: the rows of
//! `pos_key`, 64-character keys the graph answers (the sha256 of the stored
//! FEN), and the closings kept as text in `db_event` and
//! `closure_provenance`, which become rows of `closing` ([`crate::closing`]).
//! Deleting them in place would leave the file as large as before, so the
//! file is copied instead: every other table row by row, then the indexes,
//! from one read snapshot of the live file.
//!
//! Only what the packed form gives back exactly is packed.  A closing with
//! another shape stays in `db_event`, and a provenance no event matches (v1
//! has some) in `closure_provenance`: the readers ask those tables too.
//!
//! The copy stands at the `applied_seq` of that snapshot.  Put in the file's
//! place with the service stopped, the projector carries on from there out of
//! `log/` and `archive/`, as after any restart.

use crate::closing::{self, By, Closing, NODE_CLOSED};
use crate::schema;
use rusqlite::types::ToSqlOutput;
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Default)]
pub struct Report {
    pub applied_seq: u64,
    /// `(table, rows copied)`.
    pub tables: Vec<(String, u64)>,
    /// Rows of `pos_key` compared with `key_of`.
    pub sampled: u64,
    /// Closings packed out of `db_event`.
    pub packed: u64,
    /// Those whose provenance is in the same row now.
    pub with_provenance: u64,
    /// Packed closings read back and compared with the old rows.
    pub compared: u64,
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

/// The rows between two looks at the clock.
const STEP: u64 = 50_000;

/// Keeps the writing at `per_sec` bytes a second and on the disk, not in
/// memory: gigabytes written at once stop everything else on the server.
struct Pace {
    file: File,
    per_sec: u64,
    start: Instant,
}

impl Pace {
    /// After the row number `n`.
    fn row(&self, n: u64) -> Result<()> {
        if n.is_multiple_of(STEP) { self.step() } else { Ok(()) }
    }

    fn step(&self) -> Result<()> {
        if self.per_sec == 0 {
            return Ok(());
        }
        self.file.sync_data()?;
        let due = Duration::from_secs_f64(self.file.metadata()?.len() as f64 / self.per_sec as f64);
        std::thread::sleep(due.saturating_sub(self.start.elapsed()));
        Ok(())
    }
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

/// `(name, sql)` of the tables, indexes or triggers of a schema.
fn ddl(c: &Connection, schema: &str, kind: &str) -> rusqlite::Result<Vec<(String, String)>> {
    c.prepare(&format!(
        "SELECT name, sql FROM {schema}.sqlite_master
         WHERE type = ?1 AND sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY rowid"
    ))?
    .query_map([kind], |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

/// Every row of a table.
fn copy_table(c: &Connection, name: &str, pace: &Pace) -> Result<u64> {
    let t = quoted(name);
    let mut st = c.prepare(&format!("SELECT * FROM src.{t}"))?;
    let columns = st.column_count();
    let mut insert = c.prepare(&format!("INSERT INTO main.{t} VALUES ({})", vec!["?"; columns].join(", ")))?;
    let mut rows = st.query([])?;
    let mut n = 0;
    while let Some(r) = rows.next()? {
        let row: Vec<ToSqlOutput> = (0..columns).map(|i| r.get_ref(i).map(ToSqlOutput::Borrowed)).collect::<rusqlite::Result<_>>()?;
        n += insert.execute(params_from_iter(row))? as u64;
        pace.row(n)?;
    }
    Ok(n)
}

type Words = [String; 6];

/// The kinds of `closing_kind`, by their words and by their number.
#[derive(Default)]
struct Kinds {
    ids: HashMap<Words, i64>,
    words: HashMap<i64, Words>,
}

impl Kinds {
    fn id(&mut self, c: &Connection, x: &Closing, by: &By) -> Result<i64> {
        let words = [&*x.status, &x.closure, by.proof, &x.source, by.account, by.engine_sha].map(str::to_string);
        if let Some(&id) = self.ids.get(&words) {
            return Ok(id);
        }
        let id = closing::kind_of(c, x, by)?;
        self.words.insert(id, words.clone());
        self.ids.insert(words, id);
        Ok(id)
    }
}

/// The rows of `closure_provenance` in memory, 25 bytes each, by key.
struct Provenances {
    /// The first eight bytes of the keys, ascending.
    key: Vec<u64>,
    at: Vec<i64>,
    kind: Vec<u32>,
    task: Vec<u32>,
    packed: Vec<bool>,
    /// The keys of the rows that do not fit: they stay where they are.
    other: Vec<String>,
}

/// v1 stamped the event and its provenance one after the other, some
/// milliseconds apart; the projector gives both the time of the frame.
const SAME_MS: u64 = 1_000;

impl Provenances {
    fn read(c: &Connection, kinds: &mut Kinds) -> Result<Provenances> {
        // No more rows than events.  Memory is only used once written.
        let most = c.query_row("SELECT IFNULL(MAX(id), 0) FROM src.db_event", [], |r| r.get::<_, i64>(0))? as usize;
        let mut out = Provenances {
            key: Vec::with_capacity(most),
            at: Vec::with_capacity(most),
            kind: Vec::with_capacity(most),
            task: Vec::with_capacity(most),
            packed: Vec::with_capacity(most),
            other: Vec::new(),
        };
        let mut st = c.prepare(
            "SELECT key, closed_at, status, closure, source, task_id, proof, account, engine_sha FROM src.closure_provenance ORDER BY key",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let (hex, task) = (r.get_ref(0)?.as_str()?, r.get::<_, Option<i64>>(5)?);
            let (Some(key), Ok(task)) = (closing::key_bytes(hex), u32::try_from(task.unwrap_or(0))) else {
                out.other.push(hex.to_string());
                continue;
            };
            let x = Closing { key, status: r.get(2)?, closure: r.get(3)?, source: r.get(4)?, mate_in: None, extra: None };
            let by = By { proof: r.get_ref(6)?.as_str()?, account: r.get_ref(7)?.as_str()?, engine_sha: r.get_ref(8)?.as_str()? };
            out.key.push(prefix(&key));
            out.at.push(r.get(1)?);
            out.kind.push(u32::try_from(kinds.id(c, &x, &by)?)?);
            out.task.push(task);
            out.packed.push(false);
        }
        Ok(out)
    }

    /// The provenance of the closing `x` made at `ts`.
    fn of(&mut self, x: &Closing, ts: i64, kinds: &Kinds) -> Option<(i64, Option<i64>)> {
        let want = prefix(&x.key);
        let from = self.key.partition_point(|&k| k < want);
        let i = (from..self.key.len()).take_while(|&i| self.key[i] == want).find(|&i| {
            let w = &kinds.words[&(self.kind[i] as i64)];
            self.at[i].abs_diff(ts) <= SAME_MS && w[0] == x.status && w[1] == x.closure && w[3] == x.source
        })?;
        self.packed[i] = true;
        Some((self.kind[i] as i64, (self.task[i] > 0).then_some(self.task[i] as i64)))
    }
}

fn prefix(key: &[u8; 32]) -> u64 {
    u64::from_be_bytes(key[..8].try_into().expect("eight bytes"))
}

/// What was closed, by the kind of the closing (which names the account) and
/// the hour.
type SolvedHours = HashMap<(i64, i64), closing::Solved>;

/// `solved_hour` again from every closing: those just packed (`solved`) and,
/// when the file has them (`packed`), those of `closing`, so that a build that
/// packed closings without counting them leaves none out.
fn count_solved(c: &Connection, mut solved: SolvedHours, packed: bool, pace: &Pace) -> Result<u64> {
    if packed {
        let mut st = c.prepare("SELECT kind, ts, key, mate_in FROM src.closing")?;
        let mut rows = st.query([])?;
        let mut n = 0;
        while let Some(r) = rows.next()? {
            n += 1;
            pace.row(n)?;
            let hour = r.get::<_, i64>(1)?.div_euclid(crate::query::HOUR_MS);
            solved.entry((r.get(0)?, hour)).or_default().add(r.get(2)?, r.get(3)?);
        }
    }
    let mut account = c.prepare("SELECT account FROM main.closing_kind WHERE id = ?1")?;
    for ((kind, hour), s) in &solved {
        let account: String = account.query_row([kind], |r| r.get(0))?;
        if !account.is_empty() {
            s.save(c, &account, *hour)?;
        }
    }
    Ok(c.query_row("SELECT COUNT(*) FROM main.solved_hour", [], |r| r.get::<_, i64>(0))? as u64)
}

/// `db_event`, `closure_provenance` and `closing`: the closings packed, the
/// rest as it is.
fn copy_events(
    c: &Connection,
    pace: &Pace,
    rep: &mut Report,
    solved: &mut SolvedHours,
    progress: &mut impl FnMut(&str, u64),
) -> Result<()> {
    let mut kinds = Kinds::default();
    let mut old = Provenances::read(c, &mut kinds)?;
    progress("closure_provenance (read)", old.key.len() as u64);

    let mut keep = c.prepare("INSERT INTO main.db_event SELECT * FROM src.db_event WHERE id = ?1")?;
    let mut st = c.prepare("SELECT id, ts, kind, key, source, payload FROM src.db_event ORDER BY id")?;
    let mut rows = st.query([])?;
    let (mut kept, mut n) = (0, 0);
    while let Some(r) = rows.next()? {
        n += 1;
        pace.row(n)?;
        let (id, ts): (i64, i64) = (r.get(0)?, r.get(1)?);
        let closing = match r.get_ref(2)?.as_str()? {
            NODE_CLOSED => packable(r.get_ref(5)?.as_str()?, r.get_ref(3)?.as_str_or_null()?, r.get_ref(4)?.as_str_or_null()?),
            _ => None,
        };
        let Some(x) = closing else {
            kept += keep.execute([id])? as u64;
            continue;
        };
        let (kind, task) = match old.of(&x, ts, &kinds) {
            Some(found) => {
                rep.with_provenance += 1;
                solved.entry((found.0, ts.div_euclid(crate::query::HOUR_MS))).or_default().add(x.key, x.mate_in);
                found
            }
            None => (kinds.id(c, &x, &By::default())?, None),
        };
        x.insert(c, id, ts, kind, task)?;
        rep.packed += 1;
    }
    progress("db_event", kept);
    rep.tables.push(("db_event".into(), kept));
    progress("closing (packed)", rep.packed);

    let mut keep = c.prepare(
        "INSERT OR IGNORE INTO main.closure_provenance SELECT * FROM src.closure_provenance WHERE key >= ?1 AND key < ?1 || 'g'",
    )?;
    let mut left = 0;
    for (key, _) in old.key.iter().zip(&old.packed).filter(|(_, packed)| !**packed) {
        left += keep.execute([format!("{key:016x}")])? as u64;
    }
    for key in &old.other {
        left += c.execute("INSERT INTO main.closure_provenance SELECT * FROM src.closure_provenance WHERE key = ?1", [key])? as u64;
    }
    progress("closure_provenance (left)", left);
    rep.tables.push(("closure_provenance".into(), left));
    Ok(())
}

/// The closing in an event's payload, if its packed form gives the same back.
fn packable(payload: &str, key: Option<&str>, source: Option<&str>) -> Option<Closing> {
    let payload: serde_json::Value = serde_json::from_str(payload).ok()?;
    let x = Closing::of(payload.clone())?;
    (x.payload() == payload && key == payload["key"].as_str() && source == Some(&x.source)).then_some(x)
}

/// Read `sample` packed closings back, spread over the ids, and compare them
/// with the rows they came from.
fn compare(c: &Connection, sample: u64) -> Result<u64> {
    let Some(max) = c.query_row("SELECT MAX(id) FROM src.db_event", [], |r| r.get::<_, Option<i64>>(0))? else {
        return Ok(0);
    };
    let mut st = c.prepare("SELECT id, ts, key, payload FROM src.db_event WHERE id >= ?1 AND +kind = 'NODE_CLOSED' ORDER BY id LIMIT 1")?;
    let mut as_text = c.prepare("SELECT 1 FROM src.db_event WHERE id = ?1")?;
    let (mut n, mut last) = (0, 0i64);
    for i in 0..sample.max(1) {
        let at = (max as u128 * i as u128 / sample.max(1) as u128) as i64;
        let Some((id, ts, key, payload)) = st
            .query_row([at.max(last + 1)], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?))
            })
            .optional()?
        else {
            break;
        };
        last = id;
        let key = key.unwrap_or_default();
        let new = closing::of_key(c, &key, usize::MAX >> 1)?;
        let same = match new.iter().find(|e| e.id == id as u64) {
            Some(e) => e.ts == ts && e.payload == serde_json::from_str::<serde_json::Value>(&payload)?,
            None => c.query_row("SELECT 1 FROM main.db_event WHERE id = ?1", [id], |_| Ok(())).optional()?.is_some(),
        };
        // The last closing of the position still says who made it, unless the
        // position closed again since the projector writes `closing`: such a
        // closing never was a row of text.
        let mut again = false;
        for e in new.iter().filter(|e| e.id > id as u64) {
            again |= !as_text.exists([e.id as i64])?;
        }
        let old = c
            .query_row("SELECT account, engine_sha, proof, task_id FROM src.closure_provenance WHERE key = ?1", [&key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?))
            })
            .optional()?;
        let now = closing::provenance(c, &key)?.map(|p| (p.account, p.engine_sha, p.proof, p.task_id.map(|t| t as i64)));
        let kept = c.query_row("SELECT 1 FROM main.closure_provenance WHERE key = ?1", [&key], |_| Ok(())).optional()?.is_some();
        if !same || (old.is_some() && old != now && !kept && !again) {
            return Err(format!("event {id} of {key} is not the same in the copy").into());
        }
        n += 1;
    }
    Ok(n)
}

/// Copy `src` into the new file `out`, without `pos_key` and with the
/// closings packed, after checking `sample` keys against `key_of` (the
/// graph).  `src` is only read and may be in use; `per_sec` bytes are written
/// a second at most (0: no limit).  A failure leaves `out` behind,
/// incomplete: delete it.
pub fn compact(
    src: &Path,
    out: &Path,
    key_of: &dyn Fn(u64) -> Option<String>,
    sample: u64,
    per_sec: u64,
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
    c.busy_timeout(Duration::from_secs(10))?;
    c.set_prepared_statement_cache_capacity(64);
    c.execute("ATTACH DATABASE ?1 AS src", [read_only_uri(src)?])?;
    // One transaction: every read below sees the same snapshot of `src`.
    c.execute_batch("BEGIN")?;
    let version: String = c.query_row("SELECT value FROM src.meta WHERE name = 'schema_version'", [], |r| r.get(0))?;
    if version != schema::SCHEMA_VERSION.to_string() {
        return Err(format!("{} has schema {version}, this build writes {}", src.display(), schema::SCHEMA_VERSION).into());
    }
    let mut rep = Report { sampled: check_keys(&c, key_of, sample)?, ..Default::default() };
    progress("pos_key (checked against the graph)", rep.sampled);
    let pace = Pace { file: File::options().write(true).open(out)?, per_sec, start: Instant::now() };

    // The file's own tables, and those this build adds to them.
    let build = Connection::open_in_memory()?;
    build.execute_batch(schema::SCHEMA)?;
    let all = |kind: &str| -> rusqlite::Result<Vec<(String, String, bool)>> {
        let mut out: Vec<_> = ddl(&c, "src", kind)?.into_iter().map(|(name, sql)| (name, sql, true)).collect();
        for (name, sql) in ddl(&build, "main", kind)? {
            if out.iter().all(|t| t.0 != name) {
                out.push((name, sql, false));
            }
        }
        Ok(out)
    };
    let tables = all("table")?;
    for (_, sql, _) in &tables {
        c.execute_batch(sql)?;
    }
    // The kinds before the closings that name them.
    let theirs: Vec<&str> = tables.iter().filter(|t| t.2).map(|t| &*t.0).collect();
    let copy = |name: &str, rep: &mut Report, progress: &mut dyn FnMut(&str, u64)| -> Result<()> {
        if theirs.contains(&name) {
            let n = copy_table(&c, name, &pace)?;
            progress(name, n);
            rep.tables.push((name.to_string(), n));
        }
        Ok(())
    };
    copy("closing_kind", &mut rep, &mut progress)?;
    for name in &theirs {
        if !matches!(*name, "pos_key" | "db_event" | "closure_provenance" | "closing" | "closing_kind" | "solved_hour") {
            copy(name, &mut rep, &mut progress)?;
        }
    }
    let mut solved = SolvedHours::new();
    copy_events(&c, &pace, &mut rep, &mut solved, &mut progress)?;
    // Newer than those just packed: their ids follow.
    copy("closing", &mut rep, &mut progress)?;
    progress("solved_hour", count_solved(&c, solved, theirs.contains(&"closing"), &pace)?);
    // The triggers last: the rows they keep are copied, not counted again.
    for (name, sql, _) in all("index")?.into_iter().chain(all("trigger")?) {
        c.execute_batch(&sql)?;
        progress(&name, 0);
        pace.step()?;
    }
    rep.compared = compare(&c, sample)?;
    progress("closings compared", rep.compared);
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
    File::options().write(true).open(out)?.sync_all()?;
    Ok(rep)
}
