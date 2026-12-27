//! av2-tree-climb: the size of an unsolved position's proof, from the moves
//! below it (jean_heibig, 27-Dec-2026: "backprop against high eval in our
//! tree and go down to lower evals").  Read-only, beside the live writer.
//!
//! ```text
//! av2-tree-climb --db DIR --formula A,B,C --lengths FILE [--per-band N] [--cap N] [--minutes M] [--seed S]
//! ```
//!
//! Sizes are log2 of positions.  A position without moves in the tree has
//! `A + B ln(eval) + C pieces`; a won one the size of its mate length
//! (`FILE`: one size a line, line k for k plies).  Upwards: the smallest move
//! where the winner moves, the sum of the replies where the loser does.  Reads
//! at most N positions below each sampled one, the nearest first.  `high`:
//! the share of the size that comes from won positions and evals of +10 up,
//! where the formula was measured.

use av2_model::{Core, Edge, GraphRead, PosId, Status};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use serde_json::json;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const BANDS: [i32; 10] = [50, 100, 200, 300, 400, 600, 800, 1000, 1500, 3000];
const WINDOW: u64 = 1_024;

struct Formula {
    a: f64,
    b: f64,
    c: f64,
    lengths: Vec<f64>,
}

/// A size in bits and the share of it from measured ground.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Bits {
    h: f64,
    high: f64,
}

const NEVER: Bits = Bits { h: f64::INFINITY, high: 0.0 };

impl Formula {
    /// The size of a position by itself; `None` without an eval.
    fn own(&self, c: &Core, win: Status, men: u32) -> Option<Bits> {
        match c.status() {
            Status::Unknown => {}
            s if s == win => {
                let h = c.mate().map_or(0.0, |m| self.lengths[usize::from(m).min(self.lengths.len() - 1)]);
                return Some(Bits { h, high: 1.0 });
            }
            _ => return Some(NEVER),
        }
        let e = f64::from(c.eval()?) * if win == Status::WhiteWin { 1.0 } else { -1.0 };
        if e < 1.0 {
            return Some(NEVER);
        }
        let h = (self.a + self.b * e.min(9_900.0).ln() + self.c * f64::from(men)).max(0.0);
        Some(Bits { h, high: f64::from(u8::from(e >= 1_000.0)) })
    }
}

fn men(g: &dyn GraphRead, id: PosId) -> u32 {
    let fen = g.fen(id).unwrap_or_default();
    fen.split(' ').next().unwrap_or("").chars().filter(char::is_ascii_alphabetic).count() as u32
}

/// The size of `root` from the moves below it, with the positions read;
/// `None` when its own moves say nothing.
fn climb(g: &dyn GraphRead, f: &Formula, root: PosId, win: Status, cap: usize) -> Option<(Bits, usize)> {
    let n = g.len();
    let mut at = HashMap::from([(root, 0usize)]);
    // The record as its parent sees it, and its moves, nearest first.
    let mut rows: Vec<(PosId, Core, Vec<usize>)> = vec![(root, g.core(root), Vec::new())];
    let mut kids: Vec<Edge> = Vec::new();
    let mut i = 0;
    while i < rows.len() && rows.len() < cap {
        let (id, c, _) = rows[i];
        if c.is_open() {
            kids.clear();
            g.children(id, &mut kids);
            let loser = c.black_to_move() == (win == Status::WhiteWin);
            // Replies the tree lacks: the position counts by itself.
            if !(loser && !c.expanded()) && kids.iter().all(|e| e.child.0 < n) {
                for e in &kids {
                    let k = *at.entry(e.child).or_insert_with(|| {
                        rows.push((e.child, g.edge_core(id, e), Vec::new()));
                        rows.len() - 1
                    });
                    rows[i].2.push(k);
                }
            }
        }
        i += 1;
    }
    let m = men(g, root);
    let mut val: Vec<Option<Bits>> = vec![None; rows.len()];
    for i in (0..rows.len()).rev() {
        let (_, c, next) = &rows[i];
        // A move back up the tree counts by its own eval.
        let v = |k: usize| val[k].or_else(|| f.own(&rows[k].1, win, m));
        let loser = c.black_to_move() == (win == Status::WhiteWin);
        let below = if next.is_empty() {
            None
        } else if loser {
            next.iter().map(|&k| v(k)).collect::<Option<Vec<_>>>().map(|v| {
                if v.iter().any(|b| b.h.is_infinite()) {
                    return NEVER;
                }
                let sum: f64 = v.iter().map(|b| b.h.exp2()).sum();
                Bits { h: sum.log2(), high: v.iter().map(|b| b.h.exp2() * b.high).sum::<f64>() / sum }
            })
        } else {
            next.iter().filter_map(|&k| v(k)).min_by(|a, b| a.h.total_cmp(&b.h))
        };
        if i == 0 {
            return below.map(|b| (b, rows.len()));
        }
        val[i] = below.or_else(|| f.own(c, win, m));
    }
    None
}

