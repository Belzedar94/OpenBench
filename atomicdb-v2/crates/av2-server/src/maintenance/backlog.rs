//! The community backlogs' refill (`av2_queue::backlog_refill`) as a
//! maintenance job: v1's `atomicdb_backlog tier-clear-wins`,
//! `load-clear-wins`, `scan-shallow` and `load-deep-wins`, which v1 ran by
//! hand, on a schedule (`--maint-backlog`, off by default).
//!
//! - Reads on this thread: the store's reader (a short read per chunk or
//!   scan step), a private copy of the queue taken once per run from the
//!   copy the API publishes (`api::queue_look`), the projection's task
//!   history for the rows the writer folded out of memory.  Without the
//!   history the scans are skipped (a lap would mark searches read that it
//!   never saw); the tier pass and the sweep's list still run.
//! - Writes: queue inputs (`BacklogTier`, `BacklogLoadClearWins`,
//!   `BacklogLoad`) of at most one chunk ([`av2_queue::backlog_load::LOAD_CHUNK`])
//!   each, paced like every maintenance input ([`Ctx::submit_queue`]), at
//!   most `max_writes` rows per run.
//! - No input between 04:30 and 07:15 UTC (`--maint-backlog-quiet`): the run
//!   stops and the next one goes on from its cursors.
//! - The scans' cursors live in `backlog-refill.json` next to the store
//!   (saved every 30 s during a run and at its end), not in writer state.
//! - `held-easy.keys` next to the store, one position key per line: the ones
//!   a short search solved elsewhere, which the `held` list offers first.
//!   Without the file the list keeps its own order.
//! - `last-replies.keys`, the same kind of file: replies that are the only
//!   open one of their position, from a pass over the whole tree
//!   (`av2-tree-sizes --never`).  The `held` list offers those that nobody has
//!   searched yet, and those that White wins by what the site shows after one
//!   search ([`second_look`]), after its own, in the order of the file.
//! - `POST /admin/backlog-refill` starts a run now (409 while one runs);
//!   `?dry_run=1` reads only and answers what a run would write.

use super::{Ctx, Host, JobMetrics};
use crate::selector::{HistoryLook, QueueLook};
use av2_model::key::Key;
use av2_model::{GraphRead, PosId};
use av2_queue::backlog::second_look;
use av2_queue::backlog_refill::{self as refill, RefillConfig, RefillIo, RefillReport, RefillState};
use av2_queue::history_walk::HistoryRow;
use av2_queue::{GraphEnv, Input, Ms, Output, QueueEnv, QueueState, StoredPriority, V1Priority};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The state file's name in the store directory.
pub const STATE_FILE: &str = "backlog-refill.json";
/// The quick mates' file, in the store directory.
const QUICK_FILE: &str = "held-easy.keys";
/// The last open replies' file, in the store directory.
const LAST_FILE: &str = "last-replies.keys";
/// v1's heavy-bulk ban (the nightly backups and the morning peak).
pub const DEFAULT_QUIET: &str = "04:30-07:15";
/// How often a run saves its cursors.
const SAVE_EVERY: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct BacklogRefillConfig {
    pub refill: RefillConfig,
    /// No input in `[from, to)`, minutes of the UTC day (wrapping midnight
    /// when `from > to`); `None` = no quiet window.
    pub quiet: Option<(u32, u32)>,
    pub state_path: PathBuf,
}

/// `HH:MM-HH:MM` (UTC) to minutes of the day; `off` = none.
pub fn parse_quiet(s: &str) -> Result<Option<(u32, u32)>, String> {
    if s.trim().eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    let minutes = |t: &str| -> Option<u32> {
        let (h, m) = t.trim().split_once(':')?;
        let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    };
    let (a, b) = s.split_once('-').ok_or_else(|| format!("{s:?}: want HH:MM-HH:MM or off"))?;
    match (minutes(a), minutes(b)) {
        (Some(a), Some(b)) if a != b => Ok(Some((a, b))),
        _ => Err(format!("{s:?}: want HH:MM-HH:MM or off")),
    }
}

/// Is `now_ms` inside the window?
pub fn in_quiet(quiet: Option<(u32, u32)>, now_ms: i64) -> bool {
    let Some((from, to)) = quiet else { return false };
    let m = (now_ms.rem_euclid(86_400_000) / 60_000) as u32;
    if from < to { from <= m && m < to } else { m >= from || m < to }
}

pub struct BacklogRefill {
    pub cfg: BacklogRefillConfig,
    queue: Option<QueueLook>,
    history: Option<HistoryLook>,
    prio: Option<Arc<V1Priority>>,
    /// The evals the pages show; without it, the stored ones.
    shown: Option<av2_store::Reader>,
    running: AtomicBool,
}

/// Clears the running flag however the run ends.
struct Running<'a>(&'a AtomicBool);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl BacklogRefill {
    pub fn new(cfg: BacklogRefillConfig, queue: Option<QueueLook>, history: Option<HistoryLook>, prio: Option<Arc<V1Priority>>) -> Self {
        BacklogRefill { cfg, queue, history, prio, shown: None, running: AtomicBool::new(false) }
    }

    /// The main lines are read with this reader's evals.
    pub fn showing(mut self, shown: av2_store::Reader) -> Self {
        self.shown = Some(shown);
        self
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// The saved state (a missing file is a fresh start; an unreadable one
    /// too, said in the log).
    pub fn load_state(&self) -> RefillState {
        match std::fs::read(&self.cfg.state_path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                eprintln!("av2-server: backlog refill: {} unreadable ({e}): starting over", self.cfg.state_path.display());
                RefillState::default()
            }),
            Err(_) => RefillState::default(),
        }
    }

    fn save_state(&self, state: &RefillState) {
        save(&self.cfg.state_path, state);
    }

    /// One scheduled (or triggered) run: its one-line summary.
    pub fn run(&self, ctx: &Ctx) -> Result<String, String> {
        if self.running.swap(true, Ordering::AcqRel) {
            return Ok("skipped: a run is in progress".into());
        }
        let _running = Running(&self.running);
        let rep = self.run_inner(ctx, false)?;
        Ok(summary(&rep, self.history.is_some()))
    }

    /// What a run would write now, reading only (the state file is not
    /// touched).
    pub fn dry_run(&self, ctx: &Ctx) -> Result<RefillReport, String> {
        self.run_inner(ctx, true)
    }

    fn run_inner(&self, ctx: &Ctx, dry_run: bool) -> Result<RefillReport, String> {
        let Some(queue) = self.queue.as_ref() else { return Err("no queue copy (the server runs without the API)".into()) };
        let mut cfg = RefillConfig { dry_run, ..self.cfg.refill.clone() };
        if self.history.is_none() {
            cfg.shallow = false;
            cfg.deep = false;
        }
        let mut state = self.load_state();
        let rep = {
            let mut io = CtxIo {
                ctx,
                queue,
                history: self.history.as_ref(),
                prio: self.prio.as_deref(),
                shown: self.shown.as_ref(),
                quiet: self.cfg.quiet,
                save_to: (!dry_run).then_some(&self.cfg.state_path),
                state_path: &self.cfg.state_path,
                saved: Instant::now(),
            };
            refill::run(&cfg, &mut state, &mut io)
        };
        if !dry_run {
            // What was written is in the state, whatever happened after.
            self.save_state(&state);
        }
        let rep = rep?;
        if !dry_run {
            ctx.metrics.written.inc(rep.written as u64);
            ctx.metrics.checked.inc((rep.tier_read + rep.plan_read + rep.shallow_read + rep.deep_read) as u64);
        }
        Ok(rep)
    }
}

fn save(path: &std::path::Path, state: &RefillState) {
    let tmp = path.with_extension("json.tmp");
    let ok = serde_json::to_vec(state).ok().and_then(|b| std::fs::write(&tmp, b).ok()).and_then(|_| std::fs::rename(&tmp, path).ok());
    if ok.is_none() {
        eprintln!("av2-server: backlog refill: could not write {}", path.display());
    }
}

/// The run's log line: the report as JSON.
pub fn summary(rep: &RefillReport, history: bool) -> String {
    let mut v = serde_json::to_value(rep).unwrap_or(Value::Null);
    if !history && let Some(o) = v.as_object_mut() {
        o.insert("scans".into(), json!("skipped: no task history (--meta)"));
    }
    v.to_string()
}

/// The refill's reads and writes through a maintenance context.
struct CtxIo<'a> {
    ctx: &'a Ctx<'a>,
    queue: &'a QueueLook,
    history: Option<&'a HistoryLook>,
    prio: Option<&'a V1Priority>,
    shown: Option<&'a av2_store::Reader>,
    quiet: Option<(u32, u32)>,
    save_to: Option<&'a PathBuf>,
    state_path: &'a PathBuf,
    saved: Instant,
}

impl CtxIo<'_> {
    /// The positions of a file of keys next to the state that `want` takes, in
    /// its order, each with its place in it.
    fn listed(&self, file: &str, want: impl Fn(&dyn GraphRead, PosId) -> bool) -> Vec<(u32, u64)> {
        let text = std::fs::read_to_string(self.state_path.with_file_name(file)).unwrap_or_default();
        let keys: Vec<(u32, Key)> =
            (0..).zip(text.lines()).filter_map(|(i, l)| Some((i, Key::from_hex(l.split(' ').next()?).ok()?))).collect();
        let mut found = Vec::new();
        for part in keys.chunks(100) {
            let mut ids = Vec::new();
            // A read may run again: it starts over.
            self.ctx.host.read(&mut |g| {
                let known = part.iter().filter_map(|(i, k)| Some((*i, g.lookup(&k.fingerprint())?)));
                ids = known.filter(|(_, id)| want(g, *id)).map(|(i, id)| (i, id.0)).collect();
            });
            found.append(&mut ids);
        }
        found
    }
}

impl RefillIo for CtxIo<'_> {
    fn queue(&mut self) -> Result<QueueState, String> {
        let mut copy = None;
        // Clone under the read lock and let go: the writer's publisher takes
        // the write lock after its commits.
        if !(self.queue)(&mut |q| copy = Some(q.clone())) {
            return Err("no queue copy".into());
        }
        copy.ok_or_else(|| "no queue copy".into())
    }

    fn read(&mut self, f: &mut dyn FnMut(&dyn QueueEnv)) {
        let prio = self.prio.map(|p| p as &dyn StoredPriority);
        self.ctx.host.read(&mut |g| f(&GraphEnv { graph: g, priority: prio, trusted: None }));
    }

    fn graph(&mut self, f: &mut dyn FnMut(&dyn av2_model::GraphRead)) {
        self.ctx.host.read(f);
    }

    fn shown(&mut self, f: &mut dyn FnMut(&dyn av2_model::GraphRead)) {
        match self.shown {
            Some(r) => r.read(|v| f(v)),
            None => self.graph(f),
        }
    }

    fn quick(&mut self) -> HashSet<u64> {
        self.listed(QUICK_FILE, |_, _| true).into_iter().map(|(_, id)| id).collect()
    }

    fn last(&mut self) -> Vec<(u32, u64)> {
        self.listed(LAST_FILE, |g, id| {
            let (c, visits) = (g.core(id), g.ext(id).map_or(0, |x| x.visits));
            c.is_open() && (visits == 0 || second_look(!c.black_to_move(), visits, c.backed().or(c.eval()).map(i32::from)))
        })
    }

    fn history(&mut self, floor: u64, cursor: u64) -> Result<Vec<HistoryRow>, String> {
        match self.history {
            Some(h) => h(floor, cursor),
            None => Ok(Vec::new()),
        }
    }

    fn submit(&mut self, input: Input) -> Result<Output, String> {
        self.ctx.submit_queue(input)
    }

    fn now(&self) -> Ms {
        self.ctx.host.now_ms()
    }

    fn hold(&self) -> Option<String> {
        if self.ctx.stopping() {
            return Some("stopping".into());
        }
        in_quiet(self.quiet, self.ctx.host.now_ms()).then(|| "quiet window".into())
    }

    fn checkpoint(&mut self, state: &RefillState) {
        if let Some(path) = self.save_to
            && self.saved.elapsed() >= SAVE_EVERY
        {
            save(path, state);
            self.saved = Instant::now();
        }
    }
}

