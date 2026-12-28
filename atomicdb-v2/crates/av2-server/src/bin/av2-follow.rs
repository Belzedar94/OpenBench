//! av2-follow: tail v1's append-only tables into a v2 store (plan 7.4/8.4).
//!
//! ```text
//! av2-follow --db DIR --host root@HOST --ssh-key KEY     (or --host local on v1's own box)
//!            [--start-dump FILE | --start-edge N --start-job N --start-event N]
//!            [--poll-ms 2000] [--catchup-ms 250] [--edges 5000] [--jobs 1000] [--events 5000]
//!            [--secs S] [--report-secs 60] [--json OUT] [--metrics 127.0.0.1:9188] [--create]
//!            [--shadow-out DIR [--shadow-every-secs 720] [--shadow-first-secs 300]
//!             [--shadow-api https://belzedar.duckdns.org] [--shadow-api-rate 2] [--shadow-bodies 120]
//!             [--shadow-touched 2000] [--shadow-parents 500] [--shadow-random 1000]
//!             [--shadow-roots KEY,KEY] [--shadow-plies 40] [--shadow-settle-secs 600]
//!             [--shadow-keep-days 14]]
//!            [--stop-file PATH]   (stop cleanly after the current poll when PATH appears)
//!            [--backup-root DIR]   (POST /admin/backup on the --metrics listener, docs/ops.md)
//!            [--mode hybrid|b|a] [--preparers 6] [--snapshot-secs 600] [--rewind-edges-to N]
//!            [--catchup-edges 12000] [--statement-timeout 5]
//!            [--queue-positions-secs 0]   (copy positions of v1's live queue rows the store lacks)
//! ```
//!
//! **Mode (b)** (the default): v1's ingest jobs land through the real
//! pipeline (`av2_server::follow`): each job is prepared outside the writer
//! by a pool of `--preparers` threads (6) (`av2_landing::v1job`, with the
//! `atomicdb_analysistask` row of its task, read by key in the same poll, for
//! v1-exact attribution, and v1's trusted accounts) and lands as
//! `PipelineInput::Search`; v1's edges are a check, not a copy.  The writer's
//! state outside the graph (queue, pending landings, claim book) is
//! restored from `<store>/snapshots/` plus the frames after it, and kept
//! there by a snapshot thread (`av2_server::restart`).
//!
//! **Mode (a)**: v1's edges and positions are copied (`av2_server::mirror`).
//!
//! **Hybrid** (the default): both: v1's structure is copied as in mode (a),
//! then the jobs land through the real pipeline for values, and v2's
//! expansions are compared with v1's edges as a diagnostic.
//!
//! With `--shadow-out` (build with `--features shadow`) the shadow differ
//! runs a pass on its own thread every `--shadow-every-secs`, through this
//! process's store reader, comparing what v2 holds with v1 (its own ssh
//! session, read-only, by key; the API at 2 req/s at most).  Attempts and
//! passes go under DIR (`docs/shadow.md`); the nightly report reads them.
//!
//! One `ssh HOST psql` session serves every poll (reopened after a failure);
//! each poll is a read-only, repeatable-read
//! transaction with `statement_timeout`, three range scans on primary keys
//! (`atomicdb_edge` joined to the child's `atomicdb_position` row by key,
//! `atomicdb_ingestjob`, `atomicdb_dbevent`, each `id > cursor ORDER BY id
//! LIMIT n`) plus `max(id)` of each table.  Nothing is written to v1.
//!
//! The poll becomes one `MirrorInput` for av2-server's writer
//! (`av2_server::mirror`): edges and positions into the graph, jobs as
//! `SearchLanded` facts, events as opaque facts, and the cursor, all in one
//! log frame.  On restart the cursor comes from the log, so a poll is
//! applied exactly once whatever happens to this process.
//!
//! Ids are handed out by sequences, so a row can commit after a higher id
//! was already read.  Gaps seen in a poll are kept as holes (in the cursor)
//! and asked for again by id in every poll until they appear or Postgres says
//! they never will: each poll records its snapshot's `xmin` and `xmax`
//! (`pg_current_snapshot()`, read-only).  A hole first seen under a snapshot
//! whose `xmax` was X is given up only by a poll that asked for it and whose
//! snapshot's `xmin` is at least X, so every transaction that could have
//! taken that id had ended before that poll's snapshot, plus a short grace
//! for the instant between `nextval` and the inserting transaction getting
//! its id.  A long transaction keeps its holes open for as long as it runs
//! (up to `--hole-max-secs`, 6 h, a guard against a stuck horizon).

// The release's allocator (feature mimalloc-override, docs/ops.md 11.2).
#[cfg(feature = "mimalloc-override")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use av2_facts::{RawJson, SearchLanded};
use av2_model::{Fingerprint, GraphRead, Move};
use av2_server::follow::{EdgeCheck, Job, ModeB};
use av2_server::mirror::{self, MirrorInput, MirrorOutput, MirrorRules, PosData, PosRef, V1Edge, V1Event};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};
use av2_tools::export::{self, Cols};
use av2_tools::pgdump::{self, Archive};
use av2_tools::{Args, Lat, die, emit};
use csv::StringRecord;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POS_COLS: &[&str] = &[
    "key",
    "fen",
    "eval_cp",
    "status",
    "closure",
    "best_move",
    "expanded",
    "depth_invested",
    "nodes_invested",
    "visits",
    "campaign_id",
    "won_line",
    "last_analysis",
    "time_invested",
    "mate_in",
    "proof",
    "backed_eval",
    "backed_move",
    "backed_nodes",
    "backed_plies",
    "clock_slack",
    "reachable",
    "analysis_passes",
];
const MARK: &str = "__AV2_SECTION__";
/// Gaps wider than this are a sequence jump, not rows in flight.
const MAX_GAP: u64 = 10_000;
const MAX_HOLES: usize = 50_000;
/// Holes asked for again in one poll (the oldest first: they are the ones
/// a poll may give up).
const HOLES_PER_POLL: usize = 5_000;
/// Between `nextval` and the inserting transaction's xid (see the module doc).
const HOLE_GRACE_S: u64 = 10;

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The read position in one v1 table.
#[derive(Clone, Debug, Default)]
struct Tail {
    last: u64,
    /// `(id, unix second first missed, snapshot xmax then)`, oldest first;
    /// xmax 0 = unknown (a cursor from before the horizon rule).
    holes: Vec<(u64, u64, u64)>,
    /// Hybrid: jobs read again until they land, `(id, unix second first
    /// deferred)` (their position was not in v2 yet).
    retry: Vec<(u64, u64)>,
}

/// The poll's snapshot: `(xmin, xmax)` as 64-bit transaction ids.
type Snap = (u64, u64);

