//! Old build against new on v1's proof corpus: for every line of
//! `prod_mate.jsonl` and several step budgets (the landing's 140,000 among
//! them), write the verdict, the worst run, the positions entered and the
//! steps left, one line per proof.  Two builds (before and after a change to
//! the proof search or the library) must write identical files.
//!
//! ```text
//! cargo run --release -p av2-chess --example proof_dump -- prod_mate.jsonl out.txt [threads]
//! ```

use av2_chess::mate::{Steps, prove_forced_mate};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

fn main() {
    let mut args = std::env::args().skip(1);
    let file = args.next().expect("prod_mate.jsonl");
    let out = args.next().expect("out.txt");
    let threads: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(2);
    let lines: Vec<Value> =
        BufReader::new(std::fs::File::open(&file).unwrap()).lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
    let results: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    let Some(r) = lines.get(k) else { break };
                    let fen = r["fen"].as_str().unwrap();
                    let white = r["white"].as_bool().unwrap();
                    let plies = r["plies"].as_u64().unwrap() as u32;
                    let budget = r["budget"].as_u64().unwrap();
                    let line: Vec<&str> = r["line"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
                    let hint: Vec<&str> = if r["variant"] == "nohint" { vec![] } else { line };
                    let mut s = format!("{k} {fen} {white} {plies} {budget} {hint:?}");
                    for b in [1_000u64, 7_000, 30_000, 140_000] {
                        let mut st = Steps::new(b);
                        let p = prove_forced_mate(fen, white, plies, budget, &hint, true, &mut st).unwrap();
                        s.push_str(&format!(" | {b}: {:?} {:?} {} {}", p.verdict, p.worst_run, p.visited, st.left()));
                    }
                    results.lock().unwrap().push((k, s));
                }
            });
        }
    });
    let mut r = results.into_inner().unwrap();
    r.sort();
    let mut w = std::io::BufWriter::new(std::fs::File::create(&out).unwrap());
    for (_, s) in &r {
        writeln!(w, "{s}").unwrap();
    }
    println!("{} lines x 4 budgets written to {out}", r.len());
}
