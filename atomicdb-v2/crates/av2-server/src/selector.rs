//! The selector service inside the writer process (v1 `refresh_selector
//! --loop`, PRI-6.1 / PRI-6.2; docs/queue.md section 16).
//!
//! v1 ran its queue producers as separate processes: the selector service
//! (`atomicdb-selector`, a pass every 120 s in production) and timers.  In v2
//! the queue is writer state, so the same passes are queue inputs a thread
//! submits to the writer.  Production's flags (PRI-6.2: `--interval 120
//! --no-priorities --no-coverage --no-adversarial --autosolve-cap 0
//! --pool-target 64`, `ATOMICDB_SELECTOR=pn`) give, per pass, in v1's order:
//!
//! | v1 step | v2 input |
//! |---|---|
//! | (2) priorities | off in production (`--no-priorities`) |
//! | (3) solve-leases `recycle_stale_solve_leases` | `Input::Tick` (SOL-5.4, plus retention) |
//! | (4) debt `enqueue_engine_debt` (cap 500) | `Input::Arm { Debt }`: candidates from a sliced scan of the committed graph ([`DebtScan`]), at most the room under the cap; `--no-debt` |
//! | (5) coverage, (6) adversarial, (7) autosolve95 | off in production |
//! | (8) repair-backlog walk `idle_repair.drip_backlog` | `Input::HistoryWalk { Repair }`, with the folded COMPLETED rows of its window from the projection ([`history_from_meta`]); `--no-repair-backlog` |
//! | (9) sweep16 drip | `Input::Sweep16 { Drip }` (`SweepOp::drip_default`: cap 256, user backlog 500) |
//! | none (v2 only, jean_heibig, 31-Dec-2026) | `Input::BacklogHouse`, off by default: the server's own searches from the lists of `house_lists`, at most `house_waiting` of them waiting |
//! | (10) pool `top_up_analysis_pool(64)` | `Input::Pool { target: 64 }`, minted by the pn selector (`PipelineRules::selector`) |
//!
//! and two timers: the hourly `absorb_shadowed_tasks` cron
//! (`atomicdb-absorb-zombies`): `Input::Backfill` every hour; v1's
//! `warm_public_snapshot` top-up (`backlog.top_up()`, every 5 minutes, the
//! first 2 minutes after the start): `Input::BacklogTopUp` with the accounts
//! whose `User.is_active` is true, read from Django's database at each run
//! (`--no-backlog-top-up`).  The arms read what is not writer state through
//! [`ArmSources`]; a step without its source is skipped and counted
//! (`av2_selector_skipped_total{step}`), never run on a guess (an empty
//! account list would turn every subscription off).  A step that fails is logged and the next
//! one runs (v1's step isolation).  Analysis leases of silent workers are
//! recycled by the lease itself (Q-2.5, as in v1); the Tick runs between
//! passes too (`tick_every`), so solve leases and retention do not wait for
//! a pass.
//!
//! Metrics on `/metrics`: `av2_selector_passes_total`,
//! `av2_selector_step_failures_total`, `av2_selector_minted_total{step=...}`,
//! `av2_selector_last_pass_unix`, `av2_selector_skipped_total{step=...}`,
//! `av2_selector_debt_scanned_total`, `av2_selector_debt_cursor`,
//! `av2_selector_debt_scan_seconds`, `av2_selector_backlog_top_up_checked`,
//! `av2_selector_backlog_top_up_adopted`.

use crate::Service;
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_queue::arm_state::WalkArm;
use av2_queue::arms::ArmStep;
use av2_queue::history_walk::{HistoryRow, WalkStep};
use av2_queue::{Input, Output, QueueState};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct SelectorConfig {
    /// `--interval` (production 120 s).
    pub interval: Duration,
    /// Tick between passes.
    pub tick_every: Duration,
    /// `--pool-target` (production 64, the 11-Oct valve).
    pub pool_target: usize,
    /// `--sweep16-cap > 0` (production: on).
    pub sweep16: bool,
    /// The hourly absorb pass.
    pub backfill_every: Duration,
    /// Step (4), `enqueue_engine_debt` (v1 `--no-debt` turns it off;
    /// production: on).
    pub debt: bool,
    /// Positions per read of the debt scan (one seqlock read each).
    pub debt_slice: u64,
    /// Positions the debt scan reads at most per pass; the next pass goes
    /// on from where it stopped (`DebtScan`).
    pub debt_budget: u64,
    /// Step (8), the idle fleet's repair-backlog walk (v1
    /// `--no-repair-backlog`; production: on).
    pub repair_backlog: bool,
    /// `backlog.top_up()` (v1: `warm_public_snapshot`, its timer
    /// `OnBootSec=2min`, `OnUnitActiveSec=5min`); `None` = off (v1
    /// `--no-backlog-top-up`).
    pub backlog_top_up_every: Option<Duration>,
    /// The first top-up after the start (v1's `OnBootSec`).
    pub backlog_top_up_first: Duration,
    /// The lists the server also searches itself (`QueueState::backlog_house`),
    /// the first one first; empty = off.
    pub house_lists: Vec<String>,
    /// How many of those searches wait at a time.
    pub house_waiting: usize,
}

impl Default for SelectorConfig {
    fn default() -> SelectorConfig {
        SelectorConfig {
            interval: Duration::from_secs(120),
            tick_every: Duration::from_secs(30),
            pool_target: 64,
            sweep16: true,
            backfill_every: Duration::from_secs(3600),
            debt: true,
            debt_slice: DEBT_SLICE,
            debt_budget: DEBT_SCAN_BUDGET,
            repair_backlog: true,
            backlog_top_up_every: Some(Duration::from_secs(300)),
            backlog_top_up_first: Duration::from_secs(120),
            house_lists: Vec::new(),
            house_waiting: 2_000,
        }
    }
}

/// Steps of 100 rows a pass takes from the house lists at most: 60,000 an hour,
/// twice what all machines search.
const HOUSE_STEPS: usize = 20;

/// Positions per seqlock read of the debt scan (as the census,
/// `measure::CENSUS_SLICE`): short, so a read is not retried for ever behind
/// the writer's commits and never holds a reader for long.
pub const DEBT_SLICE: u64 = 1 << 16;
/// Positions the debt scan reads per pass at most: 32M (about 1 GB of
/// position records), a full lap of a 230M-position store in eight passes.
pub const DEBT_SCAN_BUDGET: u64 = 32 << 20;

#[derive(Default)]
pub struct SelectorStats {
    pub passes: AtomicU64,
    pub failures: AtomicU64,
    pub last_pass_unix: AtomicU64,
    pub minted: Mutex<BTreeMap<&'static str, u64>>,
    /// Steps not run for want of a source (`step` label).
    pub skipped: Mutex<BTreeMap<&'static str, u64>>,
    /// Positions the debt scan read, in total.
    pub debt_scanned: AtomicU64,
    /// Where the debt scan stands (the next pass starts there).
    pub debt_cursor: AtomicU64,
    /// The last debt scan, in microseconds.
    pub debt_scan_micros: AtomicU64,
    /// The room under the debt cap at the last debt step (`cap - PENDING
    /// debt rows`): 0 means the arm is full and nothing is scanned, as v1.
    pub debt_room: AtomicU64,
    /// The last top-up's summary counters.
    pub top_up_checked: AtomicU64,
    pub top_up_adopted: AtomicU64,
}

impl SelectorStats {
    pub fn metrics_text(&self) -> String {
        let mut s = String::new();
        s.push_str("# TYPE av2_selector_passes_total counter\n");
        s.push_str(&format!("av2_selector_passes_total {}\n", self.passes.load(Ordering::Relaxed)));
        s.push_str("# TYPE av2_selector_step_failures_total counter\n");
        s.push_str(&format!("av2_selector_step_failures_total {}\n", self.failures.load(Ordering::Relaxed)));
        s.push_str("# TYPE av2_selector_last_pass_unix gauge\n");
        s.push_str(&format!("av2_selector_last_pass_unix {}\n", self.last_pass_unix.load(Ordering::Relaxed)));
        s.push_str("# TYPE av2_selector_minted_total counter\n");
        for (k, v) in self.minted.lock().unwrap().iter() {
            s.push_str(&format!("av2_selector_minted_total{{step=\"{k}\"}} {v}\n"));
        }
        s.push_str("# TYPE av2_selector_skipped_total counter\n");
        {
            // Every arm that can be skipped has a series, at 0 until it is.
            let mut skipped = self.skipped.lock().unwrap().clone();
            for k in ["debt", "repair-backlog", "backlog-top-up"] {
                skipped.entry(k).or_default();
            }
            for (k, v) in skipped.iter() {
                s.push_str(&format!("av2_selector_skipped_total{{step=\"{k}\"}} {v}\n"));
            }
        }
        s.push_str("# TYPE av2_selector_debt_room gauge\n");
        s.push_str(&format!("av2_selector_debt_room {}\n", self.debt_room.load(Ordering::Relaxed)));
        s.push_str("# TYPE av2_selector_debt_scanned_total counter\n");
        s.push_str(&format!("av2_selector_debt_scanned_total {}\n", self.debt_scanned.load(Ordering::Relaxed)));
        s.push_str("# TYPE av2_selector_debt_cursor gauge\n");
        s.push_str(&format!("av2_selector_debt_cursor {}\n", self.debt_cursor.load(Ordering::Relaxed)));
        s.push_str("# TYPE av2_selector_debt_scan_seconds gauge\n");
        s.push_str(&format!("av2_selector_debt_scan_seconds {:.6}\n", self.debt_scan_micros.load(Ordering::Relaxed) as f64 / 1e6));
        s.push_str("# TYPE av2_selector_backlog_top_up_checked gauge\n");
        s.push_str(&format!("av2_selector_backlog_top_up_checked {}\n", self.top_up_checked.load(Ordering::Relaxed)));
        s.push_str("# TYPE av2_selector_backlog_top_up_adopted gauge\n");
        s.push_str(&format!("av2_selector_backlog_top_up_adopted {}\n", self.top_up_adopted.load(Ordering::Relaxed)));
        s
    }

    fn skip(&self, step: &'static str) {
        *self.skipped.lock().unwrap().entry(step).or_default() += 1;
    }
}

// ------------------------------------------------------------- arm sources

/// Runs `f` on the queue as the readers see it (the copy published after
/// commits, `api::SharedQueue`); false when there is none.
pub type QueueLook = Arc<dyn Fn(&mut dyn FnMut(&QueueState)) -> bool + Send + Sync>;
/// COMPLETED task rows with `floor <= id < cursor` from the task history
/// (the projection), positions as v2 ids.
pub type HistoryLook = Arc<dyn Fn(u64, u64) -> Result<Vec<HistoryRow>, String> + Send + Sync>;
/// The usernames whose `User.is_active` is true (Django's accounts).
pub type AccountsLook = Arc<dyn Fn() -> Result<Vec<String>, String> + Send + Sync>;

/// What the arms read besides the writer's queue: each is optional, and a
/// step without its sources is skipped (counted in
/// `av2_selector_skipped_total`), never run on a guess.
#[derive(Clone, Default)]
pub struct ArmSources {
    /// The committed graph (the debt scan).
    pub reader: Option<av2_store::Reader>,
    /// The queue's read copy (the debt room and exclusions, the walk cursor).
    pub queue: Option<QueueLook>,
    /// The task history (the repair walk's folded rows).
    pub history: Option<HistoryLook>,
    /// Active accounts (the top-up's `User.is_active`).
    pub accounts: Option<AccountsLook>,
}

impl ArmSources {
    /// The production writer's sources (`main.rs`): the store's reader, the
    /// API's queue copy (`api::queue_look`), the projection's task history,
    /// Django's active accounts (`api::django::accounts_look`).
    pub fn production(
        reader: av2_store::Reader,
        queue: Option<QueueLook>,
        meta: Option<Arc<av2_projection::MetaReader>>,
        accounts: Option<AccountsLook>,
    ) -> ArmSources {
        let history = meta.map(|m| history_from_meta(m, reader.clone()));
        ArmSources { reader: Some(reader), queue, history, accounts }
    }

    /// The startup line (`selector arms: ...`).
    pub fn describe(&self) -> String {
        format!(
            "graph reader {}, queue copy {}, task history {}, accounts {}",
            self.reader.is_some(),
            self.queue.is_some(),
            self.history.is_some(),
            self.accounts.is_some()
        )
    }
}

/// The arms' state across passes.
#[derive(Clone, Default)]
pub struct Arms {
    pub sources: ArmSources,
    pub debt: DebtScan,
}

impl Arms {
    pub fn new(sources: ArmSources) -> Arms {
        Arms { sources, debt: DebtScan::default() }
    }
}

/// The reader half of the debt arm (Q-8.6) over the committed graph.
///
/// v1 reads `Position(closure=MATE_PV, decisive, won_line set, proof ENGINE
/// or NULL).exclude(key__in=taken).order_by('key')[:room * 2]` in one SQL
/// query.  On v2 that is a scan of every position record, so it is sliced:
/// [`DEBT_SLICE`] positions per seqlock read (a read is short and retried
/// alone if a commit lands meanwhile; the writer never waits for it), at
/// most `debt_budget` positions per pass, stopping as soon as it holds
/// `room` candidates the queue has not taken.  Candidates go in id order
/// (D3: v2's order for v1's key order) from where the previous pass stopped,
/// wrapping at the end of the store, so a lap covers the whole store
/// however the budget cuts it.  The input carries at most `room` (cap 500)
/// candidates: a frame of a few kilobytes.
#[derive(Clone, Debug, Default)]
pub struct DebtScan {
    pub cursor: u64,
}

impl DebtScan {
    /// Up to `room` candidates not in `taken`, and how many positions were
    /// read.
    pub fn scan(
        &mut self,
        reader: &av2_store::Reader,
        taken: &BTreeSet<u64>,
        room: usize,
        slice: u64,
        budget: u64,
    ) -> (Vec<(u64, String)>, u64) {
        let n = reader.read(|v| av2_model::GraphRead::len(v));
        let mut out: Vec<(u64, String)> = Vec::new();
        if n == 0 || room == 0 {
            return (out, 0);
        }
        if self.cursor >= n {
            self.cursor = 0;
        }
        let total = budget.max(1).min(n);
        let mut scanned = 0u64;
        while scanned < total && out.len() < room {
            let start = self.cursor;
            let end = (start + slice.max(1)).min(n).min(start + (total - scanned));
            let want = room - out.len();
            let (got, stop) = reader.read(|v| {
                let mut o = Vec::new();
                let stop = av2_queue::arms::scan_engine_debt_range(v, start, end, &|id| taken.contains(&id), want, &mut o);
                (o, stop)
            });
            scanned += stop - start;
            out.extend(got);
            self.cursor = if stop >= n { 0 } else { stop };
        }
        (out, scanned)
    }
}

/// [`HistoryLook`] over the projection: `task` rows `COMPLETED` in
/// `[floor, cursor)`, `pos_id` or else the key looked up in the graph (rows
/// imported from v1 carry the key only); a key the graph does not hold is
/// left out (no position to repair).
pub fn history_from_meta(meta: Arc<av2_projection::MetaReader>, reader: av2_store::Reader) -> HistoryLook {
    Arc::new(move |floor: u64, cursor: u64| {
        if cursor <= floor {
            return Ok(Vec::new());
        }
        let rows: Vec<(i64, Option<i64>, Option<String>, i64)> = meta
            .with(|c| {
                c.prepare_cached(
                    "SELECT id, pos_id, key, nodes_searched FROM task WHERE id >= ?1 AND id < ?2 AND state = 'COMPLETED' ORDER BY id",
                )?
                .query_map([floor as i64, cursor as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
            })
            .map_err(|e| format!("task history: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, pos, key, nodes) in rows {
            let pos = match pos {
                Some(p) if p >= 0 => Some(p as u64),
                _ => key.as_deref().and_then(|k| av2_model::Key::from_hex(k).ok()).and_then(|k| {
                    let fp = k.fingerprint();
                    reader.read(|v| av2_model::GraphRead::lookup(v, &fp)).map(|p| p.0)
                }),
            };
            if let Some(pos) = pos {
                out.push(HistoryRow { id: id as u64, pos, nodes_searched: nodes.max(0) as u64 });
            }
        }
        Ok(out)
    })
}

pub type Svc = Arc<Service<PipelineInput, PipelineOutput>>;

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// One queue input through the writer; the queue's output.
fn step(svc: &Svc, input: Input) -> Result<Output, String> {
    match svc.submit_wait(PipelineInput::Queue(Box::new(input)))?.output {
        PipelineOutput::Queue(o) => Ok(o),
        other => Err(format!("unexpected output {other:?}")),
    }
}

fn made(o: &Output) -> u64 {
    match o {
        Output::Made { count } => *count as u64,
        _ => 0,
    }
}

/// The debt step's input (Q-8.6/Q-8.7): `Ok(None)` when there is nothing to
/// send (no room, no candidate), `Err` when a source is missing.
pub fn debt_input(arms: &mut Arms, cfg: &SelectorConfig, stats: &SelectorStats, now: i64) -> Result<Option<Input>, &'static str> {
    let (Some(reader), Some(queue)) = (arms.sources.reader.as_ref(), arms.sources.queue.as_ref()) else {
        return Err("no graph reader or queue copy");
    };
    let mut look = None;
    if !queue(&mut |q| look = Some(q.debt_room())) {
        return Err("no queue copy");
    }
    let (room, taken) = look.unwrap_or_default();
    stats.debt_room.store(room as u64, Ordering::Relaxed);
    if room == 0 {
        // v1: `if room <= 0: return 0`, before any read.
        return Ok(None);
    }
    let t = Instant::now();
    let (candidates, scanned) = arms.debt.scan(reader, &taken, room, cfg.debt_slice, cfg.debt_budget);
    stats.debt_scanned.fetch_add(scanned, Ordering::Relaxed);
    stats.debt_cursor.store(arms.debt.cursor, Ordering::Relaxed);
    stats.debt_scan_micros.store(t.elapsed().as_micros() as u64, Ordering::Relaxed);
    Ok((!candidates.is_empty()).then_some(Input::Arm { now, step: ArmStep::Debt { candidates, limit: None } }))
}

/// The repair-backlog step's input (Q-10.27, v1 `idle_repair.drip_backlog`):
/// the walk's next window, with the history rows the writer may have folded.
pub fn repair_input(arms: &Arms, now: i64) -> Result<Input, &'static str> {
    let (Some(queue), Some(history)) = (arms.sources.queue.as_ref(), arms.sources.history.as_ref()) else {
        return Err("no queue copy or task history");
    };
    let mut step = None;
    if !queue(&mut |q| step = Some(WalkStep::new(q, WalkArm::Repair, Vec::new()))) {
        return Err("no queue copy");
    }
    let Some(mut step) = step else { return Err("no queue copy") };
    let floor = step.cursor.saturating_sub(step.window);
    step.history = history(floor, step.cursor).map_err(|_| "task history unreadable")?;
    Ok(Input::HistoryWalk { now, step })
}

/// `backlog.top_up()` (Q-6.45): the input, with the active accounts read
/// now.  Without them the step does not run: an empty list would turn every
/// subscription off (`account-off`).
pub fn top_up_input(arms: &Arms, now: i64) -> Result<Input, String> {
    let Some(accounts) = arms.sources.accounts.as_ref() else { return Err("no account source".into()) };
    let active_accounts = accounts()?;
    Ok(Input::BacklogTopUp { now, active_accounts, max_subscriptions: None, step_budget: None })
}

/// One top-up through the writer, with v1's log line and the metrics.
pub fn top_up(svc: &Svc, arms: &Arms, stats: &SelectorStats, now: i64) {
    let input = match top_up_input(arms, now) {
        Ok(i) => i,
        Err(e) => {
            stats.skip("backlog-top-up");
            eprintln!("selector: backlog top-up skipped: {e}");
            return;
        }
    };
    match step(svc, input) {
        Ok(Output::TopUp(s)) => {
            stats.top_up_checked.store(s.checked as u64, Ordering::Relaxed);
            stats.top_up_adopted.store(s.adopted as u64, Ordering::Relaxed);
            *stats.minted.lock().unwrap().entry("backlog-top-up").or_default() += s.adopted as u64;
            if s.errors > 0 {
                eprintln!("backlog top-up: {} error(s), see the log", s.errors);
            }
            if s.checked > 0 {
                eprintln!(
                    "backlog top-up: checked={} topped_up={} adopted={} ended={} deferred={}",
                    s.checked, s.topped_up, s.adopted, s.ended, s.deferred
                );
            }
        }
        Ok(other) => {
            stats.failures.fetch_add(1, Ordering::Relaxed);
            eprintln!("backlog top-up: failed (unexpected output {other:?})");
        }
        Err(e) => {
            stats.failures.fetch_add(1, Ordering::Relaxed);
            eprintln!("backlog top-up: failed ({e})");
        }
    }
}

/// One selector pass (PRI-6.1 order, production steps) without the arms'
/// sources: the debt and repair-backlog steps are skipped.
pub fn pass(svc: &Svc, cfg: &SelectorConfig, stats: &SelectorStats, now: i64) -> (Vec<(&'static str, u64)>, Vec<String>) {
    pass_with(svc, cfg, stats, &mut Arms::default(), now)
}

/// One selector pass (PRI-6.1 order, production steps).  Returns
/// `(step, rows made)` and the failed steps.
pub fn pass_with(
    svc: &Svc,
    cfg: &SelectorConfig,
    stats: &SelectorStats,
    arms: &mut Arms,
    now: i64,
) -> (Vec<(&'static str, u64)>, Vec<String>) {
    let mut done: Vec<(&'static str, u64)> = Vec::new();
    let mut failed = Vec::new();
    let mut run = |name: &'static str, input: Option<Input>, done: &mut Vec<(&'static str, u64)>| match input.map(|i| step(svc, i)) {
        None => done.push((name, 0)),
        Some(Ok(o)) => done.push((name, made(&o))),
        Some(Err(e)) => {
            stats.failures.fetch_add(1, Ordering::Relaxed);
            failed.push(format!("{name}: {e}"));
        }
    };
    run("solve-leases", Some(Input::Tick { now }), &mut done);
    // (4) the ENGINE debt top-up.
    if cfg.debt {
        match debt_input(arms, cfg, stats, now) {
            Ok(input) => run("debt", input, &mut done),
            Err(_) => stats.skip("debt"),
        }
    }
    // (8) the idle fleet's repair backlog, before the pool.
    if cfg.repair_backlog {
        match repair_input(arms, now) {
            Ok(input) => run("repair-backlog", Some(input), &mut done),
            Err(_) => stats.skip("repair-backlog"),
        }
    }
    if cfg.sweep16 {
        run("sweep16", Some(Input::Sweep16 { now, sweep: av2_queue::sweep::SweepOp::drip_default() }), &mut done);
    }
    run("pool", Some(Input::Pool { now, target: Some(cfg.pool_target) }), &mut done);
    if !cfg.house_lists.is_empty() {
        let mut taken = 0;
        for _ in 0..HOUSE_STEPS {
            match step(svc, Input::BacklogHouse { now, lists: cfg.house_lists.clone(), cap: cfg.house_waiting }) {
                Ok(Output::Adoption(a)) if a.adopted + a.dropped > 0 => taken += a.adopted as u64,
                Ok(_) => break,
                Err(e) => {
                    stats.failures.fetch_add(1, Ordering::Relaxed);
                    failed.push(format!("backlog-house: {e}"));
                    break;
                }
            }
        }
        done.push(("backlog-house", taken));
    }
    stats.passes.fetch_add(1, Ordering::Relaxed);
    stats.last_pass_unix.store((now / 1000).max(0) as u64, Ordering::Relaxed);
    {
        let mut m = stats.minted.lock().unwrap();
        for (k, n) in &done {
            *m.entry(k).or_default() += n;
        }
    }
    (done, failed)
}

/// The selector thread: a pass every `interval` (the next starts
/// `max(0, interval - elapsed)` after the end, as v1), a Tick every
/// `tick_every` in between, the absorb pass every `backfill_every`.
pub fn spawn(svc: Svc, cfg: SelectorConfig, stats: Arc<SelectorStats>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    spawn_with(svc, cfg, stats, Arms::default(), stop)
}

/// [`spawn`] with the arms' sources (debt, repair backlog, top-up): the
/// top-up runs on its own clock (`backlog_top_up_every`, first after
/// `backlog_top_up_first`), between passes.
pub fn spawn_with(
    svc: Svc,
    cfg: SelectorConfig,
    stats: Arc<SelectorStats>,
    mut arms: Arms,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("av2-selector".into())
        .spawn(move || {
            let mut last_pass: Option<Instant> = None;
            let mut last_tick = Instant::now();
            let mut last_backfill = Instant::now();
            let mut next_top_up = Instant::now() + cfg.backlog_top_up_first;
            let mut pass_no = 0u64;
            while !stop.load(Ordering::Relaxed) {
                if let Some(every) = cfg.backlog_top_up_every
                    && Instant::now() >= next_top_up
                {
                    top_up(&svc, &arms, &stats, now_ms());
                    next_top_up = Instant::now() + every;
                }
                if last_pass.is_none_or(|t| t.elapsed() >= cfg.interval) {
                    let t = Instant::now();
                    pass_no += 1;
                    let (done, failed) = pass_with(&svc, &cfg, &stats, &mut arms, now_ms());
                    let steps: BTreeMap<&str, u64> = done.iter().copied().collect();
                    eprintln!(
                        "{}",
                        serde_json::json!({"selector_pass": pass_no, "seconds": t.elapsed().as_secs_f64(), "steps": steps, "failed_steps": failed,
                            "debt_room": cfg.debt.then(|| stats.debt_room.load(Ordering::Relaxed)),
                            "debt_cursor": stats.debt_cursor.load(Ordering::Relaxed)})
                    );
                    last_pass = Some(Instant::now());
                    last_tick = Instant::now();
                }
                if last_tick.elapsed() >= cfg.tick_every {
                    if let Err(e) = step(&svc, Input::Tick { now: now_ms() }) {
                        stats.failures.fetch_add(1, Ordering::Relaxed);
                        eprintln!("selector: tick: {e}");
                    }
                    last_tick = Instant::now();
                }
                if last_backfill.elapsed() >= cfg.backfill_every {
                    match step(&svc, Input::Backfill { now: now_ms() }) {
                        Ok(o) => eprintln!("selector: hourly absorb pass: {o:?}"),
                        Err(e) => {
                            stats.failures.fetch_add(1, Ordering::Relaxed);
                            eprintln!("selector: backfill: {e}");
                        }
                    }
                    last_backfill = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .expect("selector thread")
}
