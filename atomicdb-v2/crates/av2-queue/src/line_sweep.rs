//! The line sweep (seaside_cliff, 28-Dec-2026; v2 only): from one position,
//! which searches does a person's sweep ask for next?
//!
//! # The rule
//!
//! - White to move: only the top move (the move the tree stands on, else the
//!   move of the position's own search), searched or not.  A position without
//!   one is the end of a line: the sweep asks for the position itself.
//! - Black to move: it asks for every open reply nobody has searched, and
//!   goes down the replies with a search of their own or below them.  The
//!   best of them is always followed on the main line; any other only when its
//!   eval is below the limit the person set.  Without a limit the sweep is
//!   the main line alone.
//! - Solved positions are left alone.
//!
//! A person may also want the leaves below an eval checked, with the replies
//! above or instead of them ([`Goal`]).  A leaf is a move nobody has searched,
//! in a position with a search of its own, whose line gave the move its eval.
//! The sweep asks for the position after it ([`Ask::Leaf`]).  It goes down
//! every Black reply below that eval to find them (seaside_cliff,
//! 29-Dec-2026), and takes the top move of a White position and all the
//! replies below the eval of a Black one.
//!
//! So it verifies a PV one move at a time: with the result in, the leaf is one
//! move further, and it is taken again only while the eval is still below the
//! number.  In 630 lines verified as a whole before, below +12, that is 2.4
//! searches a leaf instead of 6.7, and 617 end on the same side of +12 (Max
//! and seaside_cliff, 29-Dec-2026).
//!
//! # What it is not
//!
//! It buys nothing and changes nothing.  [`Walk`] says what is missing now;
//! the caller asks for it through the ordinary request door, and walks again
//! when results have arrived.  [`next_asks`] keeps a sweep inside its cap and
//! never asks for a position twice.
//!
//! # Reads
//!
//! The walk is cut in batches ([`Walk::batch`], [`step`]), each a short read
//! of the store, like `held`.  Values may move between two batches; the
//! request door checks every position again.

use av2_model::{GraphRead, Move, PosId, Status};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

/// Positions per read.
pub const SWEEP_BATCH: usize = 1_000;
/// The walk's position budget.
pub const SWEEP_MAX_POSITIONS: usize = 500_000;

/// A position the walk stands on.  The order is the order of the walk: the
/// main line first, then the side lines that cost Black least, nearest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Node {
    /// Only the hunt for weak leaves comes here: no reply is asked for.  These
    /// go last, so a position is never taken for one of them when the limit
    /// of the replies reaches it too.
    pub far: bool,
    /// Not on the main line.
    pub side: bool,
    /// What Black gave away on the way here, in centipawns.
    pub lost: i64,
    pub ply: u32,
    pub pos: u64,
    /// The worst eval for Black among the side replies on the way here: a
    /// sweep comes here only with a limit above it.  [`ALWAYS`]: the main line.
    pub need: i32,
}

/// [`Node::need`] of a position every sweep reaches.
pub const ALWAYS: i32 = i32::MIN;

/// What a person's sweep goes after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Goal {
    /// The replies are asked for on the main line and after Black replies with
    /// an eval below this, in centipawns from White's side.
    pub limit: Option<i32>,
    /// Ask for the Black replies nobody has searched.
    pub replies: bool,
    /// Verify the PV at the leaves with an eval below this.
    pub weak: Option<i32>,
}

impl Goal {
    /// The replies alone: every sweep before 29-Dec-2026.
    pub fn replies(limit: Option<i32>) -> Goal {
        Goal { limit, replies: true, weak: None }
    }
}

/// A search that is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ask {
    /// This position.
    Position(u64),
    /// Every legal reply of this position: the tree does not hold them yet.
    RepliesOf(u64),
    /// This position, reached by a leaf.
    Leaf(u64),
}

/// What one batch says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Step {
    next: Vec<Node>,
    asks: Vec<(Node, Ask)>,
    under: Vec<u64>,
    /// `(position, the one before it, the move)` of all the above.
    from: Vec<(u64, u64, Move)>,
}

