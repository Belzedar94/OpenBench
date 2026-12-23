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

use av2_model::record::CORE_SIZE;
use av2_model::{GraphRead, Key, PosId, Status};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die, emit};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

const NONE: i16 = i16::MIN;
const LOW: i16 = -20_000;
const HIGH: i16 = 20_000;

/// The open positions with moves in the tree, and every position's own number.
#[derive(Default)]
struct Tree {
    /// Own search, or the result of a proven position; `NONE`: neither.
    own: Vec<i16>,
    nodes: Vec<Node>,
    /// `(child, the parent's own number for the move)`.
    edges: Vec<(u32, i16)>,
}

struct Node {
    id: u32,
    black: bool,
    /// The end of its edges (they begin where the previous node's end).
    end: u32,
    /// The last line of its search, when some reply has no number.
    bound: i16,
}

impl Tree {
    fn edges_of(&self, i: usize) -> &[(u32, i16)] {
        let from = if i == 0 { 0 } else { self.nodes[i - 1].end };
        &self.edges[from as usize..self.nodes[i].end as usize]
    }

    /// Which positions have a value at all.
    fn informed(&self) -> Vec<bool> {
        let mut inf: Vec<bool> = self.own.iter().map(|&v| v != NONE).collect();
        loop {
            let mut changed = false;
            for i in (0..self.nodes.len()).rev() {
                let id = self.nodes[i].id as usize;
                if !inf[id] && self.edges_of(i).iter().any(|e| e.1 != NONE || inf[e.0 as usize]) {
                    inf[id] = true;
                    changed = true;
                }
            }
            if !changed {
                return inf;
            }
        }
    }

