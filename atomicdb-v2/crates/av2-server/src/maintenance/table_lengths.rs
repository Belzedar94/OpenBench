//! The mate lengths of the positions that the tables closed before the server
//! had the length tables (`av2_tb::varibases`; jean, 27-Dec-2026).  Once, by hand:
//! `POST /admin/table-lengths[?dry_run=1]`.  Every position is read, so not at
//! a busy hour.  The writer sets a length only while the position is still
//! closed by the tables, then climbs, so the positions before it get theirs.

use super::{Ctx, JobMetrics, MaintInput, MaintOutput};
use av2_model::{Closure, GraphRead, Status};
use av2_tb::varibases::Lengths;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Positions of one write.
const BATCH: usize = 64;

pub struct TableLengths {
    tables: Arc<Lengths>,
    running: Arc<AtomicBool>,
}

/// The length the tables give a position they closed; `Err` when they do not
/// agree on who wins.
fn length(t: &Lengths, fen: &str, status: Status) -> Option<Result<u16, ()>> {
    let n = t.mate(fen)?;
    let mover = if fen.split_whitespace().nth(1) == Some("w") { Status::WhiteWin } else { Status::BlackWin };
    Some(if (n % 2 == 1) == (status == mover) { Ok(n) } else { Err(()) })
}

impl TableLengths {
    pub fn new(tables: Arc<Lengths>) -> TableLengths {
        TableLengths { tables, running: Arc::default() }
    }

    pub fn run(&self, ctx: &Ctx, dry_run: bool) -> Result<Value, String> {
        let t = &self.tables;
        let found = super::scan(ctx.host, 0, u64::MAX, |g: &dyn GraphRead, id| {
            let c = g.core(id);
            if c.closure() != Closure::Tb || !matches!(c.status(), Status::WhiteWin | Status::BlackWin) {
                return None;
            }
            length(t, &g.fen(id)?, c.status()).map(|n| (id, c.mate(), n))
        });
        let wrong = found.iter().filter(|r| r.2.is_err()).count();
        let had = found.iter().filter(|r| r.1.is_some()).count();
        let rows: Vec<_> = found.iter().filter_map(|r| Some((r.0, r.2.ok()?)).filter(|x| r.1 != Some(x.1))).collect();
        let mut written = 0;
        if !dry_run {
            for part in rows.chunks(BATCH) {
                if ctx.stopping() {
                    return Err(format!("stopped after {written} of {}", rows.len()));
                }
                match ctx.submit(MaintInput::TableLengths { now: ctx.host.now_ms(), rows: part.to_vec() })? {
                    MaintOutput::Lengths(k) => written += k,
                    other => return Err(format!("unexpected output {other:?}")),
                }
            }
            ctx.metrics.written.inc(written);
        }
        ctx.metrics.checked.inc(found.len() as u64);
        Ok(
            json!({"dry_run": dry_run, "in_the_tables": found.len(), "another_winner": wrong, "had_a_length": had, "to_write": rows.len(), "written": written}),
        )
    }
}

/// `POST /admin/table-lengths[?dry_run=1]`; `?status=1`: the last run.
pub fn admin(
    job: &Arc<TableLengths>,
    host: &Arc<dyn super::Host>,
    stop: &Arc<AtomicBool>,
    metrics: &Arc<JobMetrics>,
    query: &str,
) -> Result<Value, (u16, String)> {
    let j = job.clone();
    once("table_lengths", &job.running, Box::new(move |ctx, dry_run| j.run(ctx, dry_run)), host, stop, metrics, query)
}

pub type Run = Box<dyn FnOnce(&Ctx, bool) -> Result<Value, String> + Send>;

/// The door of a pass run by hand, on a thread of its own: `?dry_run=1`,
/// `?status=1` for the last run; 409 while one is going on.
pub fn once(
    name: &'static str,
    running: &Arc<AtomicBool>,
    run: Run,
    host: &Arc<dyn super::Host>,
    stop: &Arc<AtomicBool>,
    metrics: &Arc<JobMetrics>,
    query: &str,
) -> Result<Value, (u16, String)> {
    let has = |k: &str| query.split('&').any(|q| q == k);
    if has("status=1") {
        let last = metrics.last_summary.lock().unwrap().clone();
        return Ok(json!({"running": running.load(Ordering::Relaxed), "last": last}));
    }
    if running.swap(true, Ordering::SeqCst) {
        return Err((409, "a run is going on".into()));
    }
    let (dry_run, busy, host, stop, m) = (has("dry_run=1"), running.clone(), host.clone(), stop.clone(), metrics.clone());
    let spawned = std::thread::Builder::new().name("av2-maint-lengths".into()).spawn(move || {
        m.running.store(true, Ordering::Relaxed);
        m.last_start_ms.store(host.now_ms().max(0) as u64, Ordering::Relaxed);
        let t = Instant::now();
        let r = run(&Ctx { host: &*host, stop: &stop, metrics: &m }, dry_run);
        m.last_seconds_ms.store(t.elapsed().as_millis() as u64, Ordering::Relaxed);
        m.running.store(false, Ordering::Relaxed);
        m.runs.inc(1);
        let s = r.map(|v| v.to_string()).unwrap_or_else(|e| {
            m.failures.inc(1);
            format!("failed: {e}")
        });
        eprintln!("av2-server: maintenance {name}: {s}");
        *m.last_summary.lock().unwrap() = s;
        busy.store(false, Ordering::SeqCst);
    });
    if let Err(e) = spawned {
        running.store(false, Ordering::SeqCst);
        return Err((500, format!("could not start the run: {e}")));
    }
    Ok(json!({"started": true, "dry_run": dry_run}))
}