/// Has anybody searched it, or anything below it?  Its eval leads on.
fn explored(g: &dyn GraphRead, id: PosId) -> bool {
    g.ext(id).is_some_and(|x| x.nodes_invested != 0 || x.backed_nodes != 0)
}

/// Has it a search of its own, whose lines may be verified?  Without one a
/// reply is asked for, as `request::is_unexplored` does.
fn own_search(g: &dyn GraphRead, id: PosId) -> bool {
    g.ext(id).is_some_and(|x| x.nodes_invested != 0)
}

/// The way to a leaf with this eval after `at`: only a sweep whose number is
/// above the eval too takes it.
fn leaf(at: Node, eval: Option<i32>) -> Node {
    Node { need: at.need.max(eval.unwrap_or(ALWAYS)), ..at }
}

/// Read one batch; no side effects.
pub fn step(g: &dyn GraphRead, batch: &[Node], goal: Goal) -> Step {
    let mut out = Step::default();
    let mut edges = Vec::new();
    for &at in batch {
        let id = PosId(at.pos);
        let c = g.core(id);
        if c.status() != Status::Unknown {
            continue;
        }
        edges.clear();
        g.children(id, &mut edges);
        let below = |far: bool, side: bool, lost: i64, pos: PosId, need: i32| Node { far, side, lost, ply: at.ply + 1, pos: pos.0, need };
        let weak = |v: Option<i32>| v.zip(goal.weak).is_some_and(|(v, w)| v < w);
        if !c.black_to_move() {
            let mv = if c.backed_move.is_none() { c.best_move } else { c.backed_move };
            match edges.iter().find(|e| !mv.is_none() && e.mv == mv) {
                Some(e) => {
                    let eval = av2_rules::conv::best_known_eval(&c);
                    if weak(eval) && own_search(g, id) && g.core(e.child).status() == Status::Unknown && !explored(g, e.child) {
                        out.asks.push((leaf(at, eval), Ask::Leaf(e.child.0)));
                    }
                    out.from.push((e.child.0, at.pos, e.mv));
                    out.next.push(below(at.far, at.side, at.lost, e.child, at.need));
                }
                None => out.asks.push((at, Ask::Position(at.pos))),
            }
            continue;
        }
        let replies = goal.replies && !at.far;
        if !c.expanded() && replies {
            out.asks.push((at, Ask::RepliesOf(at.pos)));
            continue;
        }
        let mut known: Vec<(PosId, i32)> = Vec::new();
        let own = goal.weak.is_some() && own_search(g, id);
        let mut met = HashSet::new();
        for e in edges.iter().filter(|e| met.insert(e.child)) {
            if g.core(e.child).status() != Status::Unknown {
                continue;
            }
            out.from.push((e.child.0, at.pos, e.mv));
            let eval = av2_rules::conv::best_known_eval(&g.edge_core(id, e));
            if let Some(v) = eval.filter(|_| explored(g, e.child)) {
                known.push((e.child, v));
                if replies && !own_search(g, e.child) {
                    out.asks.push((below(at.far, at.side, at.lost, e.child, at.need), Ask::Position(e.child.0)));
                }
                continue;
            }
            if own && weak(eval) {
                out.asks.push((leaf(at, eval), Ask::Leaf(e.child.0)));
            }
            if replies {
                out.asks.push((below(at.far, at.side, at.lost, e.child, at.need), Ask::Position(e.child.0)));
            }
        }
        let Some(best) = known.iter().map(|k| k.1).min() else { continue };
        let main = if at.side { None } else { known.iter().find(|k| k.1 == best).map(|k| k.0) };
        for &(child, v) in &known {
            let low = goal.limit.is_some_and(|l| v < l);
            if low {
                out.under.push(child.0);
            }
            let on_main = main == Some(child);
            if low || on_main || weak(Some(v)) {
                let need = if on_main { ALWAYS } else { at.need.max(v) };
                let far = at.far || !(low || on_main);
                out.next.push(below(far, !on_main, at.lost + i64::from(v) - i64::from(best), child, need));
            }
        }
    }
    out
}

