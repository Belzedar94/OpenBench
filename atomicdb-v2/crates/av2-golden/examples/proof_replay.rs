//! The preparation stage on production's landings, with and without the
//! proof cache (`av2_chess::mate::ProofCache`, `av2_prepare::mate::proof_cache`).
//!
//! ```text
//! cargo run --release -p av2-golden --example proof_replay -- [--threads T] [--cache-mb N] [--no-compare] [--passes P] DIR...
//! ```
//!
//! Every `stage_a` golden case (a v1 landing: position, payload, task) is
//! prepared as the v2 service prepares it (`prepare_from`, D1 budget), in file
//! order, by `T` threads taking the next job.  First without the cache (every
//! proof searches), then with a fresh cache, `P` times over the same jobs (a
//! second pass stands for re-searches of the same positions).  For each run:
//! jobs per second, preparation time p50/p90/p99/max (all jobs, and the jobs
//! that had proof work), proof steps, the cache's hit rate.  Unless
//! `--no-compare`, every cached preparation must equal the uncached one
//! field by field (`Debug` of the whole `PreparedLanding`: proofs, verdicts,
//! steps spent, events, expansion).

use av2_chess::mate::ProofCache;
use av2_landing::prepare::{PrepareCtx, ProofBudget, Snapshot, prepare_from};
use av2_landing::{Search, TaskContext};
use av2_model::PosId;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct Job {
    fen: String,
    payload: Value,
    task_budget: Option<i64>,
}

fn job_of(case: &Value) -> Option<Job> {
    let first = case.get("queries")?.as_array()?.first()?;
    let fen = first.get("rows")?.as_array()?.first()?.as_array()?.get(1)?.as_str()?.to_string();
    let payload = case.pointer("/inputs/payload")?.clone();
    if payload.get("tb_wdl").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let task = av2_golden::stage_a::prepared(case);
    let task_budget = task.get("task").and_then(|t| t.get("budget_nodes")).and_then(Value::as_i64);
    Some(Job { fen, payload, task_budget })
}

/// Per job: microseconds, proof steps, the preparation's `Debug`.
type Out = (u64, u64, String);

fn run(jobs: &[Job], threads: usize) -> (f64, Vec<Option<Out>>) {
    let next = AtomicUsize::new(0);
    let mut out: Vec<Option<Out>> = (0..jobs.len()).map(|_| None).collect();
    let t0 = Instant::now();
    let parts: Vec<Vec<(usize, Out)>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        let Some(j) = jobs.get(k) else { break };
                        let search = Search::from_payload(&j.payload).unwrap_or_default();
                        let task = TaskContext { budget_nodes: j.task_budget, ..TaskContext::default() };
                        let snap =
                            Snapshot { pos: PosId(0), fen: j.fen.clone(), open: true, expanded: false, unmeasured: false, measured: false };
                        let ctx = PrepareCtx {
                            tables: None,
                            trusted: true,
                            submitter_trusted_beyond_tables: false,
                            budget: ProofBudget::Default,
                            recorded_tb: None,
                            now: 0,
                        };
                        let t = Instant::now();
                        let Ok(p) = prepare_from(&snap, &search, &task, &ctx) else { continue };
                        let us = t.elapsed().as_micros() as u64;
                        mine.push((k, (us, p.proof_steps, format!("{p:?}"))));
                    }
                    mine
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let wall = t0.elapsed().as_secs_f64();
    for (k, o) in parts.into_iter().flatten() {
        out[k] = Some(o);
    }
    (wall, out)
}

fn q(v: &[u64], f: f64) -> u64 {
    v.get(((v.len().max(1) - 1) as f64 * f).round() as usize).copied().unwrap_or(0)
}

fn report(name: &str, wall: f64, out: &[Option<Out>]) {
    let done: Vec<&Out> = out.iter().flatten().collect();
    let mut all: Vec<u64> = done.iter().map(|o| o.0).collect();
    let mut proof: Vec<u64> = done.iter().filter(|o| o.1 > 0).map(|o| o.0).collect();
    all.sort_unstable();
    proof.sort_unstable();
    let steps: u64 = done.iter().map(|o| o.1).sum();
    let ms = |v: u64| v as f64 / 1e3;
    println!(
        "{name}: {} jobs in {wall:.1} s = {:.1} jobs/s; prepare ms p50 {:.2} p90 {:.2} p99 {:.1} max {:.1}; \
         {} with proof work: p50 {:.1} p99 {:.1} ms; proof steps {steps} (charged to the budgets)",
        done.len(),
        done.len() as f64 / wall,
        ms(q(&all, 0.5)),
        ms(q(&all, 0.9)),
        ms(q(&all, 0.99)),
        ms(all.last().copied().unwrap_or(0)),
        proof.len(),
        ms(q(&proof, 0.5)),
        ms(q(&proof, 0.99)),
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut threads, mut cache_mb, mut compare, mut passes) = (4usize, 32usize, true, 2usize);
    let mut paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let val = |i: usize| args.get(i + 1).and_then(|v| v.parse::<usize>().ok()).expect("a number");
        match args[i].as_str() {
            "--threads" => threads = val(i),
            "--cache-mb" => cache_mb = val(i),
            "--passes" => passes = val(i),
            "--no-compare" => {
                compare = false;
                i -= 1;
            }
            p => {
                paths.push(PathBuf::from(p));
                i -= 1;
            }
        }
        i += 2;
    }
    let mut jobs = Vec::new();
    for f in av2_golden::read::case_files(&paths) {
        let Ok(cases) = av2_golden::read::open(&f) else { continue };
        for c in cases.flatten() {
            if c.get("kind").and_then(Value::as_str) == Some("stage_a")
                && let Some(j) = job_of(&c)
            {
                jobs.push(j);
            }
        }
    }
    println!("{} landings, {threads} threads, cache {cache_mb} MB", jobs.len());
    let base = if compare {
        av2_prepare::mate::set_proof_cache(None);
        let (wall, out) = run(&jobs, threads);
        report("no cache", wall, &out);
        Some(out)
    } else {
        None
    };
    let cache = Arc::new(ProofCache::new(cache_mb << 20, av2_prepare::mate::ONLINE_MATE_PROOF_STEPS));
    av2_prepare::mate::set_proof_cache(Some(cache.clone()));
    for pass in 1..=passes {
        let before = cache.stats();
        let (wall, out) = run(&jobs, threads);
        report(&format!("cache, pass {pass}"), wall, &out);
        let s = cache.stats();
        let (proofs, hits) = (s.proofs - before.proofs, s.hits - before.hits);
        println!(
            "  proofs {proofs}, hits {hits} ({:.1}%), searched {} positions ({} past the caller's limit), \
             outcomes held {} ({:.1} MB)",
            100.0 * hits as f64 / proofs.max(1) as f64,
            s.searched - before.searched,
            s.extended - before.extended,
            s.outcomes,
            s.outcome_bytes as f64 / 1048576.0
        );
        if let Some(base) = &base {
            let (mut same, mut diff, mut missing) = (0, 0, 0);
            for (k, (a, b)) in base.iter().zip(&out).enumerate() {
                match (a, b) {
                    (Some(a), Some(b)) if a.1 == b.1 && a.2 == b.2 => same += 1,
                    (None, None) => {}
                    (Some(_), Some(_)) => {
                        diff += 1;
                        if diff <= 3 {
                            println!("  DIFFERENT preparation for job {k}: {}", jobs[k].fen);
                        }
                    }
                    _ => missing += 1,
                }
            }
            println!("  against no cache: {same} identical, {diff} different, {missing} prepared on one side only");
        }
    }
}
