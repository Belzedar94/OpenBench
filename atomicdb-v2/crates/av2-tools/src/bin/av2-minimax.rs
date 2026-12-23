//! av2-minimax: the evals of the whole tree with plain minimax, computed in
//! memory beside the live writer (read-only), and next to today's (jean and
//! Torom, 23-Dec-2026: "plain minimax, done").
//!
//! ```text
//! av2-minimax --db DIR [--limit N] [--plies 40] [--json OUT]
//! ```
//!
//! **Plain minimax.** A position is worth its best move, among the moves that
//! have a number.  A move's number is the value of the position it leads to,
//! or, when that position has none, what the parent's own search said about
//! the move.  A position with no such move is worth its own search.  A proven
//! position is worth its result.  Going round for ever is a draw.
//!
//! **With the leftover rule** (BKD-4.4): the same, but while Black has a reply
//! without a number, the position is not worth more for White than the last
//! line of its own search.
//!
//! Cycles are solved exactly: the least and the greatest solution of the
//! minimax equations (an endless game counts as lost, then as won, for
//! White); the value is the middle one of the two and 0.
//!
//! Only the open positions with moves in the tree are kept (about 11M of
//! 700M); the moves to any other position are folded into one number.

use av2_model::record::CORE_SIZE;
use av2_model::{GraphRead, Key, PosId};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die, emit};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

const NONE: i16 = i16::MIN;
const LOW: i16 = -20_000;
const HIGH: i16 = 20_000;

/// An open position with moves in the tree.
struct Node {
    id: u32,
    /// The end of its edges (they begin where the previous node's end).
    end: u32,
    black: bool,
    /// Its own search.
    own: i16,
    /// The best number among the moves to positions that are not nodes.
    leaf: i16,
    /// The last line of its search, read when some reply has no number.
    bound: i16,
    /// Its moves, and those to positions that are not nodes with a number.
    moves: u16,
    leaves: u16,
}

#[derive(Default)]
struct Tree {
    nodes: Vec<Node>,
    /// The moves to other nodes: `(node, the parent's own number for it)`.
    edges: Vec<(u32, i16)>,
}

/// The better of two numbers for the side to move; `NONE` is no number.
fn better(black: bool, a: i16, b: i16) -> i16 {
    match (a, b) {
        (NONE, x) | (x, NONE) => x,
        _ if black => a.min(b),
        _ => a.max(b),
    }
}

impl Tree {
    fn edges_of(&self, i: usize) -> &[(u32, i16)] {
        let from = if i == 0 { 0 } else { self.nodes[i - 1].end };
        &self.edges[from as usize..self.nodes[i].end as usize]
    }

    /// The node of a position.
    fn node(&self, id: u64) -> Option<usize> {
        self.nodes.binary_search_by_key(&id, |n| u64::from(n.id)).ok()
    }

    /// Which nodes have a value at all.
    fn informed(&self) -> Vec<bool> {
        let mut inf: Vec<bool> = self.nodes.iter().map(|n| n.own != NONE || n.leaf != NONE).collect();
        loop {
            let mut changed = false;
            for i in (0..inf.len()).rev() {
                if !inf[i] && self.edges_of(i).iter().any(|e| e.1 != NONE || inf[e.0 as usize]) {
                    inf[i] = true;
                    changed = true;
                }
            }
            if !changed {
                return inf;
            }
        }
    }

    /// How many moves of a node have a number.
    fn numbered(&self, i: usize, inf: &[bool]) -> usize {
        usize::from(self.nodes[i].leaves) + self.edges_of(i).iter().filter(|e| e.1 != NONE || inf[e.0 as usize]).count()
    }