/// The walk between its reads.
pub struct Walk {
    seen: HashSet<u64>,
    queue: BinaryHeap<Reverse<Node>>,
    asks: Vec<(Node, Ask)>,
    asked: HashSet<Ask>,
    under: HashSet<u64>,
    from: HashMap<u64, (u64, Move)>,
    root: u64,
    max: usize,
}

impl Walk {
    pub fn new(root: u64, max: usize) -> Walk {
        Walk {
            seen: HashSet::new(),
            queue: BinaryHeap::from([Reverse(Node { far: false, side: false, lost: 0, ply: 0, pos: root, need: ALWAYS })]),
            asks: Vec::new(),
            asked: HashSet::new(),
            under: HashSet::new(),
            from: HashMap::new(),
            root,
            max,
        }
    }

    /// The next positions to read, at most `size`; empty when the walk is
    /// over.  The main line goes alone and first, so a position on it is
    /// never taken for one of a side line, and the [`Node::far`] ones last.
    pub fn batch(&mut self, size: usize) -> Vec<Node> {
        let mut out: Vec<Node> = Vec::new();
        while out.len() < size && self.seen.len() < self.max {
            let Some(&Reverse(n)) = self.queue.peek() else { break };
            if out.first().is_some_and(|f| (f.far, f.side) != (n.far, n.side)) {
                break;
            }
            self.queue.pop();
            if self.seen.insert(n.pos) {
                out.push(n);
            }
        }
        out
    }

    pub fn absorb(&mut self, step: Step) {
        self.queue.extend(step.next.into_iter().filter(|n| !self.seen.contains(&n.pos)).map(Reverse));
        let asked = &mut self.asked;
        self.asks.extend(step.asks.into_iter().filter(|a| asked.insert(a.1)));
        self.under.extend(step.under);
        for (pos, before, mv) in step.from {
            if pos != self.root {
                self.from.entry(pos).or_insert((before, mv));
            }
        }
    }

    /// The moves from the root to a position the walk met, as it met it
    /// first.  A position gets its way when the one before it is read, so
    /// the way back always ends at the root.
    pub fn line(&self, pos: u64) -> Vec<Move> {
        let mut out = Vec::new();
        let mut at = pos;
        while let Some(&(before, mv)) = self.from.get(&at) {
            out.push(mv);
            at = before;
        }
        out.reverse();
        out
    }

    /// Did the walk see everything (and not stop at its budget)?
    pub fn complete(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn positions(&self) -> usize {
        self.seen.len()
    }
    /// Searched Black replies below the limit.
    pub fn under(&self) -> usize {
        self.under.len()
    }
    /// The missing searches as the walk met them, without their order.
    pub fn found(&self) -> &[(Node, Ask)] {
        &self.asks
    }
    /// The missing searches, the main line first.
    pub fn asks(&self) -> Vec<Ask> {
        let mut asks = self.asks.clone();
        asks.sort_by_key(|a| a.0);
        asks.into_iter().map(|a| a.1).collect()
    }
    pub fn into_asks(self) -> Vec<Ask> {
        self.asks()
    }
}

/// The whole walk over one graph (tests, tools, a preview over a snapshot).
pub fn walk(g: &dyn GraphRead, root: u64, goal: Goal, max: usize) -> Walk {
    let mut w = Walk::new(root, max);
    loop {
        let batch = w.batch(SWEEP_BATCH);
        if batch.is_empty() {
            return w;
        }
        w.absorb(step(g, &batch, goal));
    }
}

/// What every limit at once would find (Max, 28-Dec-2026: "nobody can guess
/// the limit").  The walk goes in the order of [`Node::need`], the smallest
/// first, so whenever it stops, all that is missing below [`Ladder::known_to`]
/// has been found.
pub struct Ladder {
    need: HashMap<u64, i32>,
    queue: BinaryHeap<Reverse<(i32, u64)>>,
    asks: HashMap<Ask, i32>,
    reads: usize,
    max: usize,
}

impl Ladder {
    pub fn new(root: u64, max: usize) -> Ladder {
        Ladder {
            need: HashMap::from([(root, ALWAYS)]),
            queue: BinaryHeap::from([Reverse((ALWAYS, root))]),
            asks: HashMap::new(),
            reads: 0,
            max,
        }
    }

