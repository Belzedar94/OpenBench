//! The list of unsearched replies that hold evals back (Eclipsia,
//! 23-Dec-2026; v2 only): which positions reached by White's best moves,
//! against any Black reply, keep an old eval because Black still has replies
//! nobody searched (BKD-4.4), and which searches free them.
//!
//! # The walk
//!
//! From the start position, open positions only.  White plays the move the
//! tree stands on; Black plays every reply with a value.  A position's
//! `lost` is what Black gave away on the way there: the sum, over its own
//! moves, of how much worse than its best known reply each one is.  The walk
//! goes from the least `lost` up, like Dijkstra, in steps of
//! [`LOST_STEP`] centipawns, so the lines where Black plays best come first.
//!
//! # What it lists
//!
//! At a held position (its value is the last line of its own search, or its
//! own number, while the best reply known gives White more):
//!
//! 1. searched, and the reply its search likes best is searched too: every
//!    reply without a value.  Those searches free the eval.
//! 2. searched, and that best reply is not: that reply first.
//! 3. never searched: the position itself.  Its search says which reply is
//!    best and puts every legal reply in the tree (some are not there yet).
//!
//! The first kind goes before the other two ([`Rank`]); inside each, the
//! least `lost` first.
//!
//! # Reads
//!
//! Millions of positions: the walk is cut in batches ([`HeldWalk::batch`],
//! [`held_step`]), each a short read of the store, and the values may move
//! between two of them.  That is harmless: the list only offers searches,
//! and adoption checks each one again.

use av2_model::{GraphRead, PosId, Status};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

/// The walk orders `lost` in steps of this many centipawns, so a value that
/// moves a little does not rewrite the list.
pub const LOST_STEP: i64 = 10;
/// Positions per read.
pub const HELD_BATCH: usize = 1_000;
/// The walk's position budget (4.5M open positions on 23-Dec-2026).
pub const HELD_MAX_POSITIONS: usize = 20_000_000;

/// Where a row stands in its list: lower first, ties by row id.
pub type Rank = u32;
const SECOND: Rank = 1 << 24;
/// The caller's own rows come after those of the walk.
pub(crate) const LAST: Rank = 2 << 24;

/// A row to offer: the position to search and its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldRow {
    pub pos: u64,
    pub rank: Rank,
}

/// What one batch of positions says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldStep {
    pub(crate) next: Vec<(i64, u64)>,
    pub(crate) rows: Vec<HeldRow>,
    held: usize,
}

/// The place of a row where `lost` was given away.
pub(crate) fn rank_of(lost: i64) -> Rank {
    (lost / LOST_STEP).clamp(0, i64::from(SECOND) - 1) as Rank
}

/// Must a row that stands at `old` be written again, now that its place is
/// `new`?  Exact at the head of each part of a list, and the looser the
/// further down: one move of the main line's eval shifts every place a little,
/// and each walk wrote all the rows again.
pub(crate) fn out_of_place(old: Rank, new: Rank) -> bool {
    let (low, high) = (old.min(new), old.max(new));
    low / SECOND != high / SECOND || high - low > low % SECOND / 4
}

/// Read one batch of `(lost, position)`; no side effects, so a retried read
/// is the same step again.
pub fn held_step(g: &dyn GraphRead, batch: &[(i64, u64)]) -> HeldStep {
    let mut out = HeldStep::default();
    let mut edges = Vec::new();
    for &(lost, pos) in batch {
        let id = PosId(pos);
        let c = g.core(id);
        if c.status() != Status::Unknown {
            continue;
        }
        edges.clear();
        g.children(id, &mut edges);
        if !c.black_to_move() {
            let mv = if c.backed_move.is_none() { c.best_move } else { c.backed_move };
            out.next.extend(edges.iter().filter(|e| e.mv == mv).map(|e| (lost, e.child.0)));
            continue;
        }
        let values: Vec<(u64, i64)> =
            edges.iter().filter_map(|e| av2_rules::conv::best_known_eval(&g.edge_core(id, e)).map(|v| (e.child.0, i64::from(v)))).collect();
        let Some(best) = values.iter().map(|v| v.1).min() else { continue };
        out.next.extend(values.iter().map(|&(child, v)| (lost + v - best, child)));
        held_rows(g, id, &c, lost, &mut out);
    }
    out
}

/// The searches that free `id`, if replies nobody searched hold it.
fn held_rows(g: &dyn GraphRead, id: PosId, c: &av2_model::Core, lost: i64, out: &mut HeldStep) {
    let Some(value) = c.backed().map(i32::from) else { return };
    let show = av2_rules::backed::showcase_from_graph(g, id);
    let hold = av2_rules::backed::held_value(c, &show, av2_rules::config::three_rules()).or(c.eval().map(i32::from));
    if hold != Some(value) {
        return;
    }
    let kids = av2_rules::backed::children_of(g, id, &mut Vec::new());
    let missing: Vec<u64> = kids.iter().filter(|k| k.value.is_none()).map(|k| k.id.0).collect();
    let informed = kids.iter().filter_map(|k| k.value).min();
    if informed.is_none_or(|best| best <= value) || (c.expanded() && missing.is_empty()) {
        return;
    }
    out.held += 1;
    let near = rank_of(lost);
    let mut row = |pos: u64, rank: Rank| out.rows.push(HeldRow { pos, rank });
    if g.ext(id).is_none_or(|x| x.visits == 0) {
        row(id.0, SECOND + near);
        return;
    }
    match kids.iter().find(|k| k.mv == c.best_move) {
        Some(k) if k.value.is_none() => row(k.id.0, SECOND + near),
        _ => missing.iter().for_each(|&pos| row(pos, near)),
    }
}

/// The walk between its reads.
pub struct HeldWalk {
    seen: HashSet<u64>,
    queue: BinaryHeap<Reverse<(i64, u64)>>,
    listed: HashSet<u64>,
    rows: Vec<HeldRow>,
    max: usize,
    /// Held positions met.
    pub held: usize,
}

impl HeldWalk {
    pub fn new(root: u64, max: usize) -> HeldWalk {
        HeldWalk {
            seen: HashSet::new(),
            queue: BinaryHeap::from([Reverse((0, root))]),
            listed: HashSet::new(),
            rows: Vec::new(),
            max,
            held: 0,
        }
    }

    pub fn positions(&self) -> usize {
        self.seen.len()
    }

    /// The next positions to read: at most `size`, all within one step of
    /// `lost`.  Empty when the walk is over.
    pub fn batch(&mut self, size: usize) -> Vec<(i64, u64)> {
        let mut out: Vec<(i64, u64)> = Vec::new();
        while out.len() < size && self.seen.len() < self.max {
            let Some(&Reverse((lost, pos))) = self.queue.peek() else { break };
            if out.first().is_some_and(|f| f.0 / LOST_STEP != lost / LOST_STEP) {
                break;
            }
            self.queue.pop();
            if self.seen.insert(pos) {
                out.push((lost, pos));
            }
        }
        out
    }

    pub fn absorb(&mut self, step: HeldStep) {
        self.held += step.held;
        self.queue.extend(step.next.into_iter().filter(|n| !self.seen.contains(&n.1)).map(Reverse));
        let listed = &mut self.listed;
        self.rows.extend(step.rows.into_iter().filter(|r| listed.insert(r.pos)));
    }

    /// Did the walk see everything (and not stop at its budget)?
    pub fn complete(&self) -> bool {
        self.queue.is_empty()
    }

    /// The rows in list order.
    pub fn into_rows(mut self) -> Vec<HeldRow> {
        self.rows.sort_by_key(|r| r.rank);
        self.rows
    }
}
