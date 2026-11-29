//! How often v1's job stream asks the same mate proof again: the hit rate an
//! outcome cache (`av2_chess::mate::ProofCache`) can reach on the shadow's
//! facts.
//!
//! ```text
//! cargo run --release -p av2-landing --example proof_stream -- STORE/archive STORE/log
//! ```
//!
//! Reads the `SearchLanded` facts (v1's `IngestJob` payloads, as the
//! follower logged them) straight from the segment files, read-only, in
//! sequence order.  A proof is named by what fixes its course without the
//! FEN at hand: the searched position's key, the line (first move and the
//! rest, which is the hint) and the side the mate score names; the proof's
//! root is the position after the first move and its horizon the line's
//! length plus two, so equal names are equal proofs (two parents reaching one
//! root with the same rest count as two names: the rate is a lower bound).
//! Lines are counted when they have a mate score and a PV that starts with
//! the line's move (the candidates of `prepare_mate_proofs` before the PV is
//! verified).

use av2_facts::Fact;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

fn main() {
    let dirs: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    // name -> (times seen, index of the last job that asked it)
    let mut seen: HashMap<String, (u32, u64)> = HashMap::new();
    let mut positions: HashMap<String, u32> = HashMap::new();
    // The root of each line, named by (position, first move): how often the
    // same root is proved again with another hint or horizon.
    let mut roots: HashMap<String, u32> = HashMap::new();
    let (mut jobs, mut mate_jobs, mut lines, mut repeats, mut full_hit_jobs) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut gaps: Vec<u64> = Vec::new();
    let (mut first_ms, mut last_ms) = (i64::MAX, 0i64);
    let mut last_seq = 0u64;
    for d in &dirs {
        av2_store::log::for_each_frame(d, |_, fr| {
            if fr.seq <= last_seq {
                return Ok(());
            }
            last_seq = fr.seq;
            let Ok(facts) = av2_facts::decode_all(fr.facts) else { return Ok(()) };
            for f in facts {
                let Fact::SearchLanded(l) = f else { continue };
                jobs += 1;
                *positions.entry(l.position.clone()).or_insert(0) += 1;
                if l.received_unix_ms > 0 {
                    first_ms = first_ms.min(l.received_unix_ms);
                    last_ms = last_ms.max(l.received_unix_ms);
                }
                let Ok(p) = serde_json::from_str::<Value>(&l.payload.0) else { continue };
                let Some(ls) = p.get("lines").and_then(Value::as_array) else { continue };
                let (mut n, mut hit) = (0, 0);
                for ln in ls {
                    let Some(mate) = ln.get("mate").and_then(Value::as_f64) else { continue };
                    let Some(pv) = ln.get("pv").and_then(Value::as_array) else { continue };
                    let pv: Vec<&str> = pv.iter().filter_map(Value::as_str).collect();
                    if pv.is_empty() || ln.get("move").and_then(Value::as_str) != Some(pv[0]) {
                        continue;
                    }
                    n += 1;
                    lines += 1;
                    *roots.entry(format!("{}|{}|{}", l.position, pv[0], mate > 0.0)).or_insert(0) += 1;
                    let name = format!("{}|{}|{}", l.position, pv.join(" "), mate > 0.0);
                    let e = seen.entry(name).or_insert((0, jobs));
                    if e.0 > 0 {
                        repeats += 1;
                        hit += 1;
                        gaps.push(jobs - e.1);
                    }
                    e.0 += 1;
                    e.1 = jobs;
                }
                if n > 0 {
                    mate_jobs += 1;
                    if hit == n {
                        full_hit_jobs += 1;
                    }
                }
            }
            Ok(())
        })
        .unwrap_or_else(|e| {
            // A live log may end in a frame being written: keep what was read.
            eprintln!("{}: {e}", d.display());
            0
        });
    }
    gaps.sort_unstable();
    let q = |f: f64| gaps.get(((gaps.len().max(1) - 1) as f64 * f) as usize).copied().unwrap_or(0);
    let hours = (last_ms - first_ms).max(0) as f64 / 3.6e6;
    println!(
        "{jobs} jobs over {hours:.1} h; {mate_jobs} with mate lines ({:.1}%), {lines} mate lines",
        100.0 * mate_jobs as f64 / jobs.max(1) as f64
    );
    println!(
        "distinct proofs {}; lines asking a proof already asked: {repeats} ({:.1}%); jobs whose every mate line was asked before: {full_hit_jobs} ({:.1}% of jobs with mate lines)",
        seen.len(),
        100.0 * repeats as f64 / lines.max(1) as f64,
        100.0 * full_hit_jobs as f64 / mate_jobs.max(1) as f64
    );
    println!(
        "jobs since the same proof was last asked: p10 {} p50 {} p90 {} p99 {} max {}",
        q(0.1),
        q(0.5),
        q(0.9),
        q(0.99),
        gaps.last().copied().unwrap_or(0)
    );
    let again = |m: &HashMap<String, u32>| m.values().map(|&c| c.saturating_sub(1) as u64).sum::<u64>();
    println!(
        "positions searched {} (jobs on a position searched before: {}); line roots {} (lines on a root seen before: {})",
        positions.len(),
        again(&positions),
        roots.len(),
        again(&roots)
    );
    println!("example names: {:?}", seen.keys().take(3).collect::<Vec<_>>());
    let mut counts: Vec<u32> = seen.values().map(|v| v.0).collect();
    counts.sort_unstable();
    let multi = counts.iter().filter(|&&c| c > 1).count();
    println!("proofs asked more than once: {multi}; most asked: {:?}", counts.iter().rev().take(5).collect::<Vec<_>>());
}