    /// One solution: what an endless game counts as is `start`.
    fn solution(&self, inf: &[bool], start: i16, capped: bool) -> (Vec<i16>, usize) {
        let inner: Vec<bool> = (0..self.nodes.len()).map(|i| self.numbered(i, inf) > 0).collect();
        let mut val: Vec<i16> = self.nodes.iter().zip(&inner).map(|(n, &x)| if x { start } else { n.own }).collect();
        let mut rounds = 0;
        loop {
            rounds += 1;
            let mut changed = 0usize;
            // Children are mostly newer than their parents: the last id first.
            for i in (0..val.len()).rev().filter(|&i| inner[i]) {
                let n = &self.nodes[i];
                let mut v = n.leaf;
                for e in self.edges_of(i) {
                    v = better(n.black, v, if inf[e.0 as usize] { val[e.0 as usize] } else { e.1 });
                }
                if capped && n.black && n.bound != NONE {
                    v = v.min(n.bound);
                }
                if val[i] != v {
                    val[i] = v;
                    changed += 1;
                }
            }
            if changed == 0 {
                return (val, rounds);
            }
        }
    }

    fn solve(&self, inf: &[bool], capped: bool) -> (Vec<i16>, [usize; 2]) {
        let (mut low, a) = self.solution(inf, LOW, capped);
        let (high, b) = self.solution(inf, HIGH, capped);
        for (l, h) in low.iter_mut().zip(high) {
            if *l != NONE {
                *l = if *l > 0 { *l } else { h.min(0) };
            }
        }
        (low, [a, b])
    }
}

/// A position's own number: the result of a proven one, or its search.
fn own_of(c: &av2_model::Core) -> i16 {
    av2_rules::conv::status_eval(c.status()).map(|e| e as i16).or(c.eval()).unwrap_or(NONE)
}

/// The tree, and every position's own number (one i16 a position).
fn load(v: &View, n: u64) -> (Tree, Vec<i16>) {
    let mut own = Vec::with_capacity(n as usize);
    let mut t = Tree::default();
    for i in 0..n {
        let c = v.core(PosId(i));
        own.push(own_of(&c));
        if av2_rules::conv::status_eval(c.status()).is_none() && (c.expanded() || c.backed().is_some()) {
            t.nodes.push(Node {
                id: i as u32,
                end: 0,
                black: c.black_to_move(),
                own: own[i as usize],
                leaf: NONE,
                bound: NONE,
                moves: 0,
                leaves: 0,
            });
        }
    }
    let mut is_node = vec![0u64; n as usize / 64 + 1];
    for x in &t.nodes {
        is_node[x.id as usize / 64] |= 1 << (x.id % 64);
    }
    let claims = v.claims_on_edges();
    let mut buf = Vec::new();
    for i in 0..t.nodes.len() {
        let id = PosId(u64::from(t.nodes[i].id));
        buf.clear();
        v.children(id, &mut buf);
        for e in buf.iter().filter(|e| e.child.0 < n) {
            let c = e.child.0 as usize;
            let claim = if claims { v.claim(id, e.mv).unwrap_or(NONE) } else { NONE };
            if is_node[c / 64] >> (c % 64) & 1 == 1 {
                t.edges.push((t.node(e.child.0).unwrap_or(0) as u32, claim));
            } else {
                let number = if own[c] != NONE { own[c] } else { claim };
                let x = &mut t.nodes[i];
                x.leaf = better(x.black, x.leaf, number);
                x.leaves += u16::from(number != NONE);
            }
        }
        t.nodes[i].moves = buf.len() as u16;
        t.nodes[i].end = t.edges.len() as u32;
    }
    (t, own)
}

/// The bounds of the leftover rule, where some reply has no number.
fn bounds(v: &View, t: &mut Tree, inf: &[bool]) -> usize {
    let mut read = 0;
    for i in 0..t.nodes.len() {
        if t.nodes[i].black && t.numbered(i, inf) < usize::from(t.nodes[i].moves) {
            read += 1;
            let b = av2_rules::backed::showcase_from_graph(v, PosId(u64::from(t.nodes[i].id))).bound;
            t.nodes[i].bound = b.map_or(NONE, |b| b.clamp(-10_000, 10_000) as i16);
        }
    }
    read
}

fn main() {
    let a = Args::parse();
    let db = a.path("db");
    let out = a.get("json").map(std::path::PathBuf::from);
    let maps = Maps::open_read_only(&db.join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let covered = maps.f(av2_store::layout::F_CORE).len() / CORE_SIZE as u64;
    let mut n = v.len().min(covered).min(u64::from(u32::MAX));
    if a.n("limit", 0) > 0 {
        n = n.min(a.n("limit", 0));
    }
    let t0 = Instant::now();
    let secs = || t0.elapsed().as_secs();
    let (mut t, own) = load(&v, n);
    emit(&out, &json!({"stage": "load", "positions": n, "with_moves": t.nodes.len(), "edges": t.edges.len(), "secs": secs()}).to_string());
    let inf = t.informed();
    let read = bounds(&v, &mut t, &inf);
    emit(&out, &json!({"stage": "bounds", "black_with_a_reply_without_a_number": read, "secs": secs()}).to_string());
    let (plain, r1) = t.solve(&inf, false);
    let (capped, r2) = t.solve(&inf, true);
    emit(&out, &json!({"stage": "solved", "rounds_plain": r1, "rounds_leftover": r2, "secs": secs()}).to_string());

    let stored = |id: u64| {
        let c = v.core(PosId(id));
        av2_rules::conv::status_eval(c.status()).map(|e| e as i16).or(c.backed()).or(c.eval()).unwrap_or(NONE)
    };
    let by = |of: &[i16], id: u64| t.node(id).map_or_else(|| own[id as usize], |i| of[i]);
    let Some(root) = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()).filter(|r| r.0 < n) else {
        die("no start position")
    };
    let shown = |x: i16| (x != NONE).then_some(x);
    let row = |id: u64| {
        json!({"key": v.fen(PosId(id)).map(|f| Key::of_canonical_fen(&f).to_hex()), "stored": shown(stored(id)),
            "leftover": shown(by(&capped, id)), "plain": shown(by(&plain, id))})
    };
    // The best move of a position by one of the three numberings.
    let best = |id: u64, of: &dyn Fn(u64) -> i16| -> Option<(String, u64)> {
        let black = v.core(PosId(id)).black_to_move();
        let mut es = Vec::new();
        v.children(PosId(id), &mut es);
        let numbered = es.iter().filter(|e| e.child.0 < n).map(|e| (of(e.child.0), e)).filter(|x| x.0 != NONE);
        let pick = if black { numbered.min_by_key(|x| x.0) } else { numbered.max_by_key(|x| x.0) };
        pick.map(|(_, e)| (e.mv.to_uci(), e.child.0))
    };
    let ways: [(&str, Box<dyn Fn(u64) -> i16 + '_>); 3] =
        [("stored", Box::new(stored)), ("leftover", Box::new(|i| by(&capped, i))), ("plain", Box::new(|i| by(&plain, i)))];
    for (name, of) in &ways {
        let (mut id, mut line, mut seen) = (root.0, Vec::new(), HashSet::from([root.0]));
        for _ in 0..a.n("plies", 40) {
            let Some((mv, child)) = best(id, &**of) else { break };
            id = child;
            let mut r = row(id);
            r["move"] = json!(mv);
            if let Some(i) = t.node(id) {
                r["replies"] = json!(t.nodes[i].moves);
                r["with_number"] = json!(t.numbered(i, &inf));
            }
            line.push(r);
            if !seen.insert(id) {
                break;
            }
        }
        emit(&out, &json!({"stage": "line", "by": name, "root": row(root.0), "line": line}).to_string());
    }

    // How far apart the numbers are where White plays its best move by plain
    // minimax and Black anything open, and how thin the replies are there.
    let far = |a: i16, b: i16| -> &'static str {
        if a == NONE || b == NONE {
            return "one has none";
        }
        match (i32::from(a) - i32::from(b)).abs() {
            0..=9 => "a: under 0.1",
            10..=49 => "b: 0.1 to 0.5",
            50..=299 => "c: 0.5 to 3",
            _ => "d: 3 or more",
        }
    };
    let mut apart: BTreeMap<&str, [u64; 3]> = BTreeMap::new();
    let mut thin = [0u64; 4];
    let start = t.node(root.0).unwrap_or_else(|| die("the start position has no moves"));
    let mut seen = vec![false; t.nodes.len()];
    seen[start] = true;
    let (mut level, mut positions) = (vec![start], 0u64);
    while let Some(i) = level.pop() {
        positions += 1;
        let x = &t.nodes[i];
        let s = stored(u64::from(x.id));
        apart.entry(far(plain[i], capped[i])).or_default()[0] += 1;
        apart.entry(far(plain[i], s)).or_default()[1] += 1;
        apart.entry(far(capped[i], s)).or_default()[2] += 1;
        let mut push = |j: usize| {
            if !std::mem::replace(&mut seen[j], true) {
                level.push(j);
            }
        };
        if x.black {
            thin[0] += 1;
            if x.bound != NONE && plain[i] > x.bound {
                thin[1] += 1;
                thin[2] += u64::from(plain[i] - x.bound >= 100);
                thin[3] += u64::from(t.numbered(i, &inf) <= 5);
            }
            t.edges_of(i).iter().for_each(|e| push(e.0 as usize));
        } else if let Some(e) = t.edges_of(i).iter().filter(|e| plain[e.0 as usize] != NONE).max_by_key(|e| plain[e.0 as usize]) {
            // Unless the best move leads to a position without moves.
            if plain[e.0 as usize] >= x.leaf {
                push(e.0 as usize);
            }
        }
    }
    emit(
        &out,
        &json!({"stage": "whites_best_moves", "positions": positions,
            "apart_plain_leftover_then_plain_stored_then_leftover_stored": apart,
            "black_positions": thin[0], "plain_above_the_last_line": thin[1], "by_a_pawn_or_more": thin[2],
            "with_5_numbered_replies_or_fewer": thin[3], "secs": secs()})
        .to_string(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(black, own, bound, numbers of the leaves, [(node, number on the edge)])`.
    type Row<'a> = (bool, i16, i16, &'a [i16], &'a [(u32, i16)]);

    fn tree(rows: &[Row]) -> Tree {
        let mut t = Tree::default();
        for (id, &(black, own, bound, leaves, edges)) in rows.iter().enumerate() {
            t.edges.extend_from_slice(edges);
            t.nodes.push(Node {
                id: id as u32,
                end: t.edges.len() as u32,
                black,
                own,
                leaf: leaves.iter().fold(NONE, |a, &b| better(black, a, b)),
                bound,
                moves: (leaves.len() + edges.len()) as u16,
                leaves: leaves.iter().filter(|&&x| x != NONE).count() as u16,
            });
        }
        t
    }

    fn at_root(t: &Tree, capped: bool) -> i16 {
        t.solve(&t.informed(), capped).0[0]
    }

    #[test]
    fn a_position_is_worth_its_best_numbered_move() {
        // White: a searched leaf, or a position where Black has one reply
        // with a number and one without.
        let t = tree(&[(false, 50, NONE, &[100], &[(1, NONE)]), (true, 999, 1300, &[1800, NONE], &[])]);
        assert_eq!(at_root(&t, false), 1800);
        assert_eq!(at_root(&t, true), 1300, "the reply without a number may be as good as the last line");
        // The parent's own number for a move counts until its position has one.
        let t = tree(&[(true, 50, NONE, &[40], &[(1, 30)]), (false, NONE, NONE, &[NONE], &[])]);
        assert_eq!(at_root(&t, false), 30);
        // No move has a number: its own search.
        let t = tree(&[(true, 50, NONE, &[NONE], &[])]);
        assert_eq!(at_root(&t, false), 50);
    }

    #[test]
    fn going_round_is_a_draw() {
        // 0 (White) <-> 1 (Black); each may leave instead.
        let round = |white_leaves: i16, black_leaves: i16| {
            at_root(&tree(&[(false, 7, NONE, &[white_leaves], &[(1, NONE)]), (true, 7, NONE, &[black_leaves], &[(0, NONE)])]), false)
        };
        assert_eq!(round(-300, 400), 0, "both prefer the repetition");
        assert_eq!(round(200, 400), 200, "White leaves");
        assert_eq!(round(-300, -100), -100, "Black leaves");
    }
}