fn main() {
    let a = Args::parse();
    let p: Vec<f64> = a.get("formula").unwrap_or_else(|| die("--formula A,B,C")).split(',').map(|x| x.parse().unwrap_or_else(|_| die("--formula A,B,C"))).collect();
    let lengths = std::fs::read_to_string(a.path("lengths")).unwrap_or_else(|e| die(&e.to_string()));
    let lengths: Vec<f64> = lengths.lines().filter_map(|l| l.trim().parse().ok()).collect();
    if p.len() != 3 || lengths.is_empty() {
        die("a formula of three numbers and a file of lengths");
    }
    let f = Formula { a: p[0], b: p[1], c: p[2], lengths };
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let (per_band, cap) = (a.n("per-band", 1_500), a.n("cap", 20_000) as usize);
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 10));
    let mut x = a.n("seed", 1);
    let (mut band, mut windows) = ([0u64; BANDS.len()], 0u64);
    while band[..BANDS.len() - 1].iter().any(|&k| k < per_band) && Instant::now() < end {
        // splitmix64: windows in random places, the same for the same seed.
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let from = (z ^ (z >> 31)) % v.len().saturating_sub(WINDOW).max(1);
        windows += 1;
        for i in from..(from + WINDOW).min(v.len()) {
            let id = PosId(i);
            let c = v.core(id);
            let Some(e) = c.eval().map(i32::from).filter(|_| c.is_open() && c.expanded()) else { continue };
            let Some(b) = BANDS.iter().rposition(|&lo| e.abs() >= lo).filter(|&b| b + 1 < BANDS.len() && band[b] < per_band) else { continue };
            let Some(ext) = v.ext(id).filter(|x| x.nodes_invested > 0) else { continue };
            let win = if e > 0 { Status::WhiteWin } else { Status::BlackWin };
            let Some((s, read)) = climb(&v, &f, id, win, cap) else { continue };
            band[b] += 1;
            let h = s.h.is_finite().then_some(s.h);
            println!(
                "{}",
                json!({"fen": v.fen(id), "eval": e.abs(), "winner_moves": c.black_to_move() == (win == Status::BlackWin), "men": men(&v, id),
                    "nodes": ext.nodes_invested, "visits": ext.visits, "bits": h, "high": s.high, "read": read})
            );
            if Instant::now() >= end {
                break;
            }
        }
    }
    eprintln!("{}", json!({"windows": windows, "bands_from": BANDS, "by_band": band}));
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::record::F_EXPANDED;
    use av2_model::{Closure, Proof};
    use av2_rules::testkit::Fixture;

    #[test]
    fn the_smallest_move_and_the_sum_of_the_replies() {
        let f = Formula { a: 20.0, b: 0.0, c: 0.0, lengths: vec![0.0, 1.0, 2.0, 5.0] };
        let mut g = Fixture::new();
        // White wins and moves in `top`; Black in `a` and `b`.
        let top = g.named("top", false);
        let (a, b) = (g.named("a", true), g.named("b", true));
        let (c, d) = (g.named("c", false), g.named("d", false));
        g.closed(c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(3), None, "");
        g.closed(d, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(3), None, "");
        for (id, e) in [(top, 300), (a, 900), (b, 1200)] {
            g.set(id, |r| r.eval_cp = e);
        }
        for (p, m, k) in [(top, "a2a3", a), (top, "b2b3", b), (a, "a7a6", c), (a, "b7b6", d)] {
            g.edge(p, m, k);
            g.set(p, |r| r.set_flag(F_EXPANDED, true));
        }
        let (s, read) = climb(&g.g, &f, top, Status::WhiteWin, 100).unwrap();
        assert_eq!((s, read), (Bits { h: 6.0, high: 1.0 }, 5), "two replies of 5 bits");
        // A reply that is not lost ends that move: the other one, by its eval.
        let e = g.named("e", false);
        g.set(e, |r| r.eval_cp = -50);
        g.edge(a, "c7c6", e);
        assert_eq!(climb(&g.g, &f, top, Status::WhiteWin, 100).unwrap().0, Bits { h: 20.0, high: 1.0 });
        // Not every reply of `a` in the tree: `a` counts by its own eval.
        g.set(a, |r| r.set_flag(F_EXPANDED, false));
        g.set(b, |r| r.eval_cp = -10);
        assert_eq!(climb(&g.g, &f, top, Status::WhiteWin, 100).unwrap().0, Bits { h: 20.0, high: 0.0 });
    }
}