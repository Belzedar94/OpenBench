//! av2-tree-sizes: how big the proof of a solved position is in the tree,
//! next to the eval the position had (jean_heibig, 27-Dec-2026: calibration
//! of the entropy).  Read-only, beside the live writer.
//!
//! ```text
//! av2-tree-sizes --db DIR [--want N] [--per-band N] [--cap N] [--minutes M] [--seed S]
//! ```
//!
//! Looks at windows of ids in random places.  A line for every position
//! closed by its replies that still has an ordinary eval: its proof is one
//! winning move (the shortest mate) where the winner moves and every reply
//! where the loser does, each position once.  Where a search or the tables
//! closed a position the walk stops: `ends` counts those by mate length in
//! plies (`tb`: from the tables, `?`: no length), so their own size can be
//! added from the length.

use av2_model::{Closure, Edge, GraphRead, PosId, Status};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

/// Eval bands (centipawns for the winner) that fill up one by one.
const BANDS: [i32; 9] = [-9900, 0, 200, 400, 600, 800, 1000, 1500, 9900];
const WINDOW: u64 = 2_048;

struct Size {
    positions: u64,
    ends: BTreeMap<String, u64>,
}

/// The proof below `root`; `None` over `cap` positions, or where a reply is
/// not won (a record in the middle of a change).
fn size(g: &dyn GraphRead, root: PosId, cap: usize) -> Option<Size> {
    let n = g.len();
    let win = g.core(root).status();
    let (mut seen, mut todo, mut ends) = (HashSet::from([root]), vec![root], BTreeMap::new());
    let mut kids: Vec<Edge> = Vec::new();
    while let Some(id) = todo.pop() {
        let c = g.core(id);
        kids.clear();
        if c.closure() == Closure::Minimax {
            g.children(id, &mut kids);
        }
        if kids.iter().any(|e| e.child.0 >= n) {
            return None;
        }
        if kids.is_empty() {
            let k = if c.closure() == Closure::Tb { "tb".into() } else { c.mate().map_or("?".into(), |m| m.to_string()) };
            *ends.entry(k).or_default() += 1;
            continue;
        }
        if c.lost_to_move() {
            if kids.iter().any(|e| g.core(e.child).status() != win) {
                return None;
            }
        } else {
            let best = kids.iter().filter(|e| g.core(e.child).status() == win).min_by_key(|e| g.core(e.child).mate().unwrap_or(u16::MAX))?;
            kids = vec![*best];
        }
        for e in &kids {
            if seen.insert(e.child) {
                if seen.len() > cap {
                    return None;
                }
                todo.push(e.child);
            }
        }
    }
    Some(Size { positions: seen.len() as u64, ends })
}

fn main() {
    let a = Args::parse();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let (want, per_band, cap) = (a.n("want", 20_000), a.n("per-band", 4_000), a.n("cap", 300_000) as usize);
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 20));
    let (mut x, mut got, mut over, mut windows) = (a.n("seed", 1), 0u64, 0u64, 0u64);
    let mut band = [0u64; BANDS.len()];
    while got < want && Instant::now() < end {
        // splitmix64: windows in random places, the same for the same seed.
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let from = (z ^ (z >> 31)) % v.len().saturating_sub(WINDOW).max(1);
        windows += 1;
        for i in from..(from + WINDOW).min(v.len()) {
            let id = PosId(i);
            let c = v.core(id);
            if c.closure() != Closure::Minimax || !matches!(c.status(), Status::WhiteWin | Status::BlackWin) {
                continue;
            }
            let Some(e) = c.eval().map(i32::from).filter(|e| e.abs() < 9_900) else { continue };
            let e = if c.status() == Status::WhiteWin { e } else { -e };
            let b = BANDS.iter().rposition(|&lo| e >= lo).unwrap_or(0);
            if band[b] >= per_band {
                continue;
            }
            // Its own search, not a parent's claim.
            let Some(ext) = v.ext(id).filter(|x| x.nodes_invested > 0) else { continue };
            let Some(s) = size(&v, id, cap) else {
                over += 1;
                continue;
            };
            let Some(fen) = v.fen(id) else { continue };
            band[b] += 1;
            got += 1;
            println!(
                "{}",
                json!({"fen": fen, "winner": if c.status() == Status::WhiteWin { "white" } else { "black" }, "eval": e,
                    "nodes": ext.nodes_invested, "visits": ext.visits, "mate": c.mate(), "positions": s.positions, "ends": s.ends})
            );
            if Instant::now() >= end {
                break;
            }
        }
    }
    eprintln!("{}", json!({"positions": got, "left_out": over, "windows": windows, "bands_from": BANDS, "by_band": band}));
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::Proof;
    use av2_model::record::F_EXPANDED;
    use av2_rules::testkit::Fixture;

    #[test]
    fn one_winning_move_and_every_reply_each_position_once() {
        let mut f = Fixture::new();
        // The winner moves in `top`; the loser in `a` and `b`.
        let top = f.named("top", false);
        let (a, b) = (f.named("a", true), f.named("b", true));
        let (c, d) = (f.named("c", false), f.named("d", false));
        for (id, how, mate) in [(top, Closure::Minimax, 7), (a, Closure::Minimax, 6), (b, Closure::Minimax, 8), (c, Closure::MatePv, 5), (d, Closure::MatePv, 3)] {
            f.closed(id, Status::WhiteWin, how, Proof::Engine, Some(mate), None, "");
        }
        for (p, m, k) in [(top, "a2a3", a), (top, "b2b3", b), (a, "a7a6", c), (a, "b7b6", d), (a, "c7c6", d), (b, "a7a6", c)] {
            f.edge(p, m, k);
            f.set(p, |r| r.set_flag(F_EXPANDED, true));
        }
        let s = size(&f.g, top, 100).unwrap();
        assert_eq!(s.positions, 4, "top, a, c, d: b is the longer win");
        assert_eq!(s.ends, BTreeMap::from([("3".into(), 1), ("5".into(), 1)]));
        assert!(size(&f.g, top, 3).is_none(), "over the cap");
        let open = f.named("open", false);
        f.edge(a, "d7d6", open);
        assert!(size(&f.g, top, 100).is_none(), "a reply that is not won");
    }
}