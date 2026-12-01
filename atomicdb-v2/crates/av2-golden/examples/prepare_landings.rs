//! Stage (a)'s preparers on production's landings: for every `stage_a`
//! golden case, prepare the landing as the v2 service would (payload, FEN
//! check, normalisation, expansion movegen, mate proofs with the D1 step
//! budget, the walks), time it, and compare the mate verdicts with the ones
//! v1 prepared (`notes.mate_proofs`, under its wall-clock allowance).
//!
//! ```text
//! cargo run --release -p av2-golden --example prepare_landings -- [--steps N|--unlimited] [--threads T] DIR...
//! ```

use av2_landing::prepare::{PrepareCtx, ProofBudget, Snapshot, prepare_from, proofs_from_v1};
use av2_landing::{Search, TaskContext};
use av2_model::PosId;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

/// (microseconds, proof steps, verdicts against v1).
type Prepared = (u64, u64, BTreeMap<&'static str, u64>);

struct Job {
    fen: String,
    payload: Value,
    task_budget: Option<i64>,
    v1: Value,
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
    let v1 = case.pointer("/notes/mate_proofs").cloned().unwrap_or(Value::Null);
    Some(Job { fen, payload, task_budget, v1 })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut budget = ProofBudget::Default;
    let mut threads = 6usize;
    let mut paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--steps" => {
                i += 1;
                budget = ProofBudget::Steps(Some(args[i].parse().expect("--steps N")));
            }
            "--unlimited" => budget = ProofBudget::Steps(None),
            "--threads" => {
                i += 1;
                threads = args[i].parse().expect("--threads T");
            }
            p => paths.push(PathBuf::from(p)),
        }
        i += 1;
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
    let n = jobs.len();
    let next = Mutex::new(0usize);
    let results: Mutex<Vec<Prepared>> = Mutex::new(Vec::new());
    let t0 = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let k = {
                        let mut g = next.lock().unwrap();
                        let k = *g;
                        *g += 1;
                        k
                    };
                    let Some(j) = jobs.get(k) else { break };
                    let search = Search::from_payload(&j.payload).unwrap_or_default();
                    let task = TaskContext { budget_nodes: j.task_budget, ..TaskContext::default() };
                    let snap =
                        Snapshot { pos: PosId(0), fen: j.fen.clone(), open: true, expanded: false, unmeasured: false, measured: false };
                    let ctx = PrepareCtx {
                        tables: None,
                        trusted: true,
                        submitter_trusted_beyond_tables: false,
                        budget: budget.clone(),
                        recorded_tb: None,
                        now: 0,
                    };
                    let t = Instant::now();
                    let Ok(p) = prepare_from(&snap, &search, &task, &ctx) else { continue };
                    let us = t.elapsed().as_micros() as u64;
                    // Verdicts: v2 against v1, by line.
                    let v1 = proofs_from_v1(&j.v1);
                    let mut cmp = BTreeMap::new();
                    for idx in v1.keys().chain(p.proofs.keys()).collect::<std::collections::BTreeSet<_>>() {
                        let a = v1.get(idx).map(|l| l.verdict_v1()).unwrap_or("-");
                        let b = p.proofs.get(idx).map(|l| l.verdict_v1()).unwrap_or("-");
                        let class: &'static str = match (a, b) {
                            (x, y) if x == y => "same",
                            ("INCONCLUSIVE", "PROVEN") => "v1 inconclusive, v2 proven",
                            ("PROVEN", "INCONCLUSIVE") => "v1 proven, v2 inconclusive",
                            ("-", _) => "v2 only",
                            (_, "-") => "v1 only",
                            _ => "other",
                        };
                        *cmp.entry(class).or_insert(0) += 1;
                    }
                    results.lock().unwrap().push((us, p.proof_steps, cmp));
                }
            });
        }
    });
    let wall = t0.elapsed().as_secs_f64();
    let r = results.into_inner().unwrap();
    let mut us: Vec<u64> = r.iter().map(|x| x.0).collect();
    us.sort_unstable();
    let mut steps: Vec<u64> = r.iter().map(|x| x.1).collect();
    steps.sort_unstable();
    let q = |v: &[u64], f: f64| v.get(((v.len().max(1) - 1) as f64 * f).round() as usize).copied().unwrap_or(0);
    let mut cmp: BTreeMap<&str, u64> = BTreeMap::new();
    for (_, _, c) in &r {
        for (k, v) in c {
            *cmp.entry(k).or_insert(0) += v;
        }
    }
    println!(
        "landings={n} prepared={} threads={threads} wall={wall:.1}s rate={:.0}/s\n  prepare us: mean={:.0} p50={} p90={} p99={} max={}\n  proof steps: p50={} p99={} max={}\n  verdicts vs v1: {cmp:?}",
        r.len(),
        r.len() as f64 / wall,
        us.iter().sum::<u64>() as f64 / us.len().max(1) as f64,
        q(&us, 0.5),
        q(&us, 0.9),
        q(&us, 0.99),
        us.last().copied().unwrap_or(0),
        q(&steps, 0.5),
        q(&steps, 0.99),
        steps.last().copied().unwrap_or(0),
    );
}