/// `POST /admin/backlog-refill[?dry_run=1]`: start a run now on its own
/// thread (409 while one runs), or answer a dry run.  The run's summary goes
/// to the log and to the job's metrics, as a scheduled run's.
pub fn admin(
    job: &Arc<BacklogRefill>,
    host: &Arc<dyn Host>,
    stop: &Arc<AtomicBool>,
    metrics: &Arc<JobMetrics>,
    query: &str,
) -> Result<Value, (u16, String)> {
    let dry = query.split('&').any(|kv| matches!(kv, "dry_run=1" | "dry_run=true" | "dry=1"));
    if dry {
        let scratch = JobMetrics::default();
        let ctx = Ctx { host: &**host, stop, metrics: &scratch };
        return match job.dry_run(&ctx) {
            Ok(rep) => Ok(json!({"dry_run": true, "report": rep})),
            Err(e) => Err((503, e)),
        };
    }
    if job.is_running() {
        return Err((409, "a backlog refill is running".into()));
    }
    let (job, host, stop, m) = (job.clone(), host.clone(), stop.clone(), metrics.clone());
    std::thread::Builder::new()
        .name("av2-maint-backlog-now".into())
        .spawn(move || {
            m.running.store(true, Ordering::Relaxed);
            m.last_start_ms.store(host.now_ms().max(0) as u64, Ordering::Relaxed);
            let t = Instant::now();
            eprintln!("av2-server: maintenance backlog_refill: started (POST /admin/backlog-refill)");
            let r = job.run(&Ctx { host: &*host, stop: &stop, metrics: &m });
            m.last_seconds_ms.store(t.elapsed().as_millis() as u64, Ordering::Relaxed);
            m.running.store(false, Ordering::Relaxed);
            m.runs.inc(1);
            match r {
                Ok(s) => {
                    eprintln!("av2-server: maintenance backlog_refill: {s}");
                    *m.last_summary.lock().unwrap() = s;
                }
                Err(e) => {
                    eprintln!("av2-server: maintenance backlog_refill failed: {e}");
                    m.failures.inc(1);
                    *m.last_summary.lock().unwrap() = format!("failed: {e}");
                }
            }
        })
        .map_err(|e| (500, format!("could not start the run: {e}")))?;
    Ok(json!({"started": true, "job": "backlog_refill"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quiet_window() {
        let q = parse_quiet(DEFAULT_QUIET).unwrap();
        assert_eq!(q, Some((270, 435)));
        let at = |h: i64, m: i64| (h * 60 + m) * 60_000 + 3 * 86_400_000;
        assert!(!in_quiet(q, at(4, 29)));
        assert!(in_quiet(q, at(4, 30)) && in_quiet(q, at(7, 14)));
        assert!(!in_quiet(q, at(7, 15)));
        // Across midnight.
        let n = parse_quiet("23:00-01:00").unwrap();
        assert!(in_quiet(n, at(23, 30)) && in_quiet(n, at(0, 30)) && !in_quiet(n, at(1, 0)));
        assert_eq!(parse_quiet("off").unwrap(), None);
        assert!(parse_quiet("4:30").is_err() && parse_quiet("25:00-01:00").is_err() && parse_quiet("01:00-01:00").is_err());
        assert!(!in_quiet(None, at(5, 0)));
    }
}
