//! The main lines the new net has not searched (math_god, 28-Dec-2026; v2
//! only): what is left to search again, or for the first time, where both
//! sides play well.
//!
//! # The walk
//!
//! From the start position, open positions only.  Each side plays its best
//! known move and every move at most [`WINDOW_CP`] worse.  The walk itself is
//! [`HeldWalk`](crate::held::HeldWalk): `lost` is what both sides gave away on
//! the way, and the lines where they gave away the least come first.  It reads
//! the evals the pages show, so an eval of the old net counts as they do.
//!
//! # What it lists
//!
//! 1. a position on these lines that nobody searched;
//! 2. one whose eval comes from a search of the old net;
//! 3. at a position with Black to move, every reply nobody searched that has
//!    no eval: to prove a White win each of them needs an answer.
//!
//! When a new eval moves the lines, the next walk lists what is on them now.

use crate::budget::rung_matching;
use crate::held::{HeldRow, HeldStep, rank_of};
use av2_model::record::F_NEW_NET;
use av2_model::{GraphRead, PosId};
use std::collections::BTreeMap;

/// A move this many centipawns worse than the best known one is still played.
pub const WINDOW_CP: i64 = 50;

/// The positions of one read that need a search.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MainCounts {
    /// Searched, and not by the new net: how many by the size of that search.
    pub again: BTreeMap<u64, usize>,
    /// Never searched.
    pub first: usize,
}

/// Read one batch of `(lost, position)`; no side effects, so a retried read is
/// the same step again.
pub fn main_step(g: &dyn GraphRead, batch: &[(i64, u64)]) -> (HeldStep, MainCounts) {
    let (mut out, mut counts, mut edges) = (HeldStep::default(), MainCounts::default(), Vec::new());
    let searched = |id: PosId| g.ext(id).filter(|x| x.visits > 0);
    for &(lost, pos) in batch {
        let id = PosId(pos);
        let c = g.core(id);
        if !c.is_open() {
            continue;
        }
        let row = |pos: u64| HeldRow { pos, rank: rank_of(lost) };
        match searched(id) {
            None => counts.first += 1,
            Some(x) if !c.flag(F_NEW_NET) => *counts.again.entry(rung_matching(x.searched_nodes().unwrap_or(0))).or_default() += 1,
            Some(_) => {}
        }
        if searched(id).is_none() || !c.flag(F_NEW_NET) {
            out.rows.push(row(pos));
        }
        edges.clear();
        g.children(id, &mut edges);
        let mut known = Vec::new();
        for e in &edges {
            let k = g.edge_core(id, e);
            match av2_rules::conv::best_known_eval(&k) {
                Some(v) => known.push((i64::from(v), e.child.0, k.is_open())),
                None if c.black_to_move() && searched(e.child).is_none() => out.rows.push(row(e.child.0)),
                None => {}
            }
        }
        let evals = known.iter().map(|k| k.0);
        let Some(best) = (if c.black_to_move() { evals.min() } else { evals.max() }) else { continue };
        let worse = known.iter().map(|&(v, child, open)| ((v - best).abs(), child, open));
        out.next.extend(worse.filter(|&(by, _, open)| open && by <= WINDOW_CP).map(|(by, child, _)| (lost + by, child)));
    }
    (out, counts)
}
