//! `av2_chess::mate` against v1 on stored witness lines
//! (`av2-chess/tools/golden_mate.py` output): verify_mate_pv and the
//! AND/OR proof (verdict, worst run) for each variant must match.  Also
//! prints v1's cost per visited position (its `secs` over our `visited`,
//! which is v1's count: same search, same order), the input of the D1
//! calibration, and v2's own time.
//!
//! ```text
//! cargo run --release -p av2-prepare --example mate_equiv -- prod_mate.jsonl
//! ```

use av2_chess::mate::{Steps, prove_forced_mate, verify_mate_pv};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::time::Instant;

fn main() {
    let mut per_variant: BTreeMap<String, (u64, u64, u64, f64, f64)> = BTreeMap::new(); // n, mismatches, visited, v1 secs, v2 secs
    let mut verify_mismatch = 0;
    let mut examples = Vec::new();
    let mut verdicts: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut hint_visits: Vec<(u64, f64)> = Vec::new();
    for f in std::env::args().skip(1) {
        for l in BufReader::new(std::fs::File::open(&f).unwrap()).lines() {
            let l = l.unwrap();
            let Ok(r) = serde_json::from_str::<Value>(&l) else { continue };
            let fen = r["fen"].as_str().unwrap();
            let white = r["white"].as_bool().unwrap();
            let line: Vec<&str> = r["line"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
            let variant = r["variant"].as_str().unwrap().to_string();
            if variant == "hint" {
                let v = verify_mate_pv(fen, &line, white, &mut Steps::unlimited()).unwrap();
                if v != r["verify"].as_bool().unwrap() {
                    verify_mismatch += 1;
                }
            }
            let plies = r["plies"].as_u64().unwrap() as u32;
            let budget = r["budget"].as_u64().unwrap();
            let hint: Vec<&str> = if variant == "nohint" { vec![] } else { line.clone() };
            let t = Instant::now();
            let p = prove_forced_mate(fen, white, plies, budget, &hint, true, &mut Steps::unlimited()).unwrap();
            let secs = t.elapsed().as_secs_f64();
            let want_verdict = r["verdict"].as_str().unwrap();
            let want_run = r["run"].as_u64().map(|x| x as u32);
            let e = per_variant.entry(variant.clone()).or_default();
            e.0 += 1;
            e.2 += p.visited;
            e.3 += r["secs"].as_f64().unwrap();
            e.4 += secs;
            *verdicts.entry((variant.clone(), want_verdict.to_string())).or_default() += 1;
            if p.verdict.v1() != want_verdict || p.worst_run != want_run {
                e.1 += 1;
                if examples.len() < 10 {
                    examples
                        .push(format!("{variant} {fen} {line:?}: ours {:?} {:?}, v1 {want_verdict} {want_run:?}", p.verdict, p.worst_run));
                }
            }
            if variant == "hint" {
                hint_visits.push((p.visited, r["secs"].as_f64().unwrap()));
            }
        }
    }
    println!("verify_mate_pv mismatches: {verify_mismatch}");
    for (v, (n, bad, visited, s1, s2)) in &per_variant {
        println!(
            "{v:>7}: {n} proofs, {bad} mismatches, {visited} positions; v1 {:.1} us/position, v2 {:.2} us/position ({:.0}x)",
            s1 * 1e6 / *visited as f64,
            s2 * 1e6 / *visited as f64,
            s1 / s2
        );
    }
    for ((v, verdict), n) in &verdicts {
        println!("  {v} {verdict}: {n}");
    }
    // Calibration: the distribution of positions per hinted proof and v1's
    // time for it (cold memo).
    hint_visits.sort_by_key(|x| x.0);
    let q = |p: f64| hint_visits[((hint_visits.len() - 1) as f64 * p) as usize];
    if !hint_visits.is_empty() {
        for p in [0.5, 0.9, 0.99, 1.0] {
            let (n, s) = q(p);
            println!("  hinted proof p{:.0}: {n} positions, v1 {s:.3} s", p * 100.0);
        }
        let over: Vec<_> = hint_visits.iter().filter(|x| x.1 > 1.0).collect();
        println!("  hinted proofs over 1.0 s in v1 (cold): {} of {}", over.len(), hint_visits.len());
    }
    for e in examples {
        println!("  {e}");
    }
}