    /// The next positions to read; read them with [`step`] and
    /// [`Ladder::GOAL`] or [`Ladder::LEAVES`], the same all the way.  A
    /// position may come twice, when a batch finds an easier way to it.
    pub fn batch(&mut self, size: usize) -> Vec<Node> {
        let mut out: Vec<Node> = Vec::new();
        while out.len() < size && self.reads < self.max {
            let Some(&Reverse((need, pos))) = self.queue.peek() else { break };
            let side = need != ALWAYS;
            if out.first().is_some_and(|f| f.side != side) {
                break;
            }
            self.queue.pop();
            if self.need.get(&pos) == Some(&need) {
                self.reads += 1;
                out.push(Node { far: false, side, lost: 0, ply: 0, pos, need });
            }
        }
        out
    }

    pub const GOAL: Goal = Goal { limit: Some(i32::MAX), replies: true, weak: None };
    /// The leaves alone (Max, 29-Dec-2026).
    pub const LEAVES: Goal = Goal { limit: None, replies: false, weak: Some(i32::MAX) };

    pub fn absorb(&mut self, step: Step) {
        for n in step.next {
            if self.need.get(&n.pos).is_none_or(|&was| n.need < was) {
                self.need.insert(n.pos, n.need);
                self.queue.push(Reverse((n.need, n.pos)));
            }
        }
        for (n, a) in step.asks {
            let was = self.asks.entry(a).or_insert(n.need);
            *was = n.need.min(*was);
        }
    }

    /// Everything a sweep with this limit or a lower one finds is found.
    /// `None`: any limit, the walk is over.
    pub fn known_to(&self) -> Option<i32> {
        self.queue.peek().map(|r| r.0.0)
    }

    /// The missing searches with the limit each needs: a sweep asks for one
    /// when its limit is above it.
    pub fn asks(&self) -> impl Iterator<Item = (Ask, i32)> + '_ {
        self.asks.iter().map(|(a, n)| (*a, *n))
    }
}

/// The limits worth offering: for each of `most`, the highest limit (in steps
/// of half a pawn) that asks for at most that many searches, with their
/// number.  `found`: `(need, searches)`; only limits above the main line's own
/// count, each once.
pub fn limits_for(mut found: Vec<(i32, usize)>, known_to: Option<i32>, most: &[usize]) -> Vec<(i32, usize)> {
    const STEP: i32 = 50;
    found.sort_unstable();
    let alone: usize = found.iter().filter(|f| f.0 == ALWAYS).map(|f| f.1).sum();
    let Some(&(first, _)) = found.iter().find(|f| f.0 != ALWAYS) else { return Vec::new() };
    let last = found.last().map_or(first, |f| f.0);
    let mut out: Vec<(i32, usize)> = Vec::new();
    let (mut at, mut count, mut limit) = (0, 0, first.div_euclid(STEP) * STEP);
    let mut steps = Vec::new();
    while limit <= last {
        limit += STEP;
        if known_to.is_some_and(|k| limit > k) {
            break;
        }
        while at < found.len() && found[at].0 < limit {
            count += found[at].1;
            at += 1;
        }
        steps.push((limit, count));
    }
    for &m in most {
        if let Some(&s) = steps.iter().rev().find(|s| s.1 <= m)
            && s.1 > alone
            && out.last().is_none_or(|o| s.1 > o.1)
        {
            out.push(s);
        }
    }
    out
}

/// Which of the missing searches (`missing`, in the walk's order, one entry a
/// position) the sweep asks for now: never one it asked for before, never one
/// somebody already waits for, and never more than `cap` over its life.
/// `sent` holds what this sweep has asked for so far.
pub fn next_asks<K: Clone + Eq + std::hash::Hash>(missing: &[K], sent: &HashSet<K>, waiting: impl Fn(&K) -> bool, cap: usize) -> Vec<K> {
    let room = cap.saturating_sub(sent.len());
    let mut out = Vec::new();
    let mut now = HashSet::new();
    for k in missing {
        if out.len() >= room {
            break;
        }
        if !sent.contains(k) && !waiting(k) && now.insert(k.clone()) {
            out.push(k.clone());
        }
    }
    out
}