    /// One solution: what an endless game counts as is `start`.
    fn solution(&self, inf: &[bool], start: i16, capped: bool) -> (Vec<i16>, usize) {
        let mut val = self.own.clone();
        let inner: Vec<usize> =
            (0..self.nodes.len()).filter(|&i| self.edges_of(i).iter().any(|e| e.1 != NONE || inf[e.0 as usize])).collect();
        for &i in &inner {
            val[self.nodes[i].id as usize] = start;
        }
        let mut rounds = 0;
        loop {
            rounds += 1;
            let mut changed = 0usize;
            // Children are mostly newer than their parents: the last id first.
            for &i in inner.iter().rev() {
                let n = &self.nodes[i];
                let numbers = self.edges_of(i).iter().filter_map(|e| {
                    let v = if inf[e.0 as usize] { val[e.0 as usize] } else { e.1 };
                    (v != NONE).then_some(v)
                });
                let mut v = if n.black { numbers.min() } else { numbers.max() }.unwrap_or(NONE);
                if capped && n.black && n.bound != NONE {
                    v = v.min(n.bound);
                }
                if val[n.id as usize] != v {
                    val[n.id as usize] = v;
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

fn number(v: Option<i16>) -> i16 {
    v.unwrap_or(NONE)
}

fn load(v: &View, n: u64) -> Tree {
    let mut t = Tree { own: Vec::with_capacity(n as usize), ..Default::default() };
    let mut buf = Vec::new();
    for i in 0..n {
        let id = PosId(i);
        let c = v.core(id);
        if let Some(e) = av2_rules::conv::status_eval(c.status()) {
            t.own.push(e as i16);
            continue;
        }
        t.own.push(number(c.eval()));
        if !(c.expanded() || c.backed().is_some()) {
            continue;
        }
        buf.clear();
        v.children(id, &mut buf);
        let claims = v.claims_on_edges();
        let before = t.edges.len();
        for e in buf.iter().filter(|e| e.child.0 < n) {
            t.edges.push((e.child.0 as u32, if claims { number(v.claim(id, e.mv)) } else { NONE }));
        }
        if t.edges.len() > before {
            t.nodes.push(Node { id: i as u32, black: c.black_to_move(), end: t.edges.len() as u32, bound: NONE });
        }
    }
    t
}

/// The bounds of the leftover rule, where some reply has no number.
fn bounds(v: &View, t: &mut Tree, inf: &[bool]) -> usize {
    let mut read = 0;
    for i in 0..t.nodes.len() {
        if t.nodes[i].black && t.edges_of(i).iter().any(|e| e.1 == NONE && !inf[e.0 as usize]) {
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
    let mut t = load(&v, n);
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
    let index: std::collections::HashMap<u32, u32> = t.nodes.iter().enumerate().map(|(i, x)| (x.id, i as u32)).collect();
    let Some(root) = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()).filter(|r| r.0 < n) else {
        die("no start position")
    };
    let shown = |x: i16| (x != NONE).then_some(x);
    let row = |id: u64| {
        json!({"key": v.fen(PosId(id)).map(|f| Key::of_canonical_fen(&f).to_hex()), "stored": shown(stored(id)),
            "leftover": shown(capped[id as usize]), "plain": shown(plain[id as usize])})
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
        [("stored", Box::new(stored)), ("leftover", Box::new(|i| capped[i as usize])), ("plain", Box::new(|i| plain[i as usize]))];
    for (name, of) in &ways {
        let (mut id, mut line, mut seen) = (root.0, Vec::new(), HashSet::from([root.0]));
        for _ in 0..a.n("plies", 40) {
            let Some((mv, child)) = best(id, &**of) else { break };
            id = child;
            let mut r = row(id);
            r["move"] = json!(mv);
            if let Some(&i) = index.get(&(id as u32)) {
                let es = t.edges_of(i as usize);
                r["replies"] = json!(es.len());
                r["with_number"] = json!(es.iter().filter(|e| e.1 != NONE || inf[e.0 as usize]).count());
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
    let mut apart: BTreeMap<&str, [u64; 3]> = BTreeMap::new();
    let (mut seen, mut level, mut thin) = (HashSet::from([root.0]), vec![root.0], [0u64; 4]);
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
    while !level.is_empty() {
        let mut next = Vec::new();
        for id in level {
            let i = id as usize;
            apart.entry(far(plain[i], capped[i])).or_default()[0] += 1;
            apart.entry(far(plain[i], stored(id))).or_default()[1] += 1;
            apart.entry(far(capped[i], stored(id))).or_default()[2] += 1;
            let c = v.core(PosId(id));
            if !c.black_to_move() {
                next.extend(best(id, &|x| plain[x as usize]).map(|b| b.1));
                continue;
            }
            let Some(&k) = index.get(&(id as u32)) else { continue };
            let (es, b) = (t.edges_of(k as usize), t.nodes[k as usize].bound);
            thin[0] += 1;
            if b != NONE && plain[i] > b {
                thin[1] += 1;
                thin[2] += u64::from(plain[i] - b >= 100);
                thin[3] += u64::from(es.iter().filter(|e| e.1 != NONE || inf[e.0 as usize]).count() <= 5);
            }
            next.extend(es.iter().map(|e| u64::from(e.0)));
        }
        level = next.into_iter().filter(|&x| v.core(PosId(x)).status() == Status::Unknown && seen.insert(x)).collect();
        if seen.len() > 20_000_000 {
            break;
        }
    }
    emit(
        &out,
        &json!({"stage": "whites_best_moves", "positions": seen.len(),
            "apart_plain_leftover_then_plain_stored_then_leftover_stored": apart,
            "black_positions": thin[0], "plain_above_the_last_line": thin[1], "by_a_pawn_or_more": thin[2],
            "with_5_numbered_replies_or_fewer": thin[3], "secs": secs()})
        .to_string(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(id, black, bound, [(child, number on the edge)])`.
    fn tree(own: &[i16], nodes: &[(u32, bool, i16, &[(u32, i16)])]) -> Tree {
        let mut t = Tree { own: own.to_vec(), ..Default::default() };
        for &(id, black, bound, edges) in nodes {
            t.edges.extend_from_slice(edges);
            t.nodes.push(Node { id, black, end: t.edges.len() as u32, bound });
        }
        t
    }

    fn at_root(t: &Tree, capped: bool) -> i16 {
        t.solve(&t.informed(), capped).0[0]
    }

    #[test]
    fn a_position_is_worth_its_best_numbered_move() {
        // White: 1 (its own search) or 2 (Black: 3, or 4 without a number).
        let t = tree(&[50, 100, 999, 1800, NONE], &[(0, false, NONE, &[(1, NONE), (2, NONE)]), (2, true, 1300, &[(3, NONE), (4, NONE)])]);
        assert_eq!(at_root(&t, false), 1800);
        assert_eq!(at_root(&t, true), 1300, "the reply without a number may be as good as the last line");
        // The parent's own number for the move counts until its position has one.
        let t = tree(&[50, NONE, 40], &[(0, true, NONE, &[(1, 30), (2, NONE)])]);
        assert_eq!(at_root(&t, false), 30);
        // No move has a number: its own search.
        let t = tree(&[50, NONE], &[(0, true, NONE, &[(1, NONE)])]);
        assert_eq!(at_root(&t, false), 50);
    }

    #[test]
    fn going_round_is_a_draw() {
        // 0 (White) <-> 1 (Black); each may leave instead.
        let round = |white_leaves: i16, black_leaves: i16| {
            let t = tree(
                &[7, 7, white_leaves, black_leaves],
                &[(0, false, NONE, &[(1, NONE), (2, NONE)]), (1, true, NONE, &[(0, NONE), (3, NONE)])],
            );
            at_root(&t, false)
        };
        assert_eq!(round(-300, 400), 0, "both prefer the repetition");
        assert_eq!(round(200, 400), 200, "White leaves");
        assert_eq!(round(-300, -100), -100, "Black leaves");
    }
}
