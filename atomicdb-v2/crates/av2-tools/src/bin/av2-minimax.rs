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
//! **Three rules** (the proposal to jean, 23-Dec-2026): the same as plain, but
//! with Black to move the best reply counts only when every reply has a
//! number.  Before that the position is worth its own search, or nothing.
//!
//! **Both sides** (jean's proposal, 23-Dec-2026): the same as three rules, with
//! White to move as well: minimax only where every move has a number.
//!
//! **Defaults** (`--defaults`; jean's proposal, 24-Dec-2026): minimax
//! everywhere, and the moves without a number count as the last line of the
//! position's own search, one centipawn worse for the side to move.  A
//! position without a search has no default: it has a value only when every
//! move has a number.  A position none of whose moves has a number is worth
//! its own search.
//!
//! **Incremental** (`--incremental`): `Defaults`, kept exact one change at a
//! time, checked against the whole calculation (module `Live`).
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
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::time::Instant;

const NONE: i16 = i16::MIN;
const LOW: i16 = -20_000;
const HIGH: i16 = 20_000;

/// Which numbering (module doc).
#[derive(Clone, Copy, PartialEq)]
enum Way {
    Plain,
    Leftover,
    Three,
    Both,
    Defaults,
    /// As `Defaults`, but White's moves without a number do not count.
    BlackDefaults,
}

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

