//! The main lines, with the new net (math_god, 28-Dec-2026; v2 only): where
//! the best lines from the start still end in a search of the old net, one
//! move further is searched, and the evals above follow by themselves.
//!
//! # The walk
//!
//! From the start position, open positions only, by the evals the pages show.
//! `lost` is what both sides together gave away on the way: the sum of how
//! much worse than the best one each move is.  The walk itself is
//! [`HeldWalk`](crate::held::HeldWalk), the least `lost` first, and it goes on
//! up to the caller's limit (math_god and jean_heibig, 31-Dec-2026: a limit on
//! the whole line, not on each move).
//!
//! # What it lists
//!
//! Only moves that nobody searched, under positions whose own search is the
//! old net's; nothing is searched again (math_god, 31-Dec-2026):
//!
//! 1. with White to move, the best move;
//! 2. with Black to move, the replies whose eval keeps the line within the
//!    limit.  A reply without an eval counts as the last line of that search
//!    plus 1, as in the evals of the pages.
//!
//! When a new eval moves the lines, the next walk lists what is on them now.

use crate::held::{HeldRow, HeldStep, rank_of};
use av2_model::record::F_NEW_NET;
use av2_model::{GraphRead, PosId};
use av2_rules::backed::showcase_from_graph;
use av2_rules::conv::best_known_eval;

/// The most that both sides together give away on a line, in centipawns.
pub const TOTAL_CP: i64 = 200;

/// The list holds the best moves only, twice what the machines search in an
/// hour: it is made again every hour, and the whole of it (380,000 with a
/// limit of 200) would travel with every copy of the queue.
pub const MAIN_ROWS: usize = 50_000;

/// What one read met.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MainCounts {
    /// Positions whose own search is the old net's.
    pub old: usize,
    /// Of those, with Black to move and replies within the limit that are not
    /// in the tree yet: no list can hold them.
    pub absent: usize,
}

/// Read one batch of `(lost, position)`; no side effects, so a retried read is
/// the same step again.  `most` is the limit of a line.
pub fn main_step(g: &dyn GraphRead, batch: &[(i64, u64)], most: i64) -> (HeldStep, MainCounts) {
    let (mut out, mut counts, mut edges) = (HeldStep::default(), MainCounts::default(), Vec::new());
    for &(lost, pos) in batch {
        let id = PosId(pos);
        let c = g.core(id);
        if !c.is_open() {
            continue;
        }
        let (black, old) = (c.black_to_move(), !c.flag(F_NEW_NET));
        counts.old += usize::from(old);
        edges.clear();
        g.children(id, &mut edges);
        // Its open moves without an eval, and `(eval, move, open)` of the rest.
        let (mut bare, mut known) = (Vec::new(), Vec::new());
        for e in &edges {
            let k = g.edge_core(id, e);
            match best_known_eval(&k) {
                Some(v) => known.push((i64::from(v), e.child, k.is_open())),
                None if k.is_open() => bare.push(e.child),
                None => {}
            }
        }
        let absent = black && !c.expanded();
        let bound = (black && (absent || !bare.is_empty()))
            .then(|| showcase_from_graph(g, id).bound.and_then(|b| i16::try_from(b).ok()))
            .flatten()
            .map(|b| i64::from(g.of_search(id, b)) + 1);
        let evals = known.iter().map(|k| k.0).chain(bound);
        let Some(best) = (if black { evals.min() } else { evals.max() }) else { continue };
        let total = |v: i64| lost + (v - best).abs();
        if let Some(t) = bound.map(total).filter(|&t| old && t <= most) {
            out.rows.extend(bare.iter().map(|p| HeldRow { pos: p.0, rank: rank_of(t) }));
            counts.absent += usize::from(absent);
        }
        for (v, child, open) in known {
            let t = total(v);
            if !open || t > most {
                continue;
            }
            if g.ext(child).is_some_and(|x| x.visits > 0) || g.core(child).expanded() {
                out.next.push((t, child.0));
            } else if old && (black || t == lost) {
                out.rows.push(HeldRow { pos: child.0, rank: rank_of(t) });
            }
        }
    }
    (out, counts)
}
