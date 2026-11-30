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
//! | (4) debt `enqueue_engine_debt` (cap 500) | not here yet: its scan reads every position (`arms::scan_engine_debt`) and needs a bounded, sliced reader first |
//! | (5) coverage, (6) adversarial, (7) autosolve95 | off in production |
//! | (8) repair-backlog walk | not here yet (needs the history rows of the projection) |
//! | (9) sweep16 drip | `Input::Sweep16 { Drip }` (`SweepOp::drip_default`: cap 256, user backlog 500) |
//! | (10) pool `top_up_analysis_pool(64)` | `Input::Pool { target: 64 }`, minted by the pn selector (`PipelineRules::selector`) |
//!
//! and the hourly `absorb_shadowed_tasks` cron (`atomicdb-absorb-zombies`):
//! `Input::Backfill` every hour.  A step that fails is logged and the next
//! one runs (v1's step isolation).  Analysis leases of silent workers are
//! recycled by the lease itself (Q-2.5, as in v1); the Tick runs between
//! passes too (`tick_every`), so solve leases and retention do not wait for
//! a pass.
//!
//! Metrics on `/metrics`: `av2_selector_passes_total`,
//! `av2_selector_step_failures_total`, `av2_selector_minted_total{step=...}`,
//! `av2_selector_last_pass_unix`.

use crate::Service;
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_queue::{Input, Output};
use std::collections::BTreeMap;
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
}

impl Default for SelectorConfig {
    fn default() -> SelectorConfig {
        SelectorConfig {
            interval: Duration::from_secs(120),
            tick_every: Duration::from_secs(30),
            pool_target: 64,
            sweep16: true,
            backfill_every: Duration::from_secs(3600),
        }
    }
}

#[derive(Default)]
pub struct SelectorStats {
    pub passes: AtomicU64,
    pub failures: AtomicU64,
    pub last_pass_unix: AtomicU64,
    pub minted: Mutex<BTreeMap<&'static str, u64>>,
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
        s
    }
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

/// One selector pass (PRI-6.1 order, production steps).  Returns
/// `(step, rows made)` and the failed steps.
pub fn pass(svc: &Svc, cfg: &SelectorConfig, stats: &SelectorStats, now: i64) -> (Vec<(&'static str, u64)>, Vec<String>) {
    let mut done = Vec::new();
    let mut failed = Vec::new();
    let mut run = |name: &'static str, input: Input| match step(svc, input) {
        Ok(o) => done.push((name, made(&o))),
        Err(e) => {
            stats.failures.fetch_add(1, Ordering::Relaxed);
            failed.push(format!("{name}: {e}"));
        }
    };
    run("solve-leases", Input::Tick { now });
    if cfg.sweep16 {
        run("sweep16", Input::Sweep16 { now, sweep: av2_queue::sweep::SweepOp::drip_default() });
    }
    run("pool", Input::Pool { now, target: Some(cfg.pool_target) });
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
    std::thread::Builder::new()
        .name("av2-selector".into())
        .spawn(move || {
            let mut last_pass: Option<Instant> = None;
            let mut last_tick = Instant::now();
            let mut last_backfill = Instant::now();
            let mut pass_no = 0u64;
            while !stop.load(Ordering::Relaxed) {
                if last_pass.is_none_or(|t| t.elapsed() >= cfg.interval) {
                    let t = Instant::now();
                    pass_no += 1;
                    let (done, failed) = pass(&svc, &cfg, &stats, now_ms());
                    let steps: BTreeMap<&str, u64> = done.iter().copied().collect();
                    eprintln!(
                        "{}",
                        serde_json::json!({"selector_pass": pass_no, "seconds": t.elapsed().as_secs_f64(), "steps": steps, "failed_steps": failed})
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