impl Tail {
    fn json(&self) -> Value {
        json!({"last": self.last, "holes": self.holes, "retry": self.retry})
    }
    fn from_json(v: &Value) -> Tail {
        Tail {
            last: v["last"].as_u64().unwrap_or(0),
            holes: v["holes"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|h| Some((h.get(0)?.as_u64()?, h.get(1)?.as_u64()?, h.get(2).and_then(Value::as_u64).unwrap_or(0))))
                        .collect()
                })
                .unwrap_or_default(),
            retry: v["retry"]
                .as_array()
                .map(|a| a.iter().filter_map(|h| Some((h.get(0)?.as_u64()?, h.get(1)?.as_u64()?))).collect())
                .unwrap_or_default(),
        }
    }
    /// The holes this poll asks for (the oldest `HOLES_PER_POLL`).
    fn hole_list(&self) -> Option<String> {
        let k = self.holes.len().min(HOLES_PER_POLL);
        (k > 0).then(|| self.holes[..k].iter().map(|h| h.0.to_string()).collect::<Vec<_>>().join(","))
    }
    /// Take note of the ids a poll returned (sorted), under snapshot `snap`
    /// (`None`: unknown); returns how many holes filled.  `max_age` bounds a
    /// hole's life; `legacy_ttl` applies to holes without a recorded xmax.
    fn observe(&mut self, ids: &[u64], now: u64, snap: Option<Snap>, max_age: u64, legacy_ttl: u64) -> u64 {
        let asked = self.holes.len().min(HOLES_PER_POLL);
        let got: HashSet<u64> = ids.iter().copied().collect();
        // Give up the holes this poll asked for and that no running
        // transaction can still fill (see the module doc).
        let (mut i, mut filled) = (0usize, 0u64);
        self.holes.retain(|h| {
            let was_asked = i < asked;
            i += 1;
            if got.contains(&h.0) {
                filled += 1;
                return false;
            }
            let age = now.saturating_sub(h.1);
            if age > max_age {
                return false;
            }
            if h.2 == 0 {
                return age <= legacy_ttl;
            }
            !(was_asked && age >= HOLE_GRACE_S && snap.is_some_and(|(xmin, _)| xmin >= h.2))
        });

        let xmax = snap.map(|s| s.1).unwrap_or(0);
        let mut prev = self.last;
        for &id in ids.iter().filter(|&&id| id > self.last) {
            if id > prev + 1 && id - prev - 1 <= MAX_GAP {
                self.holes.extend((prev + 1..id).map(|h| (h, now, xmax)));
            }
            prev = prev.max(id);
        }
        self.last = prev;
        if self.holes.len() > MAX_HOLES {
            let cut = self.holes.len() - MAX_HOLES;
            self.holes.drain(..cut);
        }
        filled
    }
}

struct Cursor {
    edge: Tail,
    job: Tail,
    event: Tail,
    polls: u64,
}

impl Cursor {
    fn json(&self) -> String {
        json!({"edge": self.edge.json(), "job": self.job.json(), "event": self.event.json(), "polls": self.polls, "at_unix": now_s()})
            .to_string()
    }
    fn parse(s: &str) -> Result<Cursor, String> {
        let v: Value = serde_json::from_str(s).map_err(|e| format!("cursor: {e}"))?;
        Ok(Cursor {
            edge: Tail::from_json(&v["edge"]),
            job: Tail::from_json(&v["job"]),
            event: Tail::from_json(&v["event"]),
            polls: v["polls"].as_u64().unwrap_or(0),
        })
    }
}

/// One `ssh HOST psql` session, kept open across polls (one ssh login and
/// one backend instead of one per poll); reopened after any failure.
struct V1 {
    host: String,
    key: String,
    timeout: Duration,
    /// v1's statement_timeout for every poll statement (`--statement-timeout`, seconds).
    stmt_timeout_s: u64,
    s: Option<Session>,
    pub sessions: u64,
}

struct Session {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    lines: std::sync::mpsc::Receiver<String>,
    stderr: Arc<std::sync::Mutex<String>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl V1 {
    fn open(&self) -> Result<Session, String> {
        let remote = "sudo -u postgres psql -d atomicdb -X -q -v ON_ERROR_STOP=1 -f -";
        // `--host local`: on v1's own box (the on-box shadow, docs/ops.md), the
        // same psql session without ssh.
        let mut cmd = if self.host == "local" {
            let mut c = Command::new("sudo");
            c.args(["-u", "postgres", "psql", "-d", "atomicdb", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-f", "-"]);
            c
        } else {
            let mut c = Command::new("ssh");
            c.args(["-i", &self.key, "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=15", &self.host, remote]);
            c
        };
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("ssh: {e}"))?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut errp = child.stderr.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut r = std::io::BufReader::with_capacity(1 << 20, stdout);
            let mut l = String::new();
            loop {
                l.clear();
                match r.read_line(&mut l) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if tx.send(l.trim_end_matches(['\n', '\r']).to_string()).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        let stderr = Arc::new(std::sync::Mutex::new(String::new()));
        let e2 = stderr.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 4096];
            while let Ok(n) = errp.read(&mut buf) {
                if n == 0 {
                    return;
                }
                let mut s = e2.lock().unwrap();
                s.push_str(&String::from_utf8_lossy(&buf[..n]));
                if s.len() > 8192 {
                    let cut = s.len() - 8192;
                    s.drain(..cut);
                }
            }
        });
        let init = format!(
            "SET statement_timeout = '{}s';\nSET lock_timeout = '1s';\nSET idle_in_transaction_session_timeout = '30s';\nSET default_transaction_read_only = on;\nSET application_name = 'av2-follow';\n",
            self.stmt_timeout_s
        );
        stdin.write_all(init.as_bytes()).map_err(|e| format!("ssh stdin: {e}"))?;
        Ok(Session { child, stdin, lines, stderr })
    }

    /// Run `sql` (sections each ending with [`mark`]) in one read-only
    /// transaction; returns the text of each section.
    fn run(&mut self, sql: &str) -> Result<Vec<String>, String> {
        let r = self.run_once(sql);
        if r.is_err() {
            self.s = None;
        }
        r
    }

    fn run_once(&mut self, sql: &str) -> Result<Vec<String>, String> {
        if self.s.is_none() {
            self.s = Some(self.open()?);
            self.sessions += 1;
        }
        let s = self.s.as_mut().unwrap();
        let want = sql.matches(MARK).count();
        let script = format!("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;\n{sql}COMMIT;\n");
        s.stdin.write_all(script.as_bytes()).and_then(|_| s.stdin.flush()).map_err(|e| format!("ssh stdin: {e}"))?;
        let deadline = Instant::now() + self.timeout;
        let mut parts = Vec::with_capacity(want);
        let mut cur = String::new();
        while parts.len() < want {
            let left = deadline.saturating_duration_since(Instant::now());
            match s.lines.recv_timeout(left) {
                Ok(l) if l == MARK => parts.push(std::mem::take(&mut cur)),
                Ok(l) => {
                    cur.push_str(&l);
                    cur.push('\n');
                }
                Err(e) => {
                    let err = s.stderr.lock().unwrap().trim().to_string();
                    return Err(format!("psql session lost ({e:?}): {err}"));
                }
            }
        }
        Ok(parts)
    }
}

/// End of a section: a one-row `COPY`, so that psql flushes what came before.
fn mark() -> String {
    format!("COPY (SELECT '{MARK}') TO STDOUT;\n")
}
fn sql_quote_keys(keys: &[String]) -> String {
    // Keys are 64 hex characters (checked before use), so no quoting issue.
    keys.iter().map(|k| format!("'{k}'")).collect::<Vec<_>>().join(",")
}

