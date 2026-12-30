//! av2-tb-lines: open positions whose own search, kept in the tree, says that
//! White wins in the tables, and what TB-3.1 says to its lines today: as it is
//! and with the check where a line enters the tables (`AV2_TB_LINE_ENTRY`).
//! Read-only, beside the live writer (Max and jean_heibig, 30-Dec-2026).
//!
//! `av2-tb-lines --db DIR --tb-paths A;B [--threads T] [--minutes M]
//! [--every N] [--seed S] > LIST`
//!
//! A line per position with White to move and a value of 9,000 to 9,500:
//! key, id, men, what the best of its lines says, that line's plies and the
//! men at its end, and the number of the stored showcase.  `stands`: it closes as the rule is; `entry`: only with the
//! check at the tables' entry; `refused`: with neither; `against`: the tables
//! say no win; `outside`: no line ends in the tables; `none`: no line.

use av2_chess::mate::Steps;
use av2_model::{GraphRead, PosId};
use av2_prepare::{line, tb::ServerTables};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const BLOCK: u64 = 1 << 16;
const TOP: i32 = av2_rules::bands::TB_TOP;

fn tables(paths: &str, entry: bool) -> ServerTables {
    let tb = av2_tb::Tablebases::open_list_with(paths, av2_tb::Access::Mmap);
    ServerTables::new(tb, 6).with_tb_line_entry(entry)
}

/// What the lines of one search say: the word, the plies, the men at the end.
fn say(old: &ServerTables, new: &ServerTables, fen: &str, lines: &[Value]) -> (&'static str, usize, usize) {
    let legal: Vec<String> = av2_chess::legal_moves(fen).unwrap_or_default();
    let mut best = ("none", 0, 0);
    let rank = |w: &str| ["none", "outside", "against", "refused", "entry", "stands"].iter().position(|x| *x == w);
    for ln in lines {
        if line::has_mate(ln) || line::eval_cp_int(ln).is_none_or(|e| e < 9_000 || e > i64::from(TOP)) {
            continue;
        }
        let Some(pv) = line::pv(ln) else { continue };
        let refs: Vec<&str> = pv.iter().map(String::as_str).collect();
        let end = av2_chess::mate::walk_pv(fen, &refs, &mut Steps::unlimited()).ok().flatten().and_then(|f| f.last().cloned());
        let men = end.as_deref().map_or(0, av2_chess::piece_count);
        let mut events = Vec::new();
        let word = if old.prepare_tb_line(fen, ln, &legal, &mut Steps::unlimited(), &mut events).is_some() {
            "stands"
        } else if new.prepare_tb_line(fen, ln, &legal, &mut Steps::unlimited(), &mut Vec::new()).is_some() {
            "entry"
        } else if let Some(e) = events.first() {
            if e.payload.get("reason") == Some(&json!("fifty-move-margin")) { "refused" } else { "against" }
        } else {
            "outside"
        };
        if rank(word) > rank(best.0) {
            best = (word, pv.len(), men);
        }
    }
    best
}

fn main() {
    let a = Args::parse();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let len = View::new(&maps).len();
    let paths = a.path("tb-paths").to_string_lossy().into_owned();
    let (old, new) = (tables(&paths, false), tables(&paths, true));
    let (every, seed) = (a.n("every", 1).max(1), a.n("seed", 0));
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 5));
    let blocks = len.div_ceil(BLOCK).saturating_sub(seed % every).div_ceil(every);
    let (next, done, out) = (AtomicU64::new(0), AtomicU64::new(0), Mutex::new(std::io::BufWriter::new(std::io::stdout())));
    let sums: Mutex<BTreeMap<String, u64>> = Mutex::default();
    std::thread::scope(|s| {
        for _ in 0..a.n("threads", 2) {
            s.spawn(|| {
                let (v, mut n) = (View::new(&maps), BTreeMap::<String, u64>::new());
                while Instant::now() < end {
                    let b = next.fetch_add(1, Ordering::Relaxed);
                    if b >= blocks {
                        break;
                    }
                    let from = (seed % every + b * every) * BLOCK;
                    for id in from..(from + BLOCK).min(len) {
                        let c = v.core(PosId(id));
                        if !c.is_open() || c.black_to_move() || !c.eval().is_some_and(|e| (9_000..=TOP).contains(&i32::from(e))) {
                            continue;
                        }
                        let Some(x) = v.ext(PosId(id)).filter(|x| x.visits > 0) else {
                            *n.entry("not_searched".into()).or_default() += 1;
                            continue;
                        };
                        let Some(fen) = v.fen(PosId(id)) else { continue };
                        let stored: Vec<Value> = v.blob(x.analysis).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
                        let lines = av2_landing::showcase::Stored::split(&stored).current;
                        let (word, plies, at_end) = say(&old, &new, &fen, &lines);
                        *n.entry(word.into()).or_default() += 1;
                        let men = av2_chess::piece_count(&fen);
                        let key = av2_chess::key_of(&fen).to_hex();
                        let _ = writeln!(out.lock().unwrap(), "{key} {id} {men} {word} {plies} {at_end} {}", x.analysis.0);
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
    let _ = out.into_inner().unwrap().flush();
    let sums = sums.into_inner().unwrap();
    eprintln!("{}", json!({"tree": len, "every": every, "blocks": blocks, "blocks_done": done.into_inner(), "counts": sums}));
}
