//! av2-own-mate: what `POST /admin/own-mate-pass` would close, read beside
//! the live service and without writing.
//!
//! `av2-own-mate --db DIR [--every N] [--seed S] [--minutes M] [--threads T]
//! [--min-line-depth D] > LIST`
//!
//! One block of 65,536 positions in every `N` (1: the whole tree) goes
//! through the pass's own two steps, [`own_mate::look`] and
//! [`own_mate::prove`].  A line per candidate: key, id, verdict, the line's
//! plies, microseconds of the proof, its moves, the FEN after the first one.
//! `--budget N`: positions per proof.  The counts go to stderr, with where it
//! got to when the minutes ran out.  With `--ids` the positions are the ids on
//! standard input instead.
//!
//! `av2-own-mate --prove [--budget N] [--threads T] [--minutes M]` proves the
//! lines of such a list, read on standard input, without the tree: for a
//! machine that does not hold it.

use av2_model::{BlobRef, GraphRead, PosId};
use av2_server::maintenance::own_mate;
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const BLOCK: u64 = 1 << 16;

/// The verdict in a word, and the microseconds.
fn verdict(c: &own_mate::Candidate, budget: u64) -> (String, u64) {
    let t = Instant::now();
    let word = match own_mate::prove_within(c, budget) {
        Ok(Some(verdict)) => format!("{verdict:?}").to_lowercase(),
        Ok(None) => "line_fails".to_string(),
        Err(_) => "error".to_string(),
    };
    (word, t.elapsed().as_micros() as u64)
}

fn row(c: &own_mate::Candidate, word: &str, us: u64) -> String {
    format!("{} {} {word} {} {us} {} {}", c.hex, c.pos.0, c.line.len(), c.line.join(","), c.child_fen)
}

fn parse(l: &str) -> Option<own_mate::Candidate> {
    let f: Vec<&str> = l.trim().splitn(7, ' ').collect();
    let [hex, id, _, _, _, line, fen] = f[..] else { return None };
    Some(own_mate::Candidate {
        pos: PosId(id.parse().ok()?),
        child: PosId(0),
        child_fen: fen.to_string(),
        line: line.split(',').map(str::to_string).collect(),
        // After the loser's move the winner is to move.
        winner_white: fen.split_whitespace().nth(1)? == "w",
        analysis: BlobRef::NONE,
        hex: hex.to_string(),
    })
}

fn prove_list(a: &Args, budget: u64) {
    let rows: Vec<own_mate::Candidate> = std::io::stdin().lines().map_while(Result::ok).filter_map(|l| parse(&l)).collect();
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 5));
    let (next, out) = (AtomicU64::new(0), Mutex::new(std::io::stdout()));
    std::thread::scope(|s| {
        for _ in 0..a.n("threads", 2) {
            s.spawn(|| {
                while Instant::now() < end {
                    let Some(c) = rows.get(next.fetch_add(1, Ordering::Relaxed) as usize) else { break };
                    let (word, us) = verdict(c, budget);
                    let _ = writeln!(out.lock().unwrap(), "{}", row(c, &word, us));
                }
            });
        }
    });
    eprintln!("{} of {} lines", next.into_inner().min(rows.len() as u64), rows.len());
}

fn main() {
    let a = Args::parse();
    let budget = a.n("budget", av2_chess::mate::PROOF_BUDGET_POSITIONS);
    if a.flag("prove") {
        return prove_list(&a, budget);
    }
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let len = View::new(&maps).len();
    let (every, seed, depth) = (a.n("every", 1).max(1), a.n("seed", 0), a.n("min-line-depth", 0) as u32);
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 5));
    let ids: Option<Vec<u64>> =
        a.flag("ids").then(|| std::io::stdin().lines().map_while(Result::ok).filter_map(|l| l.trim().parse().ok()).collect());
    let blocks = len.div_ceil(BLOCK).saturating_sub(seed % every).div_ceil(every);
    let blocks = ids.as_ref().map_or(blocks, |i| i.len() as u64);
    let (next, done, out) = (AtomicU64::new(0), AtomicU64::new(0), Mutex::new(std::io::stdout()));
    let sums: Mutex<BTreeMap<String, u64>> = Mutex::default();
    std::thread::scope(|s| {
        for _ in 0..a.n("threads", 2) {
            s.spawn(|| {
                let v = View::new(&maps);
                let (mut buf, mut n) = (Vec::new(), BTreeMap::<String, u64>::new());
                while Instant::now() < end {
                    let b = next.fetch_add(1, Ordering::Relaxed);
                    if b >= blocks {
                        break;
                    }
                    let from = (seed % every + b * every) * BLOCK;
                    let some = match &ids {
                        Some(i) => i[b as usize]..i[b as usize] + 1,
                        None => from..(from + BLOCK).min(len),
                    };
                    for id in some {
                        let c = match own_mate::look(&v, PosId(id), depth, &mut buf) {
                            None => continue,
                            Some(Err(why)) => {
                                *n.entry(format!("skipped_{}", why.word())).or_default() += 1;
                                continue;
                            }
                            Some(Ok(c)) => c,
                        };
                        let (word, us) = verdict(&c, budget);
                        *n.entry(word.clone()).or_default() += 1;
                        *n.entry("proof_us".into()).or_default() += us;
                        let _ = writeln!(out.lock().unwrap(), "{}", row(&c, &word, us));
                    }
                    done.fetch_add(1, Ordering::Relaxed);
                }
                let mut all = sums.lock().unwrap();
                for (k, x) in n {
                    *all.entry(k).or_default() += x;
                }
            });
        }
    });
    let sums = sums.into_inner().unwrap();
    eprintln!("{}", json!({"tree": len, "every": every, "blocks": blocks, "blocks_done": done.into_inner(), "counts": sums}));
}