fn is_hex_key(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn poll_sql(c: &Cursor, edges: u64, jobs: u64, events: u64) -> String {
    let pcols: Vec<String> = POS_COLS.iter().map(|c| format!("p.{c}")).collect();
    let pcols = pcols.join(", ");
    let union = |base: &str, t: &Tail, lim: u64| -> String {
        let mut q = format!("(SELECT {base} > {} ORDER BY 1 LIMIT {lim})", t.last);
        // Nothing more of a table that is paused (limit 0); deferred jobs are
        // asked for 1,000 at a time (the oldest first).
        let again: Vec<String> = if lim == 0 {
            Vec::new()
        } else {
            t.hole_list().into_iter().chain(t.retry.iter().take(1_000).map(|r| r.0.to_string())).collect()
        };
        if !again.is_empty() {
            let h = again.join(",");
            let b = base.rsplit_once(" WHERE ").map(|x| x.0).unwrap_or(base);
            let col = base.rsplit_once(" WHERE ").map(|x| x.1).unwrap_or("id");
            q.push_str(&format!(" UNION ALL (SELECT {b} WHERE {col} = ANY('{{{h}}}'::bigint[]))"));
        }
        q
    };
    let mut s = String::new();
    let e = format!(
        "e.id AS e_id, e.move_uci AS e_move, e.child_id AS e_child, e.parent_id AS e_parent, {pcols} FROM atomicdb_edge e LEFT JOIN atomicdb_position p ON p.key = e.child_id WHERE e.id"
    );
    s.push_str(&format!("COPY ({}) TO STDOUT;\n{}", union(&e, &c.edge, edges), mark()));
    // The task row `apply_job` reads, by primary key (mode (b) attributes
    // closures from it).
    let j = "j.id, j.payload, j.created, j.position_id, j.task_id, CASE WHEN t.id IS NULL THEN NULL ELSE json_build_object('source', t.source, 'requested_by', t.requested_by, 'budget_nodes', t.budget_nodes, 'route', t.route, 'then_verify', t.then_verify, 'delivered_by', t.delivered_by, 'engine_sha', t.engine_sha)::text END FROM atomicdb_ingestjob j LEFT JOIN atomicdb_analysistask t ON t.id = j.task_id WHERE j.id";
    s.push_str(&format!("COPY ({}) TO STDOUT;\n{}", union(j, &c.job, jobs), mark()));
    let ev = "id, ts, kind, payload FROM atomicdb_dbevent WHERE id";
    s.push_str(&format!("COPY ({}) TO STDOUT;\n{}", union(ev, &c.event, events), mark()));
    s.push_str(&format!(
        "COPY (SELECT (SELECT max(id) FROM atomicdb_edge), (SELECT max(id) FROM atomicdb_ingestjob), (SELECT max(id) FROM atomicdb_dbevent)) TO STDOUT;\n{}",
        mark()
    ));
    // The transaction's snapshot (repeatable read: the one every query above
    // read through), for the holes.
    s.push_str(&format!(
        "COPY (SELECT pg_snapshot_xmin(pg_current_snapshot()), pg_snapshot_xmax(pg_current_snapshot())) TO STDOUT;\n{}",
        mark()
    ));
    // v1's trusted accounts (a dozen rows).
    s.push_str(&format!("COPY (SELECT username FROM atomicdb_trustedaccount ORDER BY id) TO STDOUT;\n{}", mark()));
    s
}

/// `2026-11-28 10:55:54.683705+00` (or `+01:00`) to unix milliseconds.
fn pg_ts_ms(s: &str) -> Option<i64> {
    let (date, rest) = s.split_once(' ')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let split = rest.rfind(['+', '-'])?;
    let (time, off) = rest.split_at(split);
    let mut t = time.split(':');
    let (hh, mm) = (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?);
    let sec: f64 = t.next()?.parse().ok()?;
    let sign = if off.starts_with('-') { -1 } else { 1 };
    let mut o = off[1..].split(':');
    let oh: i64 = o.next()?.parse().ok()?;
    let om: i64 = o.next().map(|x| x.parse().ok()).unwrap_or(Some(0))?;
    // Days from civil (Howard Hinnant).
    let (yy, mo) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * mo + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hh * 3600 + mm * 60 - sign * (oh * 3600 + om * 60);
    Some(secs * 1000 + (sec * 1000.0).round() as i64)
}

fn pos_data(cols: &Cols, rec: &StringRecord) -> Option<Box<PosData>> {
    let p = export::parse_position(cols, rec).ok()?;
    let ext = p.needs_ext().then_some(p.ext);
    Some(Box::new(PosData {
        fen: p.fen,
        core: p.core,
        ext,
        blobs: [p.analysis.map(String::into_bytes), p.passes.map(String::into_bytes), p.won_line.map(String::into_bytes)],
    }))
}

/// Max ids of the three tables in a dump (the follower's starting point).
fn dump_max_ids(path: &std::path::Path) -> (u64, u64, u64) {
    let mut ar = Archive::open(path).unwrap_or_else(|e| die(&format!("{}: {e}", path.display())));
    ar.locate().unwrap_or_else(|e| die(&e.to_string()));
    let max = |t: &str| -> u64 {
        let mut rows = ar.rows(t).unwrap_or_else(|e| die(&e.to_string()));
        let mut m = 0u64;
        while let Some(l) = rows.next_line().unwrap_or_else(|e| die(&e.to_string())) {
            let id = std::str::from_utf8(pgdump::first_field(l)).ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            m = m.max(id);
        }
        m
    };
    (max("atomicdb_edge"), max("atomicdb_ingestjob"), max("atomicdb_dbevent"))
}

#[derive(Default)]
struct Totals {
    polls: u64,
    failed_polls: u64,
    edge_rows: u64,
    dangling: u64,
    job_rows: u64,
    event_rows: u64,
    holes_filled: u64,
    seeded: u64,
    started: Option<Instant>,
    retry_gave_up: u64,
    out: MirrorOutput,
    bytes: u64,
    sessions: u64,
}

fn main() {
    let a = Args::parse();
    let db = a.path("db");
    let out = a.get("json").map(std::path::PathBuf::from);
    let mut v1 = V1 {
        host: a.s("host", ""),
        key: a.s("ssh-key", ""),
        timeout: Duration::from_secs(a.n("timeout-secs", 60)),
        stmt_timeout_s: a.n("statement-timeout", 5).max(1),
        s: None,
        sessions: 0,
    };
    if v1.host.is_empty() || (v1.key.is_empty() && v1.host != "local") {
        die("--host and --ssh-key are required (or --host local on v1's own box)");
    }
    let (mut lim_e, mut lim_j, mut lim_v) = (a.n("edges", 5000), a.n("jobs", 1000), a.n("events", 5000));
    let poll = Duration::from_millis(a.n("poll-ms", 2000));
    let catchup = Duration::from_millis(a.n("catchup-ms", 250));
    // Edges per poll while the structure copy is far behind (hybrid): each
    // edge reads its child's v1 row, so on a busy disk a smaller batch keeps
    // the poll under --statement-timeout.
    let catchup_edges = a.n("catchup-edges", 12_000).max(100);
    // Positions referenced by v1's live queue (the rows the cut-over imports:
    // pending, leased and cancelled tasks, those completed in the last hour,
    // pending solves) that the store lacks, copied every N seconds (0: off).
    // v1 creates some positions without an edge and with no job yet (a request
    // on a new FEN); the structure copy never sees them, and the queue import
    // refuses rows whose position is missing.
    let queue_positions_every = a.n("queue-positions-secs", 0);
    let mut queue_positions_at: Option<Instant> = None;
    // Holes from a cursor written before the horizon rule keep the old timeout.
    let hole_ttl = a.n("hole-secs", 120);
    let hole_max = a.n("hole-max-secs", 6 * 3600);
    let secs = a.get("secs").map(|_| a.n("secs", 0));
    let report = Duration::from_secs(a.n("report-secs", 60));
    let stop_file = a.get("stop-file").map(std::path::PathBuf::from);
    // One follower per store, whatever launched it.
    let _lock = lock_store(&db).unwrap_or_else(|e| die(&e));
    if let Some(p) = &stop_file
        && p.exists()
    {
        die(&format!("{} exists: remove it to start", p.display()));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = || {
        if !stop.load(Ordering::Relaxed) && stop_file.as_ref().is_some_and(|p| p.exists()) {
            stop.store(true, Ordering::Relaxed);
        }
        stop.load(Ordering::Relaxed)
    };
    // Sleep, waking early for the stop file; true when it is time to stop.
    let nap = |d: Duration| -> bool {
        let end = Instant::now() + d;
        while Instant::now() < end {
            if stopping() {
                return true;
            }
            std::thread::sleep((end - Instant::now()).min(Duration::from_millis(250)));
        }
        stopping()
    };

    let mode = a.s("mode", "hybrid");
    if !["a", "b", "hybrid"].contains(&mode.as_str()) {
        die("--mode: hybrid, b or a");
    }
    let mode_b = mode != "a";
    let hybrid = mode == "hybrid";
    let (last, landed_after) = mirror::last_cursor_and_landed(&db).unwrap_or_else(|e| die(&e));
    let first_start = last.is_none();
    let mut cur = match last {
        Some(c) => Cursor::parse(&c).unwrap_or_else(|e| die(&e)),
        None => {
            let (e, j, v) = match a.get("start-dump") {
                Some(p) => {
                    let (e, j, v) = dump_max_ids(std::path::Path::new(p));
                    // Edges are idempotent: start a little before the dump's last
                    // edge to pick up rows that committed after the snapshot.
                    (e.saturating_sub(a.n("edge-margin", 20_000)), j, v)
                }
                None => (a.n("start-edge", u64::MAX), a.n("start-job", u64::MAX), a.n("start-event", u64::MAX)),
            };
            if e == u64::MAX || j == u64::MAX || v == u64::MAX {
                die("no cursor in the store: give --start-dump FILE or --start-edge/--start-job/--start-event");
            }
            Cursor {
                edge: Tail { last: e, holes: vec![], retry: vec![] },
                job: Tail { last: j, holes: vec![], retry: vec![] },
                event: Tail { last: v, holes: vec![], retry: vec![] },
                polls: 0,
            }
        }
    };
    // Mode (a) only: copy again the edges from N on (edges are idempotent there),
    // e.g. a window that ran in mode (b).
    if let Some(n) = a.get("rewind-edges-to").and_then(|v| v.parse::<u64>().ok())
        && !mode_b
        && n < cur.edge.last
    {
        eprintln!("rewinding the edge cursor from {} to {n}", cur.edge.last);
        cur.edge.last = n;
        cur.edge.holes.clear();
    }
    eprintln!("follow from edge {} job {} event {} (poll {})", cur.edge.last, cur.job.last, cur.event.last, cur.polls);

    let cfg = Config { durable: true, ..Config::default() };
    let store = if a.flag("create") && !db.join("graph").join("ctl").exists() { Store::create(&db, cfg) } else { Store::open(&db, cfg) }
        .unwrap_or_else(|e| die(&e.to_string()));
    let scfg = ServiceConfig {
        max_batch: if mode_b { 64 } else { 4 },
        metrics_addr: a.get("metrics").map(str::to_string),
        // POST /admin/backup on the same listener (docs/ops.md 6).
        backup_root: a.get("backup-root").map(std::path::PathBuf::from),
        ..ServiceConfig::default()
    };
    let mut snapshots = None;
    let mut sink = if mode_b {
        // The writer's state outside the graph: newest snapshot + the frames after it.
        let t = Instant::now();
        let empty_queue: fn() -> av2_queue::QueueState = || av2_queue::QueueState::new(av2_queue::QueueConfig::default());
        let sreader = store.reader();
        let lookup = av2_server::restart::key_lookup(&sreader);
        let st = av2_server::restart::RestartState::load(&db, empty_queue, &lookup).unwrap_or_else(|e| die(&format!("restart state: {e}")));
        eprintln!(
            "restart state at frame {} in {:.1} s ({} pending landings, {} claims)",
            st.seq,
            t.elapsed().as_secs_f64(),
            st.pending.pending.len(),
            st.claim_book.claims.len()
        );
        let mut rules = PipelineRules::with_defaults(store.reader().read(|v| av2_server::pipeline::start_root(v)));
        st.install(&mut rules);
        // The people tables (trust, campaigns, moderation, Alice games): no
        // projection here, so every frame from empty.
        let t = Instant::now();
        let (people, frames) = av2_server::restart::restore_people(&db, None).unwrap_or_else(|e| die(&format!("people tables: {e}")));
        eprintln!("people tables restored from {frames} frames in {:.1} s", t.elapsed().as_secs_f64());
        *rules.people.write().unwrap() = people;
        let svc: Arc<Service<PipelineInput, PipelineOutput>> = Service::start(store, rules, scfg).unwrap_or_else(|e| die(&e.to_string()));
        // The snapshot thread rebuilds its own copy from the log (it never touches the writer).
        let snap_every = Duration::from_secs(a.n("snapshot-secs", 600));
        let st2 =
            av2_server::restart::RestartState::load(&db, empty_queue, &lookup).unwrap_or_else(|e| die(&format!("restart state: {e}")));
        snapshots =
            Some(av2_server::restart::spawn_snapshotter(db.clone(), Some(st2), empty_queue, snap_every, stop.clone(), sreader.clone()));
        if !landed_after.is_empty() {
            eprintln!("{} jobs landed after the newest cursor: not landed again", landed_after.len());
        }
        // v1's deferred climbs still owed at the archive (crate::seeds): at the
        // first start from a dump, before the first job after it lands.
        if first_start
            && !a.flag("no-dump-seeds")
            && let Some(p) = a.get("start-dump")
        {
            let t = Instant::now();
            let mut rows = av2_server::seeds::read_dump(std::path::Path::new(p)).unwrap_or_else(|e| die(&format!("seeds: {e}")));
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
            let (climbs, rep) = av2_server::seeds::merge(&mut rows, now, &lookup);
            let mut failed = 0u64;
            for c in climbs {
                if let Err(e) = svc.submit_wait(PipelineInput::Climb(Box::new(c))) {
                    failed += 1;
                    eprintln!("seed climb: {e}");
                }
            }
            eprintln!(
                "v1 seeds owed at the archive: {} rows, {} climbs ({failed} failed), {} unknown positions, {} unknown keys, {} bad payloads, {:.1} s",
                rep.rows,
                rep.merged,
                rep.unknown_position,
                rep.unknown_keys,
                rep.bad_payload,
                t.elapsed().as_secs_f64()
            );
        }
        let mut m = ModeB::new(svc, a.n("preparers", 6) as usize, landed_after);
        m.hybrid = hybrid;
        Sink::B(Box::new(m))
    } else {
        Sink::A(Service::start(store, MirrorRules, scfg).unwrap_or_else(|e| die(&e.to_string())))
    };
    let reader = sink.reader();
    let shadow = shadow::start(&a, &v1.host, &v1.key, reader.clone());

    let ecols: Vec<String> = ["e_id", "e_move", "e_child", "e_parent"].iter().chain(POS_COLS).map(|s| s.to_string()).collect();
    let ecols = Cols::new(&StringRecord::from(ecols));
    let pcols = Cols::new(&StringRecord::from(POS_COLS.to_vec()));
    let t0 = Instant::now();
    let mut last_report = Instant::now();
    let mut tot = Totals { started: Some(Instant::now()), ..Totals::default() };
    let (mut lat_ssh, mut lat_apply) = (Lat::new(), Lat::new());
    let mut backlog = (0u64, 0u64, 0u64);
    let mut lag_ms: (i64, i64) = (0, 0);
    let mut rec = StringRecord::new();
    let mut scratch = Vec::new();
    let mut exit = "lifetime";
    loop {
        if secs.is_some_and(|s| t0.elapsed().as_secs() >= s) {
            break;
        }
        if stopping() {
            exit = "stop-file";
            break;
        }
        let ts = Instant::now();
        // Hybrid: while the structure copy is far behind, copy edges in larger
        // polls and read no jobs (they would only be deferred).
        let catching = hybrid && backlog.0.saturating_sub(cur.edge.last) > 20_000;
        let (le, lj) = if catching { (lim_e.max(catchup_edges), 0) } else { (lim_e, lim_j) };
        let parts = match v1.run(&poll_sql(&cur, le, lj, lim_v)) {
            Ok(p) if p.len() == 6 => p,
            Ok(p) => {
                tot.failed_polls += 1;
                eprintln!("poll: {} sections instead of 6", p.len());
                nap(poll * 5);
                continue;
            }
            Err(e) => {
                tot.failed_polls += 1;
                eprintln!("poll: {e}");
                nap(poll * 5);
                continue;
            }
        };
        lat_ssh.add(ts.elapsed().as_secs_f64() * 1e3);
        tot.bytes += parts.iter().map(|p| p.len() as u64).sum::<u64>();
        let now = now_s();
        let mut input = MirrorInput::default();

        // Edges, each carrying the rows of whichever end is not in the graph
        // (the child's comes with the edge; missing parents are fetched
        // below), so that every edge kept can be applied on its own.
        let mut eids = Vec::new();
        let mut checks: Vec<EdgeCheck> = Vec::new();
        let mut touched: Vec<String> = Vec::new();
        let mut jobs: Vec<Job> = Vec::new();
        let mut seeds: Vec<String> = Vec::new();
        let mut want_parents: HashSet<String> = HashSet::new();
        for line in parts[0].lines() {
            pgdump::decode_line(line.as_bytes(), &mut rec, &mut scratch).unwrap_or_else(|e| die(&e.to_string()));
            let id: u64 = ecols.get(&rec, "e_id").and_then(|s| s.parse().ok()).unwrap_or_else(|| die("edge id"));
            eids.push(id);
            tot.edge_rows += 1;
            let (Some(mv), Some(ck), Some(pk)) = (
                ecols.get(&rec, "e_move").and_then(|m| Move::parse(m).ok()),
                ecols.get(&rec, "e_child").filter(|k| is_hex_key(k)),
                ecols.get(&rec, "e_parent").filter(|k| is_hex_key(k)),
            ) else {
                tot.dangling += 1;
                continue;
            };
            let (cf, pf) = (Fingerprint::from_hex(ck).unwrap(), Fingerprint::from_hex(pk).unwrap());
            touched.push(pk.to_string());
            if mode_b && !hybrid {
                checks.push(EdgeCheck { id, parent: pf, mv, child: cf });
                continue;
            }
            let (c_in, p_in) = reader.read(|v| (v.lookup(&cf).is_some(), v.lookup(&pf).is_some()));
            let child_data = if c_in { None } else { pos_data(&ecols, &rec) };
            if !c_in && child_data.is_none() {
                // The child row is gone from v1 (or unreadable): skip the edge.
                tot.dangling += 1;
                continue;
            }
            if !p_in {
                want_parents.insert(pk.to_string());
            }
            input.edges.push(V1Edge {
                v1_id: id,
                parent: PosRef { fp: pf, key: pk.to_string(), data: None },
                mv,
                child: PosRef { fp: cf, key: ck.to_string(), data: child_data },
            });
        }
        // Missing parents: most are children of earlier edges of this poll;
        // the others (rare) are fetched by key.
        let mut will_exist: HashSet<Fingerprint> = HashSet::new();
        let mut fetch: Vec<String> = Vec::new();
        for e in &input.edges {
            if want_parents.contains(&e.parent.key)
                && !will_exist.contains(&e.parent.fp)
                && !reader.read(|v| v.lookup(&e.parent.fp).is_some())
            {
                fetch.push(e.parent.key.clone());
            }
            will_exist.insert(e.child.fp);
        }
        fetch.sort();
        fetch.dedup();
        let mut got = std::collections::HashMap::new();
        if !fetch.is_empty() {
            let sql = format!(
                "COPY (SELECT {} FROM atomicdb_position WHERE key = ANY(ARRAY[{}])) TO STDOUT;\n{}",
                POS_COLS.join(", "),
                sql_quote_keys(&fetch),
                mark()
            );
            match v1.run(&sql) {
                Ok(p) if p.len() == 1 => {
                    for line in p[0].lines() {
                        pgdump::decode_line(line.as_bytes(), &mut rec, &mut scratch).unwrap_or_else(|e| die(&e.to_string()));
                        if let (Some(k), Some(d)) = (pcols.get(&rec, "key").map(str::to_string), pos_data(&pcols, &rec)) {
                            got.insert(k, d);
                        }
                    }
                }
                _ => {
                    tot.failed_polls += 1;
                    eprintln!("poll: fetching {} parents failed", fetch.len());
                    nap(poll * 5);
                    continue;
                }
            }
        }
        // Keep, in id order, the edges whose parent will exist when they apply.
        let before = input.edges.len();
        let mut exists: HashSet<Fingerprint> = HashSet::new();
        input.edges.retain_mut(|e| {
            let ok = exists.contains(&e.parent.fp) || reader.read(|v| v.lookup(&e.parent.fp).is_some()) || {
                e.parent.data = got.get(&e.parent.key).cloned();
                e.parent.data.is_some()
            };
            if ok {
                exists.insert(e.parent.fp);
                exists.insert(e.child.fp);
            }
            ok
        });
        tot.dangling += (before - input.edges.len()) as u64; // Jobs.
        let mut jids = Vec::new();
        for line in parts[1].lines() {
            pgdump::decode_line(line.as_bytes(), &mut rec, &mut scratch).unwrap_or_else(|e| die(&e.to_string()));
            let f: Vec<&str> = rec.iter().collect();
            let id: u64 = f[0].parse().unwrap_or_else(|_| die("job id"));
            jids.push(id);
            tot.job_rows += 1;
            let fact = SearchLanded {
                task: f[4].parse().unwrap_or(0),
                position: f[3].to_string(),
                received_unix_ms: pg_ts_ms(f[2]).unwrap_or(0),
                payload: RawJson(f[1].to_string()),
                ..Default::default()
            };
            touched.push(fact.position.clone());
            let retried = cur.job.retry.iter().find(|r| r.0 == id).map(|r| r.1);
            if mode_b {
                let task_row = f.get(5).filter(|s| !s.is_empty()).and_then(|s| serde_json::from_str(s).ok());
                // A job deferred for two minutes while the structure copy is
                // caught up: v1 created its position without an edge (an API
                // seed or request): copy the position itself.
                if retried.is_some_and(|t| now.saturating_sub(t) >= 120)
                    && backlog.0 > 0
                    && backlog.0.saturating_sub(cur.edge.last) < 2_000
                    && is_hex_key(&fact.position)
                {
                    seeds.push(fact.position.clone());
                }
                jobs.push(Job { id, fact: fact.clone(), task_row });
            }
            if retried.is_none() {
                input.landings.push(fact);
            }
            if let Some(ms) = pg_ts_ms(f[2]) {
                lag_ms.0 = now as i64 * 1000 - ms;
            }
        }
        // Events.
        let mut vids = Vec::new();
        for line in parts[2].lines() {
            pgdump::decode_line(line.as_bytes(), &mut rec, &mut scratch).unwrap_or_else(|e| die(&e.to_string()));
            let f: Vec<&str> = rec.iter().collect();
            let id: u64 = f[0].parse().unwrap_or_else(|_| die("event id"));
            vids.push(id);
            tot.event_rows += 1;
            let payload = if f[3].is_empty() { "null" } else { f[3] };
            input.events.push(V1Event {
                id,
                json: format!("{{\"id\":{id},\"ts\":{},\"kind\":{},\"payload\":{payload}}}", json!(f[1]), json!(f[2])),
            });
            if let Some(ms) = pg_ts_ms(f[1]) {
                lag_ms.1 = now as i64 * 1000 - ms;
            }
        }
        if let Some(l) = parts[3].lines().next() {
            let m: Vec<u64> = l.split('\t').map(|x| x.parse().unwrap_or(0)).collect();
            if m.len() == 3 {
                backlog = (m[0], m[1], m[2]);
            }
        }
        let full = catching
            || eids.iter().filter(|&&i| i > cur.edge.last).count() as u64 >= le
            || (lj > 0 && jids.iter().filter(|&&i| i > cur.job.last).count() as u64 >= lj)
            || vids.iter().filter(|&&i| i > cur.event.last).count() as u64 >= lim_v;
        let mut next = Cursor { edge: cur.edge.clone(), job: cur.job.clone(), event: cur.event.clone(), polls: cur.polls + 1 };
        eids.sort_unstable();
        jids.sort_unstable();
        vids.sort_unstable();
        let snap: Option<Snap> = parts[4].lines().next().and_then(|l| {
            let mut it = l.split('\t').map(|x| x.trim().parse::<u64>().ok());
            Some((it.next()??, it.next()??))
        });
        tot.holes_filled += next.edge.observe(&eids, now, snap, hole_max, hole_ttl)
            + next.job.observe(&jids, now, snap, hole_max, hole_ttl)
            + next.event.observe(&vids, now, snap, hole_max, hole_ttl);
        if hybrid && !seeds.is_empty() {
            seeds.sort();
            seeds.dedup();
            seeds.retain(|k| !reader.read(|v| v.lookup(&Fingerprint::from_hex(k).unwrap()).is_some()));
            if !seeds.is_empty() {
                let sql = format!(
                    "COPY (SELECT {} FROM atomicdb_position WHERE key = ANY(ARRAY[{}])) TO STDOUT;\n{}",
                    POS_COLS.join(", "),
                    sql_quote_keys(&seeds),
                    mark()
                );
                if let Ok(p) = v1.run(&sql)
                    && p.len() == 1
                {
                    for line in p[0].lines() {
                        pgdump::decode_line(line.as_bytes(), &mut rec, &mut scratch).unwrap_or_else(|e| die(&e.to_string()));
                        if let (Some(k), Some(d)) = (pcols.get(&rec, "key").map(str::to_string), pos_data(&pcols, &rec)) {
                            input.positions.push(PosRef { fp: Fingerprint::from_hex(&k).unwrap(), key: k, data: Some(d) });
                            tot.seeded += 1;
                        }
                    }
                }
            }
        }
        if hybrid
            && queue_positions_every > 0
            && !catching
            && queue_positions_at.is_none_or(|t| t.elapsed().as_secs() >= queue_positions_every)
        {
            queue_positions_at = Some(Instant::now());
            let sql = format!(
                "COPY (SELECT DISTINCT position_id FROM atomicdb_analysistask WHERE state IN ('PENDING', 'LEASED', 'CANCELLED') OR (state = 'COMPLETED' AND completed >= now() - interval '1 hour') UNION SELECT position_id FROM atomicdb_solvetask WHERE state IN ('PENDING', 'LEASED')) TO STDOUT;\n{}",
                mark()
            );
            match v1.run(&sql) {
                Ok(p) if p.len() == 1 => {
                    let mut queued: HashSet<Fingerprint> = input.positions.iter().map(|p| p.fp).collect();
                    queued.extend(input.edges.iter().map(|e| e.child.fp));
                    let mut missing: Vec<String> = p[0]
                        .lines()
                        .map(str::trim)
                        .filter(|k| is_hex_key(k))
                        .filter(|k| {
                            let fp = Fingerprint::from_hex(k).unwrap();
                            !queued.contains(&fp) && !reader.read(|v| v.lookup(&fp).is_some())
                        })
                        .map(str::to_string)
                        .collect();
                    missing.sort();
                    missing.dedup();
                    let mut copied = 0usize;
                    for chunk in missing.chunks(2_000) {
                        let sql = format!(
                            "COPY (SELECT {} FROM atomicdb_position WHERE key = ANY(ARRAY[{}])) TO STDOUT;\n{}",
                            POS_COLS.join(", "),
                            sql_quote_keys(chunk),
                            mark()
                        );
                        match v1.run(&sql) {
                            Ok(p) if p.len() == 1 => {
                                for line in p[0].lines() {
                                    pgdump::decode_line(line.as_bytes(), &mut rec, &mut scratch).unwrap_or_else(|e| die(&e.to_string()));
                                    if let (Some(k), Some(d)) = (pcols.get(&rec, "key").map(str::to_string), pos_data(&pcols, &rec)) {
                                        input.positions.push(PosRef { fp: Fingerprint::from_hex(&k).unwrap(), key: k, data: Some(d) });
                                        copied += 1;
                                    }
                                }
                            }
                            _ => eprintln!("queue positions: fetching {} rows failed", chunk.len()),
                        }
                    }
                    if !missing.is_empty() {
                        tot.seeded += copied as u64;
                        eprintln!("queue positions: {} referenced by v1's queue and missing here, {copied} copied", missing.len());
                    }
                }
                _ => eprintln!("queue positions: the key query failed"),
            }
        }
        input.cursor = next.json();
        let trusted: Vec<String> = parts[5].lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        let ta = Instant::now();
        let (mut gave_up, mut retry_next) = (0u64, next.job.retry.clone());
        let applied = match &mut sink {
            Sink::A(svc) => svc.submit_wait(input).map(|ack| {
                let o = ack.output;
                tot.out.positions_created += o.positions_created;
                tot.out.edges_added += o.edges_added;
                tot.out.edges_present += o.edges_present;
                tot.out.duplicate_moves += o.duplicate_moves;
            }),
            Sink::B(m) if hybrid => m.sync_trusted(&trusted).and_then(|_| {
                // The structure (with the jobs and events as facts) first, the
                // landings, then the cursor.
                input.cursor.clear();
                let landed_or_retried: HashSet<u64> = jobs.iter().map(|j| j.id).collect();
                let mut make_cursor = |deferred: &[u64]| {
                    // Deferred jobs are read again; the others leave the list
                    // (landed), and an hour is the limit.
                    let mut c = Cursor { edge: next.edge.clone(), job: next.job.clone(), event: next.event.clone(), polls: next.polls };
                    let keep: HashSet<u64> = deferred.iter().copied().collect();
                    let first: std::collections::HashMap<u64, u64> = cur.job.retry.iter().copied().collect();
                    c.job.retry.retain(|r| !landed_or_retried.contains(&r.0) || keep.contains(&r.0));
                    for &d in deferred {
                        if !c.job.retry.iter().any(|r| r.0 == d) {
                            c.job.retry.push((d, *first.get(&d).unwrap_or(&now)));
                        }
                    }
                    let before = c.job.retry.len();
                    c.job.retry.retain(|r| now.saturating_sub(r.1) < 3_600);
                    gave_up += (before - c.job.retry.len()) as u64;
                    retry_next = c.job.retry.clone();
                    av2_facts::Fact::Opaque(av2_facts::Opaque { kind: mirror::CURSOR_KIND.into(), data: RawJson(c.json()) })
                };
                m.apply_hybrid(std::mem::take(&mut input), &jobs, Vec::new(), &mut make_cursor).map(|_| ())
            }),
            Sink::B(m) => m.sync_trusted(&trusted).and_then(|_| {
                // The same facts mode (a) logs, the cursor last.
                let mut facts: Vec<av2_facts::Fact> = input.landings.iter().cloned().map(av2_facts::Fact::SearchLanded).collect();
                for ev in &input.events {
                    facts.push(av2_facts::Fact::Opaque(av2_facts::Opaque {
                        kind: mirror::EVENT_KIND.into(),
                        data: RawJson(ev.json.clone()),
                    }));
                }
                let c = input.cursor.clone();
                m.apply_poll(&jobs, facts, checks, &mut |_| {
                    av2_facts::Fact::Opaque(av2_facts::Opaque { kind: mirror::CURSOR_KIND.into(), data: RawJson(c.clone()) })
                })
                .map(|_| ())
            }),
        };
        match applied {
            Ok(()) => {
                shadow::applied(&shadow, if shadow.is_some() { touched } else { Vec::new() }, &next, now);
                lat_apply.add(ta.elapsed().as_secs_f64() * 1e3);
                tot.polls += 1;
                tot.retry_gave_up += gave_up;
                cur = next;
                cur.job.retry = retry_next;
            }
            Err(e) => {
                tot.failed_polls += 1;
                eprintln!("apply: {e}");
                if let Some(why) = sink.failure() {
                    // The writer stopped after a failed commit: exit so that the
                    // supervisor restarts us (recovery decides from the disk).
                    eprintln!("writer stopped ({why}): exiting for a restart");
                    exit = "writer-failed";
                    break;
                }
                if e.contains("frame too large") {
                    // One poll's frame over the log's limit: smaller polls.
                    (lim_e, lim_j, lim_v) = ((lim_e / 2).max(100), (lim_j / 2).max(20), (lim_v / 2).max(100));
                    eprintln!("poll too large for one frame: limits now {lim_e}/{lim_j}/{lim_v}");
                    continue;
                }
                nap(poll * 5);
                continue;
            }
        }
        if last_report.elapsed() >= report {
            last_report = Instant::now();
            tot.sessions = v1.sessions;
            emit(&out, &status_line(&cur, &tot, backlog, lag_ms, &mut lat_ssh, &mut lat_apply, t0));
            if let Sink::B(m) = &sink {
                emit(&out, &mode_b_line(m, &tot, &cur));
            }
        }
        nap(if full { catchup } else { poll });
    }
    tot.sessions = v1.sessions;
    emit(&out, &status_line(&cur, &tot, backlog, lag_ms, &mut lat_ssh, &mut lat_apply, t0));
    if let Sink::B(m) = &sink {
        emit(&out, &mode_b_line(m, &tot, &cur));
    }
    stop.store(true, Ordering::Relaxed);
    shadow::stop(&shadow);
    eprintln!("stopping ({exit}) after poll {}", cur.polls);
    sink.shutdown();
    if let Some(h) = snapshots {
        // A last snapshot at the final frame.
        let _ = h.join();
    }
    if exit == "writer-failed" {
        std::process::exit(3);
    }
}

/// The shadow thread (`--shadow-out`, feature `shadow`): a no-op without the
/// feature, an error if the flag is given without it.
mod shadow {
    use super::{Cursor, Tail};
    use av2_tools::{Args, die};
    #[cfg(feature = "shadow")]
    use std::sync::Arc;

    #[cfg(feature = "shadow")]
    pub type Handle = Option<Arc<av2_shadow::live::Feed>>;
    #[cfg(not(feature = "shadow"))]
    pub type Handle = Option<()>;

    /// The start position's key (the default root of the main lines).
    #[cfg(feature = "shadow")]
    const START_FEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq -";

    #[cfg(feature = "shadow")]
    pub fn start(a: &Args, host: &str, key: &str, reader: av2_store::Reader) -> Handle {
        let out = std::path::PathBuf::from(a.get("shadow-out")?);
        let roots: Vec<String> = match a.get("shadow-roots") {
            Some(r) => r.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
            None => vec![av2_model::key::Key::of_canonical_fen(START_FEN).to_hex()],
        };
        let pass = av2_shadow::pass::Config {
            out: out.clone(),
            fixed: Vec::new(),
            random: a.n("shadow-random", 1000) as usize,
            touched: a.n("shadow-touched", 2000) as usize,
            parents: a.n("shadow-parents", 500) as usize,
            roots,
            main_line_plies: a.n("shadow-plies", 40) as usize,
            bodies: a.n("shadow-bodies", 120) as usize,
            seed: a.n("shadow-seed", 1),
            settle_secs: a.n("shadow-settle-secs", 600),
            max_attempts: 4,
        };
        let every = a.n("shadow-every-secs", 720);
        if !(60..=86_400).contains(&every) {
            die("--shadow-every-secs: between 60 and 86400");
        }
        let cfg = av2_shadow::live::LiveConfig {
            pass,
            every: std::time::Duration::from_secs(every),
            first_after: std::time::Duration::from_secs(a.n("shadow-first-secs", 300)),
            v1_host: host.to_string(),
            ssh_key: key.to_string(),
            v1_api: a.get("shadow-api").map(str::to_string),
            api_rate: a.f("shadow-api-rate", av2_shadow::v1::PRODUCTION_RATE),
            backup_window: true,
            keep_days: a.n("shadow-keep-days", av2_shadow::files::KEEP_DAYS),
        };
        let feed = av2_shadow::live::Feed::new();
        av2_shadow::live::spawn(cfg, reader, feed.clone()).unwrap_or_else(|e| die(&format!("shadow thread: {e}")));
        eprintln!("shadow: a pass every {every} s into {}", out.display());
        Some(feed)
    }

    #[cfg(not(feature = "shadow"))]
    pub fn start(a: &Args, _host: &str, _key: &str, _reader: av2_store::Reader) -> Handle {
        if a.get("shadow-out").is_some() {
            die("--shadow-out needs a build with --features shadow");
        }
        None
    }

    /// What the follower has applied in a table: everything up to the first
    /// hole (a row still missing below `last`).
    #[cfg_attr(not(feature = "shadow"), allow(dead_code))]
    fn applied_upto(t: &Tail) -> u64 {
        t.holes.iter().map(|h| h.0.saturating_sub(1)).min().unwrap_or(t.last).min(t.last)
    }

    #[cfg(feature = "shadow")]
    pub fn applied(h: &Handle, touched: Vec<String>, c: &Cursor, now: u64) {
        if let Some(feed) = h {
            let ids = av2_shadow::obs::Ids {
                edge: applied_upto(&c.edge),
                job: applied_upto(&c.job),
                event: applied_upto(&c.event),
                at_unix: now,
            };
            feed.applied(touched.iter().map(String::as_str), ids);
        }
    }

    #[cfg(not(feature = "shadow"))]
    pub fn applied(_h: &Handle, _touched: Vec<String>, _c: &Cursor, _now: u64) {}

    #[cfg(feature = "shadow")]
    pub fn stop(h: &Handle) {
        if let Some(feed) = h {
            feed.stop();
        }
    }

    #[cfg(not(feature = "shadow"))]
    pub fn stop(_h: &Handle) {}

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn applied_stops_at_the_first_hole() {
            assert_eq!(applied_upto(&Tail { last: 10, holes: vec![], retry: vec![] }), 10);
            assert_eq!(applied_upto(&Tail { last: 10, holes: vec![(7, 0, 0), (9, 0, 0)], retry: vec![] }), 6);
        }
    }
}

/// Where a poll goes: the mirror (mode a) or the real pipeline (mode b).
enum Sink {
    A(Arc<Service<MirrorInput, MirrorOutput>>),
    B(Box<ModeB>),
}

impl Sink {
    fn reader(&self) -> av2_store::Reader {
        match self {
            Sink::A(s) => s.reader(),
            Sink::B(m) => m.svc.reader(),
        }
    }
    fn failure(&self) -> Option<String> {
        match self {
            Sink::A(s) => s.failure(),
            Sink::B(m) => m.svc.failure(),
        }
    }
    fn shutdown(self) {
        match self {
            Sink::A(s) => drop(s.shutdown()),
            Sink::B(m) => {
                let svc = m.svc.clone();
                drop(m);
                drop(svc.shutdown());
            }
        }
    }
}

fn mode_b_line(m: &ModeB, t: &Totals, cur: &Cursor) -> String {
    let c = &m.counts;
    json!({
        "stage": "follow_b", "landed": c.landed, "already_closed": c.already_closed, "rejected": c.rejected,
        "skipped_landed": c.skipped_landed, "unknown_position": c.unknown_position, "prepare_failed": c.prepare_failed,
        "edges_checked": c.edges_checked, "edges_present": c.edges_present, "edges_missing_parent": c.edges_missing_parent,
        "edges_missing_child": c.edges_missing_child, "edges_missing_edge": c.edges_missing_edge, "trust_added": c.trust_added,
        "mirror_positions": c.mirror_positions, "mirror_edges_added": c.mirror_edges_added, "mirror_edges_present": c.mirror_edges_present,
        "struct_compared": c.struct_compared, "struct_v2_only": c.struct_v2_only, "struct_v1_only": c.struct_v1_only,
        "struct_key_mismatch": c.struct_key_mismatch,
        "ms_mirror": c.ms_mirror, "ms_prepare": c.ms_prepare, "ms_land": c.ms_land, "ms_facts": c.ms_facts,
        "deferred": c.deferred, "retry_open": cur.job.retry.len(), "retry_gave_up": t.retry_gave_up, "seeded": t.seeded,
        "prep_ms_p50": m.prep_pct(50.0), "prep_ms_p99": m.prep_pct(99.0), "landed_per_s": (c.landed as f64 / t.started.map(|s| s.elapsed().as_secs_f64()).unwrap_or(1.0).max(1.0) * 100.0).round() / 100.0,
        "prep_jobs": c.prep_jobs, "prep_steps": c.prep_steps, "prep_exhausted": c.prep_exhausted, "prep_ms_total": c.prep_ms_total,
        "prep_buckets_10ms_100ms_1s_more": c.prep_buckets, "prep_jobs_with_steps": c.prep_jobs_with_steps, "prep_ms_with_steps": c.prep_ms_with_steps,
    })
    .to_string()
}

fn status_line(
    c: &Cursor,
    t: &Totals,
    backlog: (u64, u64, u64),
    lag_ms: (i64, i64),
    ssh: &mut Lat,
    apply: &mut Lat,
    t0: Instant,
) -> String {
    format!(
        "{{\"stage\":\"follow\",\"secs\":{:.0},\"polls\":{},\"failed_polls\":{},\"edge_rows\":{},\"job_rows\":{},\"event_rows\":{},\"dangling\":{},\"positions_created\":{},\"edges_added\":{},\"edges_present\":{},\"duplicate_moves\":{},\"holes\":[{},{},{}],\"holes_filled\":{},\"cursor\":[{},{},{}],\"behind_ids\":[{},{},{}],\"lag_ms_job\":{},\"lag_ms_event\":{},\"mb_read\":{:.1},\"ssh_sessions\":{},\"poll_ms\":{},\"apply_ms\":{}}}",
        t0.elapsed().as_secs_f64(),
        t.polls,
        t.failed_polls,
        t.edge_rows,
        t.job_rows,
        t.event_rows,
        t.dangling,
        t.out.positions_created,
        t.out.edges_added,
        t.out.edges_present,
        t.out.duplicate_moves,
        c.edge.holes.len(),
        c.job.holes.len(),
        c.event.holes.len(),
        t.holes_filled,
        c.edge.last,
        c.job.last,
        c.event.last,
        backlog.0.saturating_sub(c.edge.last),
        backlog.1.saturating_sub(c.job.last),
        backlog.2.saturating_sub(c.event.last),
        lag_ms.0,
        lag_ms.1,
        t.bytes as f64 / 1e6,
        t.sessions,
        ssh.json(),
        apply.json()
    )
}

/// An exclusive lock on `DIR/follow.lock` for the life of the process
/// (Windows: opened without sharing; elsewhere only a pid note).
fn lock_store(db: &std::path::Path) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(db).map_err(|e| e.to_string())?;
    let p = db.join("follow.lock");
    let mut o = std::fs::OpenOptions::new();
    o.create(true).truncate(false).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(0);
    }
    let mut f = o.open(&p).map_err(|e| format!("{} is held by another follower ({e})", p.display()))?;
    let _ = f.set_len(0);
    let _ = writeln!(f, "{}", std::process::id());
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_postgres_timestamps() {
        assert_eq!(pg_ts_ms("1970-01-01 00:00:01+00"), Some(1000));
        assert_eq!(pg_ts_ms("2026-11-28 10:55:54.683705+00"), Some(1_795_863_354_684));
        assert_eq!(pg_ts_ms("2026-11-28 11:55:54.683705+01:00"), Some(1_795_863_354_684));
    }

    #[test]
    fn tracks_holes() {
        const MAX: u64 = 6 * 3600;
        let mut t = Tail { last: 10, holes: vec![], retry: vec![] };
        // Seen under a snapshot whose xmax is 500.
        t.observe(&[11, 14, 15], 100, Some((480, 500)), MAX, 120);
        assert_eq!((t.last, t.holes.iter().map(|h| h.0).collect::<Vec<_>>()), (15, vec![12, 13]));
        assert_eq!(t.observe(&[13, 16], 200, Some((490, 510)), MAX, 120), 1, "13 committed late");
        assert_eq!(t.holes, vec![(12, 100, 500)]);
        // A transaction older than 500 is still running (xmin 499): 12 stays,
        // however long that takes.
        t.observe(&[], 4000, Some((499, 600)), MAX, 120);
        assert_eq!(t.holes.len(), 1);
        // Every transaction older than 500 has ended and this poll asked for
        // 12 without getting it: it never will.
        t.observe(&[], 4001, Some((500, 600)), MAX, 120);
        assert!(t.holes.is_empty());
        // The grace after a hole is first seen (nextval before the xid).
        t.observe(&[17, 19], 5000, Some((600, 700)), MAX, 120);
        t.observe(&[], 5005, Some((800, 900)), MAX, 120);
        assert_eq!(t.holes.len(), 1);
        t.observe(&[], 5011, Some((800, 900)), MAX, 120);
        assert!(t.holes.is_empty());
        // A hole from an old cursor (no xmax) keeps the old timeout.
        let mut old = Tail { last: 30, holes: vec![(29, 100, 0)], retry: vec![] };
        old.observe(&[], 200, Some((1000, 1001)), MAX, 120);
        assert_eq!(old.holes.len(), 1);
        old.observe(&[], 300, Some((1000, 1001)), MAX, 120);
        assert!(old.holes.is_empty());
        // A stuck horizon cannot keep a hole past the ceiling.
        let mut stuck = Tail { last: 40, holes: vec![(39, 0, 50)], retry: vec![] };
        stuck.observe(&[], MAX + 1, Some((10, 60)), MAX, 120);
        assert!(stuck.holes.is_empty());
        t.observe(&[100_000], 9000, Some((900, 950)), MAX, 120);
        assert!(t.holes.is_empty(), "a sequence jump is not a hole");
    }

    #[test]
    fn asks_for_the_oldest_holes_and_gives_up_only_those() {
        let mut t = Tail { last: 0, holes: (1..=HOLES_PER_POLL as u64 + 10).map(|h| (h, 0, 5)).collect(), retry: vec![] };
        t.last = HOLES_PER_POLL as u64 + 20;
        let asked = t.hole_list().unwrap();
        assert!(asked.starts_with("1,") && asked.split(',').count() == HOLES_PER_POLL);
        t.observe(&[], 100, Some((10, 20)), 6 * 3600, 120);
        assert_eq!(t.holes.len(), 10, "the holes not asked for this time stay");
    }
}
