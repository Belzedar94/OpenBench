//! The open positions with 7 to 10 men that our own tables decide (`av2_tb::sure`;
//! Max's idea, 29-Dec-2026).  From then on the tables close such a position
//! when it is asked for, as Syzygy does; this pass closes the ones that are
//! open already.  By hand: `POST /admin/own-tables[?dry_run=1][&pause_ms=N]`
//! reads the FENs, one a line, of [`LIST`] in the tables' directory.  The
//! list only says where to look: the tables decide.  A run reads the
//! directory again first, so a new table needs no restart.

use super::{Ctx, JobMetrics, MaintInput, MaintOutput};
use av2_model::{Key, PosId};
use av2_prepare::tb::{PreparedTb, ServerTables};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The list's name in the tables' directory.
pub const LIST: &str = "positions.txt";
/// Positions of one read, and of one write.
const READ: usize = 512;
const BATCH: usize = 8;
/// The pause after a write unless `pause_ms` says another.
const PAUSE_MS: u64 = 50;

pub struct OwnTables {
    tables: Arc<ServerTables>,
    list: PathBuf,
    running: AtomicBool,
}

impl OwnTables {
    pub fn new(tables: Arc<ServerTables>, list: PathBuf) -> OwnTables {
        OwnTables { tables, list, running: AtomicBool::new(false) }
    }

    pub fn run(&self, ctx: &Ctx, dry_run: bool, pause: Duration) -> Result<Value, String> {
        let tables = match &self.tables.own {
            Some(own) => own.reload().map_err(|e| format!("the tables: {e}"))?,
            None => 0,
        };
        let text = std::fs::read_to_string(&self.list).map_err(|e| format!("{}: {e}", self.list.display()))?;
        let fens: Vec<&str> = text.lines().map(|l| l.split(';').next().unwrap_or("").trim()).filter(|l| !l.is_empty()).collect();
        let (mut missing, mut closed, mut unknown, mut to_close, mut written) = (0u64, 0u64, 0u64, 0u64, 0u64);
        for part in fens.chunks(READ) {
            // The read may run again: it starts from nothing each time.
            let mut found: Vec<(Option<PosId>, bool, String)> = Vec::new();
            ctx.host.read(&mut |g| {
                found.clear();
                for fen in part {
                    let id = g.lookup(&Key::of_canonical_fen(fen).fingerprint());
                    let is = id.filter(|i| g.fen(*i).as_deref() == Some(*fen));
                    found.push((is, is.is_some_and(|i| g.core(i).is_open()), fen.to_string()));
                }
            });
            let mut rows: Vec<(PosId, PreparedTb)> = Vec::new();
            for (id, open, fen) in found {
                match id {
                    None => missing += 1,
                    Some(_) if !open => closed += 1,
                    Some(id) => match self.tables.prepare_server_tb_closure(&fen, true, &mut Vec::new()) {
                        Some(p) => rows.push((id, p)),
                        None => unknown += 1,
                    },
                }
            }
            to_close += rows.len() as u64;
            if dry_run {
                continue;
            }
            for w in rows.chunks(BATCH) {
                if ctx.stopping() {
                    return Err(format!("stopped after {written} closed"));
                }
                match ctx.submit(MaintInput::OwnTables { now: ctx.host.now_ms(), rows: w.to_vec() })? {
                    MaintOutput::OwnTables(k) => written += k,
                    other => return Err(format!("unexpected output {other:?}")),
                }
                std::thread::sleep(pause);
            }
        }
        ctx.metrics.checked.inc(fens.len() as u64);
        ctx.metrics.written.inc(written);
        Ok(json!({"dry_run": dry_run, "tables": tables, "listed": fens.len(), "not_in_the_tree": missing, "closed_before": closed,
            "tables_do_not_know": unknown, "to_close": to_close, "closed_now": written}))
    }
}

/// `POST /admin/own-tables[?dry_run=1][&pause_ms=N]`; `?status=1`: the last run.
pub fn admin(
    job: &Arc<OwnTables>,
    host: &Arc<dyn super::Host>,
    stop: &Arc<AtomicBool>,
    metrics: &Arc<JobMetrics>,
    query: &str,
) -> Result<Value, (u16, String)> {
    let value = |k: &str| query.split('&').filter_map(|q| q.split_once('=')).find(|q| q.0 == k).map(|q| q.1);
    if value("status") == Some("1") {
        let last = metrics.last_summary.lock().unwrap().clone();
        return Ok(json!({"running": job.running.load(Ordering::Relaxed), "last": last}));
    }
    let pause = match value("pause_ms").map(str::parse::<u64>) {
        None => PAUSE_MS,
        Some(Ok(n)) if n <= 60_000 => n,
        _ => return Err((400, "pause_ms: 0 to 60000".into())),
    };
    if job.running.swap(true, Ordering::SeqCst) {
        return Err((409, "a run is going on".into()));
    }
    let (dry_run, j, host, stop, m) = (value("dry_run") == Some("1"), job.clone(), host.clone(), stop.clone(), metrics.clone());
    let spawned = std::thread::Builder::new().name("av2-maint-own-tb".into()).spawn(move || {
        m.running.store(true, Ordering::Relaxed);
        m.last_start_ms.store(host.now_ms().max(0) as u64, Ordering::Relaxed);
        let t = Instant::now();
        let r = j.run(&Ctx { host: &*host, stop: &stop, metrics: &m }, dry_run, Duration::from_millis(pause));
        m.last_seconds_ms.store(t.elapsed().as_millis() as u64, Ordering::Relaxed);
        m.running.store(false, Ordering::Relaxed);
        m.runs.inc(1);
        let s = r.map(|v| v.to_string()).unwrap_or_else(|e| {
            m.failures.inc(1);
            format!("failed: {e}")
        });
        eprintln!("av2-server: maintenance own_tables: {s}");
        *m.last_summary.lock().unwrap() = s;
        j.running.store(false, Ordering::SeqCst);
    });
    if let Err(e) = spawned {
        job.running.store(false, Ordering::SeqCst);
        return Err((500, format!("could not start the run: {e}")));
    }
    Ok(json!({"started": true, "dry_run": dry_run}))
}