/// What a move without a number counts as with `Way::Defaults`.
fn default_of(n: &Node) -> i16 {
    match n.bound {
        NONE => NONE,
        b if n.black => b + 1,
        b => b - 1,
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
    fn informed(&self, way: Way) -> Vec<bool> {
        let mut inf: Vec<bool> = self.nodes.iter().map(|n| n.own != NONE).collect();
        loop {
            let mut changed = false;
            for i in (0..inf.len()).rev() {
                if !inf[i] && self.stands(i, &inf, way) {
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

    /// Whether a node is worth its best move, not its own search.
    fn stands(&self, i: usize, inf: &[bool], way: Way) -> bool {
        let numbered = self.numbered(i, inf);
        let all = numbered == usize::from(self.nodes[i].moves);
        numbered > 0
            && match way {
                Way::Plain | Way::Leftover => true,
                Way::Three => all || !self.nodes[i].black,
                Way::Both => all,
                Way::Defaults => all || self.nodes[i].bound != NONE,
                Way::BlackDefaults => all || !self.nodes[i].black || self.nodes[i].bound != NONE,
            }
    }

    /// Whether the default of a node is read at all.
    fn defaults(&self, i: usize, inf: &[bool], way: Way) -> bool {
        let sides = way == Way::Defaults || way == Way::BlackDefaults && self.nodes[i].black;
        sides && self.numbered(i, inf) < usize::from(self.nodes[i].moves)
    }

    /// The best of a node's numbered moves and, if `lacks`, of its default.
    fn best(&self, i: usize, inf: &[bool], lacks: bool, val: &dyn Fn(usize) -> i16) -> i16 {
        let n = &self.nodes[i];
        let mut v = if lacks { better(n.black, n.leaf, default_of(n)) } else { n.leaf };
        for e in self.edges_of(i) {
            v = better(n.black, v, if inf[e.0 as usize] { val(e.0 as usize) } else { e.1 });
        }
        v
    }

    /// One solution: what an endless game counts as is `start`.
    fn solution(&self, inf: &[bool], start: i16, way: Way) -> (Vec<i16>, usize) {
        let inner: Vec<bool> = (0..self.nodes.len()).map(|i| self.stands(i, inf, way)).collect();
        let mut val: Vec<i16> = self.nodes.iter().zip(&inner).map(|(n, &x)| if x { start } else { n.own }).collect();
        let lacks: Vec<bool> = (0..self.nodes.len()).map(|i| self.defaults(i, inf, way)).collect();
        let mut rounds = 0;
        loop {
            rounds += 1;
            let mut changed = 0usize;
            // Children are mostly newer than their parents: the last id first.
            for i in (0..val.len()).rev().filter(|&i| inner[i]) {
                let n = &self.nodes[i];
                let mut v = self.best(i, inf, lacks[i], &|c| val[c]);
                if way == Way::Leftover && n.black && n.bound != NONE {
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

    /// The values, and `[rounds, rounds, positions whose value depends on what
    /// an endless game counts as, those of them worth 0, positions worth more
    /// than 0, positions that only a cycle makes worth more than 0 (they are
    /// not, in the values), positions worth more than 0 that a cycle could hold
    /// higher, those by 100 or more, those by 500 or more]`.
    fn solve(&self, inf: &[bool], way: Way) -> (Vec<i16>, [usize; 9]) {
        let (mut low, a) = self.solution(inf, LOW, way);
        let (high, b) = self.solution(inf, HIGH, way);
        let (mut depend, mut drawn, mut plus, mut hollow, mut raised) = (0, 0, 0, 0, [0; 3]);
        for (l, h) in low.iter_mut().zip(high) {
            if *l != NONE {
                let differ = *l != h;
                plus += usize::from(*l > 0);
                hollow += usize::from(*l <= 0 && h > 0);
                for (count, by) in raised.iter_mut().zip([1, 100, 500]) {
                    *count += usize::from(*l > 0 && h - *l >= by);
                }
                *l = if *l > 0 { *l } else { h.min(0) };
                depend += usize::from(differ);
                drawn += usize::from(differ && *l == 0);
            }
        }
        (low, [a, b, depend, drawn, plus, hollow, raised[0], raised[1], raised[2]])
    }

    /// The groups of positions that reach each other by any move: the group of
    /// each node, named by a member; by that member, its place in an order
    /// with the children first; and the members of the groups of two or more.
    fn groups(&self) -> (Vec<u32>, Vec<u32>, HashMap<u32, Vec<u32>>) {
        const NEW: u32 = u32::MAX;
        let n = self.nodes.len();
        let (mut index, mut low, mut comp, mut ord) = (vec![NEW; n], vec![0u32; n], vec![NEW; n], vec![0u32; n]);
        let (mut stack, mut work, mut next, mut done) = (Vec::<u32>::new(), Vec::new(), 0u32, 0u32);
        let mut members = HashMap::new();
        for root in 0..n {
            if index[root] != NEW {
                continue;
            }
            work.push((root, 0usize));
            while let Some(&mut (i, ref mut at)) = work.last_mut() {
                if *at == 0 {
                    index[i] = next;
                    low[i] = next;
                    next += 1;
                    stack.push(i as u32);
                }
                if let Some(e) = self.edges_of(i).get(*at) {
                    *at += 1;
                    let c = e.0 as usize;
                    if index[c] == NEW {
                        work.push((c, 0));
                    } else if comp[c] == NEW {
                        low[i] = low[i].min(index[c]);
                    }
                    continue;
                }
                work.pop();
                if let Some(&(parent, _)) = work.last() {
                    low[parent] = low[parent].min(low[i]);
                }
                if low[i] == index[i] {
                    let at = stack.iter().rposition(|&x| x as usize == i).unwrap_or(0);
                    let mut m = stack.split_off(at);
                    m.iter().for_each(|&x| comp[x as usize] = i as u32);
                    ord[i] = done;
                    done += 1;
                    if m.len() > 1 {
                        m.sort_unstable();
                        members.insert(i as u32, m);
                    }
                }
            }
        }
        (comp, ord, members)
    }

    /// The cycles among the nodes `keep` holds: `[groups of positions that
    /// reach each other, positions in them, the largest group]` (Tarjan,
    /// without recursion).
    fn cycles(&self, inf: &[bool], keep: &dyn Fn(usize) -> bool) -> [usize; 3] {
        const NEW: u32 = u32::MAX;
        let n = self.nodes.len();
        let (mut index, mut low, mut on) = (vec![NEW; n], vec![0u32; n], vec![false; n]);
        let (mut stack, mut work, mut next, mut out) = (Vec::new(), Vec::new(), 0u32, [0usize; 3]);
        for root in 0..n {
            if index[root] != NEW || !keep(root) {
                continue;
            }
            work.push((root, 0usize));
            while let Some(&mut (i, ref mut at)) = work.last_mut() {
                if *at == 0 {
                    index[i] = next;
                    low[i] = next;
                    next += 1;
                    stack.push(i);
                    on[i] = true;
                }
                if let Some(e) = self.edges_of(i).get(*at) {
                    *at += 1;
                    let c = e.0 as usize;
                    if !inf[c] || !keep(c) {
                        // Only the parent's own number is read, or nothing.
                    } else if index[c] == NEW {
                        work.push((c, 0));
                    } else if on[c] {
                        low[i] = low[i].min(index[c]);
                    }
                    continue;
                }
                work.pop();
                if let Some(&(parent, _)) = work.last() {
                    low[parent] = low[parent].min(low[i]);
                }
                if low[i] == index[i] {
                    let mut size = 0;
                    while let Some(x) = stack.pop() {
                        on[x] = false;
                        size += 1;
                        if x == i {
                            break;
                        }
                    }
                    if size > 1 {
                        out = [out[0] + 1, out[1] + size, out[2].max(size)];
                    }
                }
            }
        }
        out
    }
}

/// `--sample N`: Black positions near White's best moves whose every reply was
/// searched with 100M nodes or more, or is proven, with those evals: what a
/// search that lists all replies can be measured against.  A walk from the
/// start position, `--walk` positions at most.
/// With `--white`, White positions instead.
fn sample(v: &View, want: usize, walk: usize, white: bool, out: &Option<std::path::PathBuf>) {
    const DEEP: u64 = 100_000_000;
    let root = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()).unwrap_or_else(|| die("no start position"));
    let value = |id: PosId| {
        let c = v.core(id);
        av2_rules::conv::status_eval(c.status()).map(|e| e as i16).or(c.backed()).or(c.eval())
    };
    let nodes = |id: PosId| v.ext(id).map_or(0, |x| x.nodes_invested);
    let (mut seen, mut queue) = (HashSet::from([root.0]), std::collections::VecDeque::from([root]));
    let (mut es, mut found) = (Vec::new(), 0);
    while let Some(id) = queue.pop_front() {
        let c = v.core(id);
        es.clear();
        v.children(id, &mut es);
        let open = |p: PosId| av2_rules::conv::status_eval(v.core(p).status()).is_none();
        let searched = |p: PosId| !open(p) || (nodes(p) >= DEEP && v.core(p).eval().is_some());
        let plain = c.eval().is_some_and(|e| (300..3_000).contains(&e));
        let wanted = c.black_to_move() != white && plain && c.expanded() && es.len() >= 10 && nodes(id) >= DEEP;
        if wanted && es.iter().all(|e| searched(e.child)) {
            found += 1;
            let replies: BTreeMap<String, (i16, u64, bool)> =
                es.iter().map(|e| (e.mv.to_uci(), (own_of(&v.core(e.child)), nodes(e.child), open(e.child)))).collect();
            emit(out, &json!({"fen": v.fen(id), "eval": c.eval(), "nodes": nodes(id), "replies": replies}).to_string());
            if found == want {
                return;
            }
        }
        if !c.black_to_move() {
            let best = es.iter().filter_map(|e| value(e.child).map(|x| (x, e.child))).max_by_key(|x| x.0);
            queue.extend(best.map(|b| b.1).filter(|&p| open(p) && seen.insert(p.0)));
            continue;
        }
        if seen.len() < walk {
            queue.extend(es.iter().map(|e| e.child).filter(|&p| open(p) && seen.insert(p.0)));
        }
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

/// The last line of a position's own search, from the word the store keeps or
/// else from the text; and which of these it was: 0 the word, 1 the text of a
/// list, 2 one line only, 3 the last line is a mate (the moves behind it are
/// lost), 4 no text.
fn last_line(v: &View, id: PosId, black: bool, own: i16) -> (i16, usize) {
    let clamp = |x: i64| x.clamp(-10_000, 10_000) as i16;
    let Some(ext) = v.ext(id) else { return (own, 4) };
    if let Some(Some(b)) = av2_model::record::derived::bound_of(ext.showcase_word) {
        return (clamp(b.into()), 0);
    }
    let Some(text) = (!ext.analysis.is_none()).then(|| v.blob(ext.analysis)).flatten() else { return (own, 4) };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_slice(&text) else { return (own, 4) };
    let current: Vec<_> = items.iter().filter(|l| !l["prior_pass"].as_bool().unwrap_or(false)).collect();
    match current.last() {
        None => (own, 4),
        Some(l) => match l["eval_cp"].as_i64() {
            Some(x) if current.len() > 1 => (clamp(x), 1),
            _ if current.len() == 1 => (own, 2),
            Some(_) | None => (if black { 10_000 } else { -10_000 }, 3),
        },
    }
}

/// `--defaults` (module doc): the start position, its line, what the values
/// rest on, and what the calculation costs.
fn defaults_run(a: &Args, v: &View, n: u64, out: &Option<std::path::PathBuf>) {
    let t0 = Instant::now();
    let ms = || t0.elapsed().as_millis() as u64;
    let (mut t, own) = load(v, n);
    emit(out, &json!({"stage": "load", "positions": n, "with_moves": t.nodes.len(), "edges": t.edges.len(), "ms": ms()}).to_string());
    // A default needs a search, so the same positions have a value as when
    // every move must have a number.
    let first = t.informed(Way::Both);
    let mut kinds = [[0u64; 5]; 2];
    let mut none = [0u64; 2];
    // Searched positions by how many moves have a number, and those whose
    // best number is a pawn or more from the search itself while no more than
    // five moves have one: are the lines of the search all there?
    let (mut few, mut off) = ([[0u64; 6]; 2], [0u64; 2]);
    for i in 0..t.nodes.len() {
        let x = &t.nodes[i];
        if t.numbered(i, &first) == usize::from(x.moves) {
            continue;
        }
        if x.own == NONE {
            none[usize::from(x.black)] += 1;
            continue;
        }
        let (b, kind) = last_line(v, PosId(u64::from(x.id)), x.black, x.own);
        kinds[usize::from(x.black)][kind] += 1;
        let (numbered, side) = (t.numbered(i, &first), usize::from(x.black));
        few[side][numbered.min(5)] += 1;
        let claims = t.edges_of(i).iter().fold(x.leaf, |a, e| better(x.black, a, e.1));
        off[side] += u64::from(numbered <= 5 && kind == 0 && (claims == NONE || (i32::from(claims) - i32::from(x.own)).abs() >= 100));
        t.nodes[i].bound = b;
    }
    emit(
        out,
        &json!({"stage": "defaults", "white_word_text_oneline_mate_notext": kinds[0], "black": kinds[1],
        "numbered_moves_0_1_2_3_4_5plus_white": few[0], "numbered_black": few[1], "best_number_not_the_search_white_black": off,
        "moves_missing_and_no_search_white_black": none, "ms": ms()})
        .to_string(),
    );
    let start = ms();
    let inf = t.informed(Way::Defaults);
    let (val, r) = t.solve(&inf, Way::Defaults);
    let solve_ms = ms() - start;
    let inner: Vec<bool> = (0..t.nodes.len()).map(|i| t.stands(i, &inf, Way::Defaults)).collect();
    emit(
        out,
        &json!({"stage": "solved", "solve_ms": solve_ms, "rounds_low_high": r[..2], "worth_their_best_move": inner.iter().filter(|&&x| x).count(),
            "no_value": inf.iter().filter(|&&x| !x).count(),
            "value_depends_on_endless_play": r[2], "of_them_worth_0": r[3], "worth_more_than_0": r[4],
            "only_a_cycle_would_make_them_more_than_0": r[5], "a_cycle_could_raise_them_by_1_100_500": r[6..],
            "cycles_groups_positions_largest": t.cycles(&inf, &|i| inner[i]), "ms": ms()})
        .to_string(),
    );
    let (both, _) = t.solve(&first, Way::Both);
    let inf_b = t.informed(Way::BlackDefaults);
    let (black_only, _) = t.solve(&inf_b, Way::BlackDefaults);

    let stored = |id: u64| {
        let c = v.core(PosId(id));
        av2_rules::conv::status_eval(c.status()).map(|e| e as i16).or(c.backed()).or(c.eval()).unwrap_or(NONE)
    };
    let shown = |x: i16| (x != NONE).then_some(x);
    // Whether the default is strictly the best a node has.
    let rests = |i: usize| t.defaults(i, &inf, Way::Defaults) && t.best(i, &inf, false, &|c| val[c]) != val[i];
    let mut held = [[0u64; 2]; 2];
    for i in 0..t.nodes.len() {
        let k = &mut held[usize::from(t.nodes[i].black)];
        k[0] += u64::from(t.defaults(i, &inf, Way::Defaults));
        k[1] += u64::from(rests(i));
    }
    let Some(root) = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()).filter(|r| r.0 < n) else {
        die("no start position")
    };
    let by = |of: &[i16], id: u64| t.node(id).map_or_else(|| own[id as usize], |i| of[i]);
    let row = |id: u64| {
        json!({"key": v.fen(PosId(id)).map(|f| Key::of_canonical_fen(&f).to_hex()), "stored": shown(stored(id)), "both": shown(by(&both, id)),
            "defaults": shown(by(&val, id)), "black_defaults": shown(by(&black_only, id)),
            "own": t.node(id).and_then(|i| shown(t.nodes[i].own)), "last_line": t.node(id).and_then(|i| shown(t.nodes[i].bound)),
            "moves": t.node(id).map(|i| t.nodes[i].moves), "with_number": t.node(id).map(|i| t.numbered(i, &inf)),
            "rests_on_default": t.node(id).map(rests)})
    };
    emit(
        out,
        &json!({"stage": "values", "root": row(root.0), "white_with_a_default_rest_on_it": held[0], "black_with_a_default_rest_on_it": held[1]})
            .to_string(),
    );
    for (name, of) in [("defaults", &val), ("black_defaults", &black_only)] {
        let (mut id, mut line, mut seen) = (root.0, Vec::new(), HashSet::from([root.0]));
        for _ in 0..a.n("plies", 40) {
            if of == &val && t.node(id).is_some_and(rests) {
                break; // the best move is one without a number
            }
            let black = v.core(PosId(id)).black_to_move();
            let mut es = Vec::new();
            v.children(PosId(id), &mut es);
            let numbered = es.iter().filter(|e| e.child.0 < n).map(|e| (by(of, e.child.0), e)).filter(|x| x.0 != NONE);
            let Some((_, e)) = (if black { numbered.min_by_key(|x| x.0) } else { numbered.max_by_key(|x| x.0) }) else { break };
            id = e.child.0;
            let mut r = row(id);
            r["move"] = json!(e.mv.to_uci());
            line.push(r);
            if !seen.insert(id) {
                break;
            }
        }
        emit(out, &json!({"stage": "line", "by": name, "line": line}).to_string());
    }

    // White plays its best move, Black anything open: how many values there
    // rest on a default, and how far they are from the ones stored now.
    let start = t.node(root.0).unwrap_or_else(|| die("the start position has no moves"));
    let (mut seen, mut level) = (vec![false; t.nodes.len()], vec![start]);
    let (mut count, mut on, mut apart) = ([0u64; 2], [0u64; 2], [0u64; 4]);
    seen[start] = true;
    while let Some(i) = level.pop() {
        let x = &t.nodes[i];
        let b = usize::from(x.black);
        count[b] += 1;
        on[b] += u64::from(rests(i));
        let s = stored(u64::from(x.id));
        if s != NONE && val[i] != NONE {
            let d = (i32::from(val[i]) - i32::from(s)).abs();
            apart[usize::from(d >= 10) + usize::from(d >= 50) + usize::from(d >= 300)] += 1;
        }
        for e in t.edges_of(i) {
            let c = e.0 as usize;
            if (x.black || inf[c] && val[c] == val[i]) && !std::mem::replace(&mut seen[c], true) {
                level.push(c);
            }
        }
    }
    emit(
        out,
        &json!({"stage": "whites_best_moves", "positions_white_black": count, "rest_on_a_default_white_black": on,
        "from_stored_under_10_50_300_more": apart, "ms": ms()})
        .to_string(),
    );

    // What one new eval costs: a recent position changes by a pawn, and the
    // positions above it are worked out again until nothing changes.
    let mut up: Vec<(u32, u32)> = Vec::with_capacity(t.edges.len());
    for i in 0..t.nodes.len() {
        up.extend(t.edges_of(i).iter().map(|e| (e.0, i as u32)));
    }
    up.sort_unstable();
    let parents = |c: usize| {
        let from = up.partition_point(|x| (x.0 as usize) < c);
        up[from..].iter().take_while(move |x| x.0 as usize == c).map(|x| x.1 as usize)
    };
    let (want, len) = (a.n("ripple", 20_000).min(t.nodes.len() as u64) as usize, t.nodes.len());
    let (mut looked, mut changed, mut micros) = (Vec::new(), Vec::new(), Vec::new());
    for k in 0..want {
        // Spread over the newest fifth of the positions.
        let i = len - 1 - k * (len / 5).max(1) / want % len;
        if val[i] == NONE {
            continue;
        }
        let t1 = Instant::now();
        let step = if k % 2 == 0 { 100 } else { -100 };
        let mut new = std::collections::HashMap::from([(i, val[i] + step)]);
        let (mut queue, mut looks) = (std::collections::VecDeque::from([i]), 0u64);
        while let Some(c) = queue.pop_front() {
            for p in parents(c).filter(|&p| p != i && inner[p]) {
                looks += 1;
                let x = t.best(p, &inf, t.defaults(p, &inf, Way::Defaults), &|c| *new.get(&c).unwrap_or(&val[c]));
                if x != *new.get(&p).unwrap_or(&val[p]) {
                    new.insert(p, x);
                    queue.push_back(p);
                }
            }
            if looks > 1_000_000 {
                break;
            }
        }
        looked.push(looks);
        changed.push(new.len() as u64 - 1);
        micros.push(t1.elapsed().as_micros() as u64);
    }
    let spread = |x: &mut Vec<u64>| {
        x.sort_unstable();
        [500, 900, 990, 999, 1000].map(|q| x.get((x.len() * q / 1000).min(x.len().saturating_sub(1))).copied().unwrap_or(0))
    };
    emit(
        out,
        &json!({"stage": "one_new_eval", "samples": looked.len(), "columns": "50 90 99 99.9 100 percent", "positions_worked_out": spread(&mut looked),
            "positions_changed": spread(&mut changed), "microseconds": spread(&mut micros), "ms": ms()})
        .to_string(),
    );
}

/// `--incremental` (jean, 24-Dec-2026): the values kept exact one change at a
/// time.  The positions that reach each other form a group; the groups have an
/// order, children first.  A change works out its own group again, whole, and
/// then the groups above it whose numbers moved.
struct Live {
    t: Tree,
    inf: Vec<bool>,
    val: Vec<i16>,
    /// The group of a node, named by one of its members.
    comp: Vec<u32>,
    /// By that member: children have smaller numbers than their parents.
    ord: Vec<u32>,
    /// The groups of two or more.
    members: HashMap<u32, Vec<u32>>,
    /// The moves into a node: `(parent, edge)`, by `from[node]..from[node + 1]`.
    up: Vec<(u32, u32)>,
    from: Vec<u32>,
    low: Vec<i16>,
    high: Vec<i16>,
    /// Positions worked out, and groups of two or more solved, by the last change.
    looks: u64,
    solved: u64,
    largest: usize,
}

const WAY: Way = Way::Defaults;

/// The moves into every node, before any edge is hidden.
fn parents_of(t: &Tree) -> (Vec<(u32, u32)>, Vec<u32>) {
    let mut from = vec![0u32; t.nodes.len() + 1];
    for e in &t.edges {
        from[e.0 as usize + 1] += 1;
    }
    for i in 1..from.len() {
        from[i] += from[i - 1];
    }
    let (mut at, mut up) = (from.clone(), vec![(0, 0); t.edges.len()]);
    let mut e = 0;
    for i in 0..t.nodes.len() {
        while e < t.nodes[i].end {
            let c = t.edges[e as usize].0 as usize;
            up[at[c] as usize] = (i as u32, e);
            at[c] += 1;
            e += 1;
        }
    }
    (up, from)
}

impl Live {
    fn new(t: Tree, up: Vec<(u32, u32)>, from: Vec<u32>) -> Live {
        let inf = t.informed(WAY);
        let (val, _) = t.solve(&inf, WAY);
        let (comp, ord, members) = t.groups();
        let n = val.len();
        Live { t, inf, val, comp, ord, members, up, from, low: vec![0; n], high: vec![0; n], looks: 0, solved: 0, largest: 0 }
    }

    /// The parents of a node by the edges that are not hidden.
    fn parents(&self, c: u32) -> impl Iterator<Item = u32> + '_ {
        let r = self.from[c as usize] as usize..self.from[c as usize + 1] as usize;
        self.up[r].iter().filter(move |x| self.t.edges[x.1 as usize].0 == c).map(|x| x.0)
    }

    fn group(&self, rep: u32) -> Vec<u32> {
        self.members.get(&rep).cloned().unwrap_or_else(|| vec![rep])
    }

    /// Whether a new number for one move leaves the value of `p` as it is,
    /// inside a cycle too: the move was worse than the value, and is not
    /// better now.
    fn idle(&self, p: usize, old: i16, new: i16) -> bool {
        let v = self.val[p];
        if !self.inf[p] || old == NONE || new == NONE {
            return false;
        }
        if self.t.nodes[p].black { old > v && new >= v } else { old < v && new <= v }
    }

    /// Works out one group; the members that changed, with their old values.
    fn work(&mut self, rep: u32) -> Vec<(u32, i16)> {
        let m = self.group(rep);
        self.looks += m.len() as u64;
        if m.len() > 1 {
            self.solved += 1;
            self.largest = self.largest.max(m.len());
        }
        for &i in &m {
            self.inf[i as usize] = self.t.nodes[i as usize].own != NONE;
        }
        loop {
            let mut changed = false;
            for &i in m.iter().rev() {
                if !self.inf[i as usize] && self.t.stands(i as usize, &self.inf, WAY) {
                    self.inf[i as usize] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let how: Vec<(bool, bool)> =
            m.iter().map(|&i| (self.t.stands(i as usize, &self.inf, WAY), self.t.defaults(i as usize, &self.inf, WAY))).collect();
        for (start, high) in [(LOW, false), (HIGH, true)] {
            let mut x = std::mem::take(if high { &mut self.high } else { &mut self.low });
            for (&i, h) in m.iter().zip(&how) {
                x[i as usize] = if h.0 { start } else { self.t.nodes[i as usize].own };
            }
            loop {
                let mut changed = false;
                for (&i, h) in m.iter().zip(&how).rev().filter(|k| k.1.0) {
                    let at = |c: usize| if self.comp[c] == rep { x[c] } else { self.val[c] };
                    let v = self.t.best(i as usize, &self.inf, h.1, &at);
                    if x[i as usize] != v {
                        x[i as usize] = v;
                        changed = true;
                    }
                }
                if !changed || m.len() == 1 {
                    break;
                }
            }
            *(if high { &mut self.high } else { &mut self.low }) = x;
        }
        let mut out = Vec::new();
        for &i in &m {
            let (l, h, old) = (self.low[i as usize], self.high[i as usize], self.val[i as usize]);
            let v = if l == NONE || l > 0 { l } else { h.min(0) };
            if v != old {
                self.val[i as usize] = v;
                out.push((i, old));
            }
        }
        out
    }

    /// After the data of node `i` changed: every value exact again.
    fn settle(&mut self, i: u32) {
        (self.looks, self.solved, self.largest) = (0, 0, 0);
        let first = self.comp[i as usize];
        let mut heap = BinaryHeap::from([Reverse((self.ord[first as usize], first))]);
        let mut waiting = HashSet::from([first]);
        while let Some(Reverse((_, rep))) = heap.pop() {
            waiting.remove(&rep);
            for (c, old) in self.work(rep) {
                let new = self.val[c as usize];
                let above: Vec<u32> =
                    self.parents(c).filter(|&p| self.comp[p as usize] != rep && !self.idle(p as usize, old, new)).collect();
                for p in above {
                    let g = self.comp[p as usize];
                    if waiting.insert(g) {
                        heap.push(Reverse((self.ord[g as usize], g)));
                    }
                }
            }
        }
    }

    /// Edge `e` of node `u` now leads to node `w`: the groups and their order
    /// are kept (Pearce and Kelly), then the values.  The groups it looked at.
    fn insert(&mut self, e: u32, u: u32, w: u32) -> usize {
        self.t.edges[e as usize].0 = w;
        let (cu, cw) = (self.comp[u as usize], self.comp[w as usize]);
        let (bottom, top) = (self.ord[cu as usize], self.ord[cw as usize]);
        let mut seen = 0;
        if cu != cw && top > bottom {
            let walk = |start: u32, down: bool| {
                let (mut set, mut todo) = (HashSet::from([start]), vec![start]);
                while let Some(g) = todo.pop() {
                    for i in self.group(g) {
                        let next: Vec<u32> =
                            if down { self.t.edges_of(i as usize).iter().map(|e| e.0).collect() } else { self.parents(i).collect() };
                        for j in next {
                            let k = self.comp[j as usize];
                            let o = self.ord[k as usize];
                            if o >= bottom && o <= top && set.insert(k) {
                                todo.push(k);
                            }
                        }
                    }
                }
                set
            };
            let (below, above) = (walk(cw, true), walk(cu, false));
            seen = below.len() + above.len();
            let mut slots: Vec<u32> = below.union(&above).map(|&g| self.ord[g as usize]).collect();
            slots.sort_unstable();
            let sorted = |x: Vec<u32>| {
                let mut x = x;
                x.sort_unstable_by_key(|&g| self.ord[g as usize]);
                x
            };
            let (down, over) = (sorted(below.difference(&above).copied().collect()), sorted(above.difference(&below).copied().collect()));
            let one: Vec<u32> = below.intersection(&above).copied().collect();
            for (k, &g) in down.iter().enumerate() {
                self.ord[g as usize] = slots[k];
            }
            for (k, &g) in over.iter().rev().enumerate() {
                self.ord[g as usize] = slots[slots.len() - 1 - k];
            }
            if let Some(&rep) = one.iter().max_by_key(|g| self.members.get(g).map_or(1, Vec::len)) {
                let mut all = self.members.remove(&rep).unwrap_or_else(|| vec![rep]);
                for g in one.into_iter().filter(|&g| g != rep) {
                    let more = self.members.remove(&g).unwrap_or_else(|| vec![g]);
                    more.iter().for_each(|&i| self.comp[i as usize] = rep);
                    all.extend(more);
                }
                all.sort_unstable();
                self.members.insert(rep, all);
                self.ord[rep as usize] = slots[down.len()];
            }
        }
        self.settle(u);
        seen
    }

    /// Everything worked out from nothing: the nodes with another value, and
    /// whether the groups are the same.
    fn check(&self) -> (usize, bool) {
        let inf = self.t.informed(WAY);
        let (val, _) = self.t.solve(&inf, WAY);
        let apart = (0..val.len()).filter(|&i| val[i] != self.val[i] || inf[i] != self.inf[i]).count();
        let (comp, _, members) = self.t.groups();
        let same = members.len() == self.members.len()
            && members.values().all(|m| {
                m.iter().all(|&i| self.comp[i as usize] == self.comp[m[0] as usize])
                    && self.group(self.comp[m[0] as usize]).len() == m.len()
            });
        (apart, same && comp.len() == self.comp.len())
    }

    /// A made-up result for node `i`: a new search of a position below it, of
    /// itself, or its first one; sometimes a proven one.
    fn change(&mut self, i: u32, dice: &mut Dice) {
        let step = [-300, -100, -30, -5, 5, 30, 100, 300][dice.below(8)];
        let proven = [-10_000, 10_000][dice.below(2)];
        let far = dice.below(50) == 0;
        let moved = |x: i16| if far { proven } else { (x + step).clamp(-10_000, 10_000) };
        let x = &mut self.t.nodes[i as usize];
        if x.own == NONE {
            x.own = [-400, 0, 500, 1200][dice.below(4)];
            x.bound = if x.black { x.own + 60 } else { x.own - 60 };
        } else if x.leaf != NONE && dice.below(4) > 0 {
            x.leaf = moved(x.leaf);
        } else {
            x.own = moved(x.own);
            x.bound = if x.bound == NONE { NONE } else { moved(x.bound) };
        }
        self.settle(i);
    }
}

/// Repeatable random numbers.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 16) % n.max(1) as u64) as usize
    }
}

/// A node no edge should lead to: where hidden edges point.  It never has a
/// value, so a hidden move counts as one whose position is not in the tree.
fn add_nowhere(t: &mut Tree) -> u32 {
    t.nodes.push(Node { id: u32::MAX, end: t.edges.len() as u32, black: false, own: NONE, leaf: NONE, bound: NONE, moves: 1, leaves: 0 });
    t.nodes.len() as u32 - 1
}

fn incremental_run(a: &Args, v: &View, n: u64, out: &Option<std::path::PathBuf>) {
    let t0 = Instant::now();
    let ms = || t0.elapsed().as_millis() as u64;
    let (mut t, _) = load(v, n);
    let first = t.informed(Way::Both);
    let line = |x: &Node| last_line(v, PosId(u64::from(x.id)), x.black, x.own).0;
    for i in 0..t.nodes.len() {
        if t.nodes[i].own != NONE && t.numbered(i, &first) < usize::from(t.nodes[i].moves) {
            t.nodes[i].bound = line(&t.nodes[i]);
        }
    }
    drop(first);
    let Some(root) = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()).and_then(|r| t.node(r.0)) else {
        die("no start position")
    };
    // The whole tree, and the positions White's best moves lead through.
    let inf = t.informed(WAY);
    let start = ms();
    let (val, _) = t.solve(&inf, WAY);
    let solve_ms = ms() - start;
    let (mut seen, mut level, mut near) = (vec![false; t.nodes.len()], vec![root], Vec::new());
    let mut unknown = [0u64; 2];
    seen[root] = true;
    while let Some(i) = level.pop() {
        near.push(i as u32);
        unknown[usize::from(t.nodes[i].black)] += u64::from(!inf[i]);
        for e in t.edges_of(i) {
            let c = e.0 as usize;
            if (t.nodes[i].black || inf[c] && val[c] == val[i]) && !std::mem::replace(&mut seen[c], true) {
                level.push(c);
            }
        }
    }
    let (_, _, members) = t.groups();
    let mut sizes: Vec<usize> = members.values().map(Vec::len).collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let reach = near.iter().filter(|&&i| members.values().next().is_some() && inf[i as usize]).count();
    emit(
        out,
        &json!({"stage": "tree", "positions": n, "with_moves": t.nodes.len(), "edges": t.edges.len(), "root": val[root], "solve_ms": solve_ms,
            "no_value": inf.iter().filter(|x| !**x).count(), "near_whites_best_moves": near.len(), "near_with_a_value": reach,
            "near_without_a_value_white_black": unknown, "groups": sizes.len(), "in_groups": sizes.iter().sum::<usize>(),
            "largest": sizes.iter().take(8).collect::<Vec<_>>(), "ms": ms()})
        .to_string(),
    );

    // Hide some moves, to add them one by one later: any, and inside cycles.
    let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
    let (up, from) = parents_of(&t);
    let owner = |t: &Tree, e: u32| t.nodes.partition_point(|x| x.end <= e) as u32;
    let (cyclic, _, _) = t.groups();
    let nowhere = add_nowhere(&mut t);
    let mut from = from;
    from.push(*from.last().unwrap_or(&0));
    let want = a.n("changes", 5_000) as usize;
    let mut hidden: [Vec<(u32, u32, u32)>; 2] = [Vec::new(), Vec::new()];
    let mut tries = 0;
    while (hidden[0].len() < want || hidden[1].len() < want) && tries < 200_000_000 {
        tries += 1;
        let e = dice.below(t.edges.len()) as u32;
        let w = t.edges[e as usize].0;
        if w == nowhere {
            continue;
        }
        let u = owner(&t, e);
        let k = usize::from(cyclic[u as usize] == cyclic[w as usize]);
        if hidden[k].len() < want {
            hidden[k].push((e, u, w));
            t.edges[e as usize].0 = nowhere;
            if t.nodes[u as usize].own != NONE && t.nodes[u as usize].bound == NONE {
                t.nodes[u as usize].bound = line(&t.nodes[u as usize]);
            }
        }
    }
    let mut live = Live::new(t, up, from);
    let spread = |x: &mut Vec<u64>| {
        x.sort_unstable();
        [500, 900, 990, 999, 1000].map(|q| x.get((x.len() * q / 1000).min(x.len().saturating_sub(1))).copied().unwrap_or(0))
    };
    let big: Vec<u32> = live.members.values().max_by_key(|m| m.len()).cloned().unwrap_or_default();
    let grouped: Vec<u32> = live.members.values().flatten().copied().collect();
    let len = live.val.len() - 1;
    let report = |name: &str, live: &Live, mut c: [Vec<u64>; 4], total: u64| {
        let start = Instant::now();
        let (apart, same) = live.check();
        emit(
            out,
            &json!({"stage": name, "changes": c[0].len(), "columns": "50 90 99 99.9 100 percent", "microseconds": spread(&mut c[0]),
                "positions_worked_out": spread(&mut c[1]), "groups_solved": spread(&mut c[2]), "groups_looked_at_for_the_order": spread(&mut c[3]),
                "all_changes_ms": total / 1000, "positions_that_differ_from_a_full_calculation": apart, "same_groups": same,
                "full_calculation_ms": start.elapsed().as_millis() as u64, "root": live.val[root], "ms": ms()})
            .to_string(),
        );
    };
    for (name, list) in [("add_any_move", &hidden[0]), ("add_a_move_inside_a_cycle", &hidden[1])] {
        let mut c: [Vec<u64>; 4] = Default::default();
        for &(e, u, w) in list {
            let t1 = Instant::now();
            let seen = live.insert(e, u, w);
            c[0].push(t1.elapsed().as_micros() as u64);
            c[1].push(live.looks);
            c[2].push(live.solved);
            c[3].push(seen as u64);
        }
        let total = c[0].iter().sum();
        report(name, &live, c, total);
    }
    let same = live.val[..len].iter().zip(&val).filter(|x| x.0 != x.1).count();
    emit(out, &json!({"stage": "all_moves_back", "positions_that_differ_from_the_first_calculation": same}).to_string());
    for (name, from) in [
        ("newest_fifth", None),
        ("near_whites_best_moves", Some(&near)),
        ("in_a_cycle", Some(&grouped)),
        ("in_the_largest_group", Some(&big)),
    ] {
        for round in 0..a.n("rounds", 3) {
            let mut c: [Vec<u64>; 4] = Default::default();
            for _ in 0..want {
                let i = match from {
                    None => (len - 1 - dice.below(len / 5 + 1)) as u32,
                    Some(l) if l.is_empty() => continue,
                    Some(l) => l[dice.below(l.len())],
                };
                let t1 = Instant::now();
                live.change(i, &mut dice);
                c[0].push(t1.elapsed().as_micros() as u64);
                c[1].push(live.looks);
                c[2].push(live.solved);
                c[3].push(live.largest as u64);
            }
            let total = c[0].iter().sum();
            report(&format!("{name} {round}"), &live, c, total);
        }
    }
}
fn main() {
    let a = Args::parse();
    let db = a.path("db");
    let out = a.get("json").map(std::path::PathBuf::from);
    let maps = Maps::open_read_only(&db.join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    if a.n("sample", 0) > 0 {
        return sample(&v, a.n("sample", 0) as usize, a.n("walk", 200_000) as usize, a.flag("white"), &out);
    }
    let covered = maps.f(av2_store::layout::F_CORE).len() / CORE_SIZE as u64;
    let mut n = v.len().min(covered).min(u64::from(u32::MAX));
    if a.n("limit", 0) > 0 {
        n = n.min(a.n("limit", 0));
    }
    if a.flag("incremental") {
        return incremental_run(&a, &v, n, &out);
    }
    if a.flag("defaults") {
        return defaults_run(&a, &v, n, &out);
    }
    let t0 = Instant::now();
    let secs = || t0.elapsed().as_secs();
    let (mut t, own) = load(&v, n);
    emit(&out, &json!({"stage": "load", "positions": n, "with_moves": t.nodes.len(), "edges": t.edges.len(), "secs": secs()}).to_string());
    let inf = t.informed(Way::Plain);
    let inf3 = t.informed(Way::Three);
    let read = bounds(&v, &mut t, &inf);
    emit(&out, &json!({"stage": "bounds", "black_with_a_reply_without_a_number": read, "secs": secs()}).to_string());
    let (plain, r1) = t.solve(&inf, Way::Plain);
    let (capped, r2) = t.solve(&inf, Way::Leftover);
    let (three, r3) = t.solve(&inf3, Way::Three);
    let (both, r4) = t.solve(&t.informed(Way::Both), Way::Both);
    // How common cycles are (jean, 23-Dec-2026): among the positions worth
    // their best move, then among those of them worth more than 0.
    for (name, way, of, r) in [("plain", Way::Plain, &plain, r1), ("both", Way::Both, &both, r4)] {
        let inf = t.informed(way);
        let inner: Vec<bool> = (0..t.nodes.len()).map(|i| t.stands(i, &inf, way)).collect();
        emit(
            &out,
            &json!({"stage": "cycles", "by": name, "worth_their_best_move": inner.iter().filter(|&&x| x).count(),
                "groups_positions_largest": t.cycles(&inf, &|i| inner[i]),
                "above_0_groups_positions_largest": t.cycles(&inf, &|i| inner[i] && of[i] > 0),
                "value_depends_on_endless_play": r[2], "of_them_worth_0": r[3], "worth_more_than_0": r[4],
                "only_a_cycle_would_make_them_more_than_0": r[5],
                "more_than_0_and_a_cycle_could_raise_them_by_1_100_500": r[6..], "secs": secs()})
            .to_string(),
        );
    }
    // What a number for every move would take, by side to move.
    for black in [false, true] {
        let (mut c, mut some) = ([0u64; 6], 0u64);
        for i in (0..t.nodes.len()).filter(|&i| t.nodes[i].black == black) {
            let (x, with) = (&t.nodes[i], t.numbered(i, &inf3) as u64);
            let missing = u64::from(x.moves) - with;
            c[0] += 1;
            c[1] += u64::from(x.own != NONE);
            c[2] += u64::from(v.core(PosId(u64::from(x.id))).expanded());
            c[3] += u64::from(missing > 0);
            c[4] += u64::from(x.moves);
            c[5] += missing;
            some += u64::from(missing > 0 && x.own != NONE);
        }
        emit(
            &out,
            &json!({"stage": "coverage", "to_move": if black { "black" } else { "white" }, "positions_with_moves": c[0], "searched": c[1],
                "expanded": c[2], "with_a_move_without_a_number": c[3], "of_them_searched": some, "moves": c[4], "moves_without_a_number": c[5]})
            .to_string(),
        );
    }
    let missing = |i: usize| usize::from(t.nodes[i].moves) - t.numbered(i, &inf3);
    // Black positions with a search that need one more, for their missing replies.
    let waiting = (0..t.nodes.len()).filter(|&i| t.nodes[i].black && t.nodes[i].own != NONE && missing(i) > 0).count();
    let all_black = t.nodes.iter().filter(|x| x.black && x.own != NONE).count();
    emit(
        &out,
        &json!({"stage": "solved", "rounds_plain": r1, "rounds_leftover": r2, "rounds_three": r3, "rounds_both": r4, "black_with_an_eval": all_black,
            "of_them_with_a_reply_without_a_number": waiting, "secs": secs()})
        .to_string(),
    );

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
            "leftover": shown(by(&capped, id)), "plain": shown(by(&plain, id)), "three": shown(by(&three, id)), "both": shown(by(&both, id))})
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
    let ways: [(&str, Box<dyn Fn(u64) -> i16 + '_>); 5] = [
        ("stored", Box::new(stored)),
        ("leftover", Box::new(|i| by(&capped, i))),
        ("plain", Box::new(|i| by(&plain, i))),
        ("three", Box::new(|i| by(&three, i))),
        ("both", Box::new(|i| by(&both, i))),
    ];
    for (name, of) in &ways {
        let (mut id, mut line, mut seen) = (root.0, Vec::new(), HashSet::from([root.0]));
        for _ in 0..a.n("plies", 40) {
            let Some((mv, child)) = best(id, &**of) else { break };
            id = child;
            let mut r = row(id);
            r["move"] = json!(mv);
            if let Some(i) = t.node(id) {
                r["replies"] = json!(t.nodes[i].moves);
                r["with_number"] = json!(t.numbered(i, &inf3));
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
    let start = t.node(root.0).unwrap_or_else(|| die("the start position has no moves"));
    for (name, guide) in [("plain", &plain), ("three", &three)] {
        let mut apart: BTreeMap<&str, [u64; 4]> = BTreeMap::new();
        let mut thin = [0u64; 4];
        let mut wait = [0u64; 3];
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
            apart.entry(far(three[i], s)).or_default()[3] += 1;
            let mut push = |j: usize| {
                if !std::mem::replace(&mut seen[j], true) {
                    level.push(j);
                }
            };
            if x.black {
                thin[0] += 1;
                if missing(i) > 0 {
                    wait[0] += 1;
                    wait[1] += u64::from(x.own == NONE);
                    wait[2] += missing(i) as u64;
                }
                if x.bound != NONE && plain[i] > x.bound {
                    thin[1] += 1;
                    thin[2] += u64::from(plain[i] - x.bound >= 100);
                    thin[3] += u64::from(t.numbered(i, &inf) <= 5);
                }
                t.edges_of(i).iter().for_each(|e| push(e.0 as usize));
            } else if let Some(e) = t.edges_of(i).iter().filter(|e| guide[e.0 as usize] != NONE).max_by_key(|e| guide[e.0 as usize]) {
                // Unless the best move leads to a position without moves.
                if guide[e.0 as usize] >= x.leaf {
                    push(e.0 as usize);
                }
            }
        }
        emit(
            &out,
            &json!({"stage": "whites_best_moves", "by": name, "positions": positions,
            "apart_plain_leftover_plain_stored_leftover_stored_three_stored": apart,
            "black_with_a_reply_without_a_number": wait[0], "of_them_never_searched": wait[1], "replies_without_a_number": wait[2],
            "black_positions": thin[0], "plain_above_the_last_line": thin[1], "by_a_pawn_or_more": thin[2],
            "with_5_numbered_replies_or_fewer": thin[3], "secs": secs()})
            .to_string(),
        );
    }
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

    fn at_root(t: &Tree, way: Way) -> i16 {
        t.solve(&t.informed(way), way).0[0]
    }

    #[test]
    fn a_position_is_worth_its_best_numbered_move() {
        // White: a searched leaf, or a position where Black has one reply
        // with a number and one without.
        let t = tree(&[(false, 50, NONE, &[100], &[(1, NONE)]), (true, 999, 1300, &[1800, NONE], &[])]);
        assert_eq!(at_root(&t, Way::Plain), 1800);
        assert_eq!(at_root(&t, Way::Leftover), 1300, "the reply without a number may be as good as the last line");
        assert_eq!(at_root(&t, Way::Three), 999, "its own search until every reply has a number");
        let unsearched = tree(&[(false, 50, NONE, &[100], &[(1, NONE)]), (true, NONE, NONE, &[1800, NONE], &[])]);
        assert_eq!(at_root(&unsearched, Way::Three), 100, "an unsearched Black position passes nothing up");
        assert_eq!(at_root(&unsearched, Way::Both), 50, "White's own search too, until every move has a number");
        let complete = tree(&[(false, 50, NONE, &[100], &[(1, NONE)]), (true, NONE, NONE, &[1800, 1700], &[])]);
        assert_eq!(at_root(&complete, Way::Three), 1700);
        // The parent's own number for a move counts until its position has one.
        let t = tree(&[(true, 50, NONE, &[40], &[(1, 30)]), (false, NONE, NONE, &[NONE], &[])]);
        assert_eq!(at_root(&t, Way::Plain), 30);
        // No move has a number: its own search.
        let t = tree(&[(true, 50, NONE, &[NONE], &[])]);
        assert_eq!(at_root(&t, Way::Plain), 50);
    }

    #[test]
    fn a_move_without_a_number_counts_as_just_behind_the_last_line() {
        // White: the numbered moves fell below the last line of the search.
        let t = tree(&[(false, 90, 50, &[20, NONE], &[])]);
        assert_eq!(at_root(&t, Way::Defaults), 49);
        assert_eq!(at_root(&t, Way::BlackDefaults), 20);
        // Black: the numbered replies are worse for Black than the last line.
        let t = tree(&[(true, 90, 130, &[180, NONE], &[])]);
        assert_eq!(at_root(&t, Way::Defaults), 131);
        assert_eq!(at_root(&t, Way::BlackDefaults), 131);
        // Every move has a number: no default.
        assert_eq!(at_root(&tree(&[(true, 90, 130, &[180, 170], &[])]), Way::Defaults), 170);
        // No move has a number at all: its own search.
        assert_eq!(at_root(&tree(&[(true, 90, 130, &[NONE], &[])]), Way::Defaults), 90);
        // Without a search there is no default: the parent reads its own.
        let t = tree(&[(false, 90, 50, &[20], &[(1, NONE)]), (true, NONE, NONE, &[1800, NONE], &[])]);
        assert_eq!(at_root(&t, Way::Defaults), 49);
        // The default can end a repetition.
        let t = tree(&[(false, 7, 40, &[-300, NONE], &[(1, NONE)]), (true, 7, NONE, &[400], &[(0, NONE)])]);
        assert_eq!(at_root(&t, Way::Defaults), 39);
    }

    #[test]
    fn going_round_is_a_draw() {
        // 0 (White) <-> 1 (Black); each may leave instead.
        let round = |white_leaves: i16, black_leaves: i16| {
            at_root(&tree(&[(false, 7, NONE, &[white_leaves], &[(1, NONE)]), (true, 7, NONE, &[black_leaves], &[(0, NONE)])]), Way::Plain)
        };
        assert_eq!(round(-300, 400), 0, "both prefer the repetition");
        assert_eq!(round(200, 400), 200, "White leaves");
        assert_eq!(round(-300, -100), -100, "Black leaves");
        let t = tree(&[(false, 7, NONE, &[-300], &[(1, NONE)]), (true, 7, NONE, &[400], &[(0, NONE)])]);
        assert_eq!(t.solve(&t.informed(Way::Plain), Way::Plain).1[2..], [2, 2, 0, 2, 0, 0, 0], "both depend on the loop, both are draws");
        // jean's example: 600 by leaving, 1800 if the cycle held itself up.
        let t = tree(&[(false, 7, NONE, &[600], &[(1, NONE)]), (true, 7, NONE, &[1800], &[(0, NONE)])]);
        let (values, counts) = t.solve(&t.informed(Way::Plain), Way::Plain);
        assert_eq!((values, &counts[2..]), (vec![600, 600], &[2, 0, 2, 0, 2, 2, 2][..]));
        let t = tree(&[(false, 7, NONE, &[-300], &[(1, NONE)]), (true, 7, NONE, &[400], &[(0, NONE)])]);
        let inf = t.informed(Way::Plain);
        assert_eq!(t.cycles(&inf, &|_| true), [1, 2, 2]);
        assert_eq!(t.cycles(&inf, &|i| i == 0), [0, 0, 0]);
        // Two cycles that share a position are one group; a tail is in none.
        let n: &[i16] = &[];
        let t = tree(&[
            (false, 1, NONE, n, &[(1, NONE)]),
            (true, 1, NONE, n, &[(2, NONE), (0, NONE)]),
            (false, 1, NONE, n, &[(1, NONE), (3, NONE)]),
            (true, 1, NONE, &[5], &[]),
        ]);
        assert_eq!(t.cycles(&t.informed(Way::Plain), &|_| true), [1, 3, 3]);
    }

    /// Small random trees full of cycles: after every change, and after every
    /// move that is added, the values are those of a whole calculation.
    #[test]
    fn one_change_at_a_time_gives_the_whole_calculation() {
        let (mut grouped, mut merged, mut negative) = (0, 0, 0);
        for seed in 1..=1_500u64 {
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let n = 3 + dice.below(14);
            let mut t = Tree::default();
            for id in 0..n {
                let black = dice.below(2) == 0;
                let number = |d: &mut Dice| [NONE, -500, -200, -1, 0, 1, 200, 500, 700, 900][d.below(10)];
                let (own, leaf) = (number(&mut dice), number(&mut dice));
                let edges = dice.below(4);
                for _ in 0..edges {
                    t.edges.push((dice.below(n) as u32, if dice.below(3) == 0 { number(&mut dice) } else { NONE }));
                }
                let bound = if own == NONE {
                    NONE
                } else if black {
                    own + 50
                } else {
                    own - 50
                };
                let leaves = u16::from(leaf != NONE);
                let moves = edges as u16 + leaves + dice.below(2) as u16;
                t.nodes.push(Node { id: id as u32, end: t.edges.len() as u32, black, own, leaf, bound, moves, leaves });
            }
            let (up, mut from) = parents_of(&t);
            from.push(from[n]);
            let nowhere = add_nowhere(&mut t);
            let mut hidden = Vec::new();
            for e in 0..t.edges.len() as u32 {
                if dice.below(3) == 0 {
                    let u = t.nodes.partition_point(|x| x.end <= e) as u32;
                    hidden.push((e, u, t.edges[e as usize].0));
                    t.edges[e as usize].0 = nowhere;
                }
            }
            let mut live = Live::new(t, up, from);
            assert_eq!(live.check(), (0, true));
            for step in 0..40 {
                if step % 3 == 0 && !hidden.is_empty() {
                    let (e, u, w) = hidden.swap_remove(dice.below(hidden.len()));
                    let before = live.members.values().map(Vec::len).sum::<usize>();
                    live.insert(e, u, w);
                    merged += usize::from(live.members.values().map(Vec::len).sum::<usize>() > before);
                } else {
                    live.change(dice.below(n) as u32, &mut dice);
                }
                assert_eq!(live.check(), (0, true), "seed {seed} step {step}");
                for i in 0..n {
                    for e in live.t.edges_of(i) {
                        let (p, c) = (live.comp[i], live.comp[e.0 as usize]);
                        assert!(p == c || live.ord[p as usize] > live.ord[c as usize], "children first");
                    }
                }
                grouped += usize::from(live.solved > 0);
                negative += usize::from(live.val.iter().any(|&x| x != NONE && x < 0));
            }
        }
        assert!(grouped > 5_000 && merged > 500 && negative > 5_000, "the trees have cycles: {grouped} {merged} {negative}");
    }
}
