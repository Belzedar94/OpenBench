//! The evals of the tree by minimax, in memory: the whole tree at once
//! ([`Tree`]) and kept exact one batch at a time ([`Live`]).  See `av2-minimax`
//! for the rules it can calculate; read-only, nothing here writes the graph.

use av2_model::{Edge, GraphRead, Move, PosId};
use av2_store::shown::Entry;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};

pub const NONE: i16 = i16::MIN;
pub const LOW: i16 = -20_000;
pub const HIGH: i16 = 20_000;

/// Which numbering (module doc).
#[derive(Clone, Copy, PartialEq)]
pub enum Way {
    Plain,
    Leftover,
    Three,
    Both,
    Defaults,
    /// As `Defaults`, but White's moves without a number do not count.
    BlackDefaults,
}

/// An open position with moves in the tree.
pub struct Node {
    pub id: u32,
    /// The end of its edges (they begin where the previous node's end).
    pub end: u32,
    pub black: bool,
    /// Proven since it was read: worth its result, and its moves are gone.
    pub closed: bool,
    /// Its own search.
    pub own: i16,
    /// The best number among the moves to positions that are not nodes.
    pub leaf: i16,
    /// The last line of its search, read when some reply has no number.
    pub bound: i16,
    /// Its moves, and those to positions that are not nodes with a number.
    pub moves: u16,
    pub leaves: u16,
}

#[derive(Default)]
pub struct Tree {
    pub nodes: Vec<Node>,
    /// The moves to other nodes: `(node, the parent's own number for it)`.
    pub edges: Vec<(u32, i16)>,
    /// Nodes added after `load`, by position, and moves changed after it.
    newer: HashMap<u32, u32>,
    over: HashMap<u32, Vec<(u32, i16)>>,
    moved: Vec<bool>,
}

impl Node {
    /// The same data (the place of its moves apart).
    fn same(&self, o: &Node) -> bool {
        let of = |n: &Node| (n.black, n.closed, n.own, n.leaf, n.bound, n.moves, n.leaves);
        of(self) == of(o)
    }
}

/// Whether a position is worth its moves: open and expanded, so that every
/// legal move is in the tree.  Any other has its own search, also when some
/// of its moves are there.
pub fn is_node(c: &av2_model::Core) -> bool {
    c.is_open() && c.expanded()
}

/// The better of two numbers for the side to move; `NONE` is no number.
pub fn better(black: bool, a: i16, b: i16) -> i16 {
    match (a, b) {
        (NONE, x) | (x, NONE) => x,
        _ if black => a.min(b),
        _ => a.max(b),
    }
}

/// What a move without a number counts as with `Way::Defaults`.
pub fn default_of(n: &Node) -> i16 {
    match n.bound {
        NONE => NONE,
        b if n.black => b + 1,
        b => b - 1,
    }
}

impl Tree {
    pub fn edges_of(&self, i: usize) -> &[(u32, i16)] {
        if self.moved.get(i).is_some_and(|&x| x) {
            return self.over.get(&(i as u32)).map_or(&[], Vec::as_slice);
        }
        let from = if i == 0 { 0 } else { self.nodes[i - 1].end };
        &self.edges[from as usize..self.nodes[i].end as usize]
    }

    /// The node of a position.
    pub fn node(&self, id: u64) -> Option<usize> {
        let first = self.nodes.len() - self.newer.len();
        let old = self.nodes[..first].binary_search_by_key(&id, |n| u64::from(n.id)).ok();
        old.or_else(|| self.newer.get(&u32::try_from(id).ok()?).map(|&i| i as usize))
    }

    /// A node without moves for position `id`; its number.
    pub fn add(&mut self, id: u64) -> u32 {
        let i = self.nodes.len() as u32;
        self.nodes.push(Node {
            id: id as u32,
            end: 0,
            black: false,
            closed: false,
            own: NONE,
            leaf: NONE,
            bound: NONE,
            moves: 0,
            leaves: 0,
        });
        self.newer.insert(id as u32, i);
        *self.over_mut(i) = Vec::new();
        i
    }

    /// The moves of a node, to change them.
    pub fn over_mut(&mut self, i: u32) -> &mut Vec<(u32, i16)> {
        if !self.moved.get(i as usize).is_some_and(|&x| x) {
            let now = if (i as usize) < self.nodes.len() - self.newer.len() { self.edges_of(i as usize).to_vec() } else { Vec::new() };
            self.moved.resize(self.nodes.len().max(self.moved.len()), false);
            self.moved[i as usize] = true;
            self.over.insert(i, now);
        }
        self.over.entry(i).or_default()
    }

    /// Which nodes have a value at all.
    pub fn informed(&self, way: Way) -> Vec<bool> {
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
    pub fn numbered(&self, i: usize, inf: &[bool]) -> usize {
        usize::from(self.nodes[i].leaves) + self.edges_of(i).iter().filter(|e| e.1 != NONE || inf[e.0 as usize]).count()
    }

    /// Whether a node is worth its best move, not its own search.
    pub fn stands(&self, i: usize, inf: &[bool], way: Way) -> bool {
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
    pub fn defaults(&self, i: usize, inf: &[bool], way: Way) -> bool {
        let sides = way == Way::Defaults || way == Way::BlackDefaults && self.nodes[i].black;
        sides && self.numbered(i, inf) < usize::from(self.nodes[i].moves)
    }

    /// The best of a node's numbered moves and, if `lacks`, of its default.
    pub fn best(&self, i: usize, inf: &[bool], lacks: bool, val: &dyn Fn(usize) -> i16) -> i16 {
        let n = &self.nodes[i];
        let mut v = if lacks { better(n.black, n.leaf, default_of(n)) } else { n.leaf };
        for e in self.edges_of(i) {
            v = better(n.black, v, if inf[e.0 as usize] { val(e.0 as usize) } else { e.1 });
        }
        v
    }

    /// One solution: what an endless game counts as is `start`.
    pub fn solution(&self, inf: &[bool], start: i16, way: Way) -> (Vec<i16>, usize) {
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
    pub fn solve(&self, inf: &[bool], way: Way) -> (Vec<i16>, [usize; 9]) {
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
    pub fn groups(&self) -> (Vec<u32>, Vec<u32>, HashMap<u32, Vec<u32>>) {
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
    pub fn cycles(&self, inf: &[bool], keep: &dyn Fn(usize) -> bool) -> [usize; 3] {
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

/// A position's own number: the result of a proven one, or its search.
pub fn own_of(c: &av2_model::Core) -> i16 {
    av2_rules::conv::status_eval(c.status()).map(|e| e as i16).or(c.eval()).unwrap_or(NONE)
}

/// The number of the move `e` to a position that is not a node: as the pages
/// read it (`GraphRead::edge_core`), a position nobody searched is worth what
/// the parent's own search said of the move, not another parent's.
fn number_of(g: &impl GraphRead, e: &Edge, own: i16, claim: i16) -> i16 {
    let borrowed = || g.core(e.child).is_open() && g.ext(e.child).is_none_or(|x| x.nodes_invested == 0);
    if own == NONE || claim != NONE && claim != own && borrowed() { claim } else { own }
}

/// The tree, and every position's own number (one i16 a position).
pub fn load(v: &impl GraphRead, n: u64) -> (Tree, Vec<i16>) {
    let mut own = Vec::with_capacity(n as usize);
    let mut t = Tree::default();
    for i in 0..n {
        let c = v.core(PosId(i));
        own.push(own_of(&c));
        if is_node(&c) {
            t.nodes.push(Node {
                id: i as u32,
                end: 0,
                black: c.black_to_move(),
                closed: false,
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
                let number = number_of(v, e, own[c], claim);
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

/// The last line of a position's own search, from the word the store keeps or
/// else from the text; and which of these it was: 0 the word, 1 the text of a
/// list, 2 one line only, 3 the last line is a mate (the moves behind it are
/// lost), 4 no text.
///
/// With no text nobody searched the position: `own` is what a line of its
/// parent says of it, so it is what its best move is worth.  A move without a
/// number then counts as `own` itself ([`default_of`] goes one behind what is
/// returned), not as 0.01 worse: with one reply searched the position moved by
/// 0.01 away from the line it stands on (math_god, 30-Dec-2026).
pub fn last_line(v: &impl GraphRead, id: PosId, black: bool, own: i16) -> (i16, usize) {
    let clamp = |x: i64| x.clamp(-10_000, 10_000) as i16;
    let unsearched = (if black { own - 1 } else { own + 1 }, 4);
    let Some(ext) = v.ext(id) else { return unsearched };
    if let Some(Some(b)) = av2_model::record::derived::bound_of(ext.showcase_word) {
        return (v.of_search(id, clamp(b.into())), 0);
    }
    let Some(text) = (!ext.analysis.is_none()).then(|| v.blob(ext.analysis)).flatten() else { return unsearched };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_slice(&text) else { return unsearched };
    let current: Vec<_> = items.iter().filter(|l| !l["prior_pass"].as_bool().unwrap_or(false)).collect();
    match current.last() {
        None => unsearched,
        Some(l) => match l["eval_cp"].as_i64() {
            Some(x) if current.len() > 1 => (v.of_search(id, clamp(x)), 1),
            _ if current.len() == 1 => (own, 2),
            Some(_) | None => (if black { 10_000 } else { -10_000 }, 3),
        },
    }
}

/// The tree with the defaults it needs, ready for [`Live::new`].
pub fn load_ready(v: &impl GraphRead) -> Tree {
    let n = v.len().min(u64::from(u32::MAX));
    let (mut t, own) = load(v, n);
    drop(own);
    let first = t.informed(Way::Both);
    for i in 0..t.nodes.len() {
        let x = &t.nodes[i];
        if x.own != NONE && t.numbered(i, &first) < usize::from(x.moves) {
            t.nodes[i].bound = last_line(v, PosId(u64::from(x.id)), x.black, x.own).0;
        }
    }
    t
}

/// `ids`, their parents, and the parents of each of these that is not a node:
/// whatever two trees may read again for `ids`.  Which positions one of them
/// reads depends on what it holds: a position proven since it was read is
/// still a node of the older tree, so only the newer one reads its parents.
/// Two trees that read all of these from the same graph hold the same there.
pub fn around(g: &impl GraphRead, ids: impl IntoIterator<Item = u64>) -> Vec<u64> {
    let mut all: BTreeSet<u64> = ids.into_iter().collect();
    let mut todo: Vec<u64> = all.iter().copied().collect();
    let mut ps = Vec::new();
    while let Some(id) = todo.pop() {
        ps.clear();
        g.parents(PosId(id), &mut ps);
        for p in &ps {
            if all.insert(p.0) && !is_node(&g.core(*p)) {
                todo.push(p.0);
            }
        }
    }
    all.into_iter().collect()
}

/// The values kept exact one change at a time (jean, 24-Dec-2026), with
/// [`Way::Defaults`].  The positions that reach each other form a group; the
/// groups have an order, children first.  A change works out its own group
/// again, whole, and then the groups above it whose numbers moved.
///
/// [`Live::refresh`] reads the positions a batch changed from the graph again:
/// new searches, new positions and moves, claims and proofs.
pub struct Live {
    pub t: Tree,
    pub inf: Vec<bool>,
    pub val: Vec<i16>,
    /// The group of a node, named by one of its members.
    pub comp: Vec<u32>,
    /// By that member: children have smaller numbers than their parents.
    ord: Vec<i64>,
    /// The groups of two or more.
    pub members: HashMap<u32, Vec<u32>>,
    /// The moves into a node at the start, by `from[node]..from[node + 1]`,
    /// and those added since.  A parent may be listed that no longer is one.
    up: Vec<u32>,
    from: Vec<u32>,
    more_up: HashMap<u32, Vec<u32>>,
    low: Vec<i16>,
    high: Vec<i16>,
    dirty: Vec<u32>,
    /// Nodes read again or with another value since the last `place`.
    touched: HashSet<u32>,
    plies: Vec<u16>,
    dice: Dice,
    /// Of the last change: positions worked out, groups of two or more solved,
    /// the largest of them, groups looked at to keep the order.
    pub looks: u64,
    pub solved: u64,
    pub largest: usize,
    pub ordered: usize,
}

const WAY: Way = Way::Defaults;

/// The values the whole calculation gives.
pub fn whole(t: &Tree) -> (Vec<bool>, Vec<i16>) {
    let inf = t.informed(WAY);
    let val = t.solve(&inf, WAY).0;
    (inf, val)
}

/// What `node` and its moves are in the graph now.
fn read(t: &Tree, g: &impl GraphRead, id: u64) -> (Node, Vec<(u32, i16)>) {
    let c = g.core(PosId(id));
    let mut n = Node {
        id: id as u32,
        end: 0,
        black: c.black_to_move(),
        closed: !c.is_open(),
        own: own_of(&c),
        leaf: NONE,
        bound: NONE,
        moves: 0,
        leaves: 0,
    };
    let mut edges = Vec::new();
    if n.closed {
        return (n, edges);
    }
    let (mut es, mut claims) = (Vec::new(), Vec::new());
    g.children(PosId(id), &mut es);
    if g.claims_on_edges() {
        g.claims(PosId(id), &mut claims);
    }
    for e in &es {
        let claim = claims.iter().find(|c| c.mv == e.mv).map_or(NONE, |c| c.eval_cp);
        if let Some(j) = t.node(e.child.0) {
            edges.push((j as u32, claim));
        } else {
            let number = number_of(g, e, own_of(&g.core(e.child)), claim);
            n.leaf = better(n.black, n.leaf, number);
            n.leaves += u16::from(number != NONE);
        }
    }
    n.moves = es.len() as u16;
    if n.own != NONE {
        n.bound = last_line(g, PosId(id), n.black, n.own).0;
    }
    (n, edges)
}

impl Live {
    pub fn new(t: Tree) -> Live {
        let (inf, val) = whole(&t);
        let (comp, ord, members) = t.groups();
        let n = val.len();
        let mut from = vec![0u32; n + 1];
        for e in &t.edges {
            from[e.0 as usize + 1] += 1;
        }
        for i in 1..from.len() {
            from[i] += from[i - 1];
        }
        let (mut at, mut up) = (from.clone(), vec![0; t.edges.len()]);
        for i in 0..n {
            for e in t.edges_of(i) {
                up[at[e.0 as usize] as usize] = i as u32;
                at[e.0 as usize] += 1;
            }
        }
        // Room between two groups for new ones.
        let ord = ord.into_iter().map(|x| i64::from(x) << 32).collect();
        Live {
            t,
            inf,
            val,
            comp,
            ord,
            members,
            up,
            from,
            more_up: HashMap::new(),
            low: vec![0; n],
            high: vec![0; n],
            dirty: Vec::new(),
            touched: HashSet::new(),
            plies: Vec::new(),
            dice: Dice(0x9e37_79b9_7f4a_7c15),
            looks: 0,
            solved: 0,
            largest: 0,
            ordered: 0,
        }
    }

    fn parents(&self, c: u32) -> Vec<u32> {
        let old = self.from.get(c as usize + 1).map_or(&[][..], |&to| &self.up[self.from[c as usize] as usize..to as usize]);
        let new = self.more_up.get(&c).map_or(&[][..], Vec::as_slice);
        let mut v: Vec<u32> = old.iter().chain(new).copied().filter(|&p| self.t.edges_of(p as usize).iter().any(|e| e.0 == c)).collect();
        v.dedup();
        v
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

    /// After the data of the `dirty` nodes changed: every value exact again.
    fn settle(&mut self) {
        self.touched.extend(&self.dirty);
        let mut waiting: HashSet<u32> = self.dirty.drain(..).map(|i| self.comp[i as usize]).collect();
        let mut heap: BinaryHeap<_> = waiting.iter().map(|&g| Reverse((self.ord[g as usize], g))).collect();
        while let Some(Reverse((_, rep))) = heap.pop() {
            waiting.remove(&rep);
            for (c, old) in self.work(rep) {
                let new = self.val[c as usize];
                self.touched.insert(c);
                for p in self.parents(c) {
                    let g = self.comp[p as usize];
                    if g != rep && !self.idle(p as usize, old, new) && waiting.insert(g) {
                        heap.push(Reverse((self.ord[g as usize], g)));
                    }
                }
            }
        }
    }

    /// Node `u` has a new move to node `w`: the groups and their order are
    /// kept (Pearce and Kelly).
    fn link(&mut self, u: u32, w: u32) {
        if !self.parents(w).contains(&u) {
            self.more_up.entry(w).or_default().push(u);
        }
        self.t.over_mut(u).push((w, NONE));
        let (cu, cw) = (self.comp[u as usize], self.comp[w as usize]);
        let (bottom, top) = (self.ord[cu as usize], self.ord[cw as usize]);
        if cu == cw || top < bottom {
            return;
        }
        let walk = |start: u32, down: bool| {
            let (mut set, mut todo) = (HashSet::from([start]), vec![start]);
            while let Some(g) = todo.pop() {
                for i in self.group(g) {
                    let next: Vec<u32> = if down { self.t.edges_of(i as usize).iter().map(|e| e.0).collect() } else { self.parents(i) };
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
        self.ordered += below.len() + above.len();
        let mut slots: Vec<i64> = below.union(&above).map(|&g| self.ord[g as usize]).collect();
        slots.sort_unstable();
        let sorted = |mut x: Vec<u32>| {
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

    /// Node `u` read again; whether anything about it changed.
    fn put(&mut self, u: u32, n: Node, edges: Vec<(u32, i16)>) -> bool {
        let old = self.t.edges_of(u as usize).to_vec();
        let same = old.len() == edges.len() && old.iter().zip(&edges).all(|(a, b)| a == b);
        if same && self.t.nodes[u as usize].same(&n) {
            return false;
        }
        let end = self.t.nodes[u as usize].end;
        self.t.nodes[u as usize] = Node { end, ..n };
        if !same {
            let kept: Vec<(u32, i16)> = edges.iter().filter(|e| old.iter().any(|o| o.0 == e.0)).copied().collect();
            let new: Vec<u32> = edges.iter().map(|e| e.0).filter(|w| !old.iter().any(|o| o.0 == *w)).collect();
            *self.t.over_mut(u) = kept;
            for w in new {
                self.link(u, w);
            }
            // The same moves, now in the graph's order and with their claims.
            *self.t.over_mut(u) = edges;
        }
        self.dirty.push(u);
        true
    }

    /// Reads the positions `ids` again (those a batch wrote) and makes every
    /// value exact.  How many nodes changed.
    pub fn refresh(&mut self, g: &impl GraphRead, ids: &[u64]) -> usize {
        (self.looks, self.solved, self.largest, self.ordered) = (0, 0, 0, 0);
        let (mut again, mut new) = (BTreeSet::new(), Vec::new());
        let mut above = Vec::new();
        for &id in ids {
            if self.t.node(id).is_some() {
                again.insert(id);
                continue;
            }
            // Its parents read it as a plain number, or as a node from now on.
            g.parents(PosId(id), &mut above);
            if is_node(&g.core(PosId(id))) {
                new.push(id);
                let i = self.t.add(id);
                self.inf.push(false);
                self.val.push(NONE);
                self.low.push(NONE);
                self.high.push(NONE);
                self.comp.push(i);
                self.ord.push(0);
            }
        }
        again.extend(above.iter().map(|p| p.0).filter(|&p| self.t.node(p).is_some()));
        let mut changed = 0;
        let mut unplaced: HashSet<u64> = new.iter().copied().collect();
        // First a place for each new one, then the moves.
        for &id in &new {
            let Some(u) = self.t.node(id) else { continue };
            // A place between its children and its parents, if there is one.
            let (_, edges) = read(&self.t, g, id);
            let ord = |live: &Live, j: u32| {
                (!unplaced.contains(&u64::from(live.t.nodes[j as usize].id))).then(|| live.ord[live.comp[j as usize] as usize])
            };
            let under = edges.iter().filter_map(|e| ord(self, e.0)).max();
            let mut ps = Vec::new();
            g.parents(PosId(id), &mut ps);
            let over = ps.iter().filter_map(|p| self.t.node(p.0)).filter_map(|j| ord(self, j as u32)).min();
            let free = |lo: i64, hi: i64, d: &mut Dice| lo + 1 + d.below((hi - lo - 1).clamp(1, 1 << 40) as usize) as i64;
            self.ord[u] = match (under, over) {
                (Some(a), Some(b)) if b - a > 1 => free(a, b, &mut self.dice),
                (Some(a), _) => free(a, a + (1 << 20), &mut self.dice),
                (None, Some(b)) => free(b - (1 << 32), b, &mut self.dice),
                (None, None) => free(0, 1 << 32, &mut self.dice),
            };
            unplaced.remove(&id);
        }
        for id in new {
            let Some(u) = self.t.node(id) else { continue };
            let (n, edges) = read(&self.t, g, id);
            changed += 1;
            self.touched.insert(u as u32);
            again.remove(&id);
            if !self.put(u as u32, n, edges) {
                self.dirty.push(u as u32);
            }
        }
        for id in again {
            let Some(u) = self.t.node(id) else { continue };
            let (n, edges) = read(&self.t, g, id);
            changed += usize::from(self.put(u as u32, n, edges));
            // Its value may stand on another move now, with the same data.
            self.touched.insert(u as u32);
        }
        self.settle();
        changed
    }

    /// How many values differ from the whole calculation on the same tree.
    pub fn check(&self) -> usize {
        let (inf, val) = whole(&self.t);
        (0..val.len()).filter(|&i| val[i] != self.val[i] || inf[i] != self.inf[i]).count()
    }

    /// Those of `ids` that the graph now holds with other data than this tree.
    pub fn stale(&self, g: &impl GraphRead, ids: &[u64]) -> Vec<u64> {
        let old = |id: u64| self.t.node(id).filter(|&i| !self.t.nodes[i].closed || g.core(PosId(id)).is_open());
        let differs = |id: u64, i: usize| {
            let (mut n, edges) = read(&self.t, g, id);
            // The last line is read at the start only where it is needed.
            if self.t.nodes[i].bound == NONE {
                n.bound = NONE;
            }
            !self.t.nodes[i].same(&n) || self.t.edges_of(i) != edges
        };
        ids.iter().copied().filter(|&id| old(id).is_some_and(|i| differs(id, i))).collect()
    }

    /// Up to `most` positions with another value or other data, and both.
    pub fn differences(&self, other: &Live, most: usize) -> Vec<String> {
        let of = |l: &Live, i: usize| {
            let n = &l.t.nodes[i];
            let edges: Vec<_> = l.t.edges_of(i).iter().map(|e| (l.t.nodes[e.0 as usize].id, l.inf[e.0 as usize], e.1)).collect();
            let numbered = l.t.numbered(i, &l.inf);
            (l.val[i], l.inf[i], n.own, n.black, n.moves, numbered, n.leaf, n.leaves, n.bound, edges)
        };
        let open = self.t.nodes.iter().enumerate().filter(|x| !x.1.closed);
        open.filter_map(|(i, n)| {
            let j = other.t.node(u64::from(n.id))?;
            let (a, b) = (of(self, i), of(other, j));
            let key = |x: &(i16, bool, i16, bool, u16, usize, i16, u16, i16, Vec<_>)| (x.0, x.1, x.2, x.3, x.4, x.5);
            (key(&a) != key(&b)).then(|| format!("{}: {a:?} / {b:?}", n.id))
        })
        .take(most)
        .collect()
    }

    /// Against another one: `[open positions of this one, not in the other,
    /// with another value, with other data]`.
    pub fn apart(&self, other: &Live) -> [usize; 4] {
        let mut out = [0; 4];
        for (i, n) in self.t.nodes.iter().enumerate().filter(|x| !x.1.closed) {
            out[0] += 1;
            let Some(j) = other.t.node(u64::from(n.id)) else {
                out[1] += 1;
                continue;
            };
            let m = &other.t.nodes[j];
            out[2] += usize::from(self.val[i] != other.val[j] || self.inf[i] != other.inf[j]);
            let (a, b) = (self.t.numbered(i, &self.inf), other.t.numbered(j, &other.inf));
            out[3] += usize::from((n.own, n.black, n.moves, a) != (m.own, m.black, m.moves, b));
        }
        out
    }
}

/// `plies` of an eval that rests on no search: a game without an end.
const ENDLESS: u16 = 999;

impl Live {
    /// The eval of node `i`, the move it comes from and how many plies below:
    /// of the moves worth the same, the one with the nearest search.
    fn entry(&self, g: &impl GraphRead, i: usize) -> Option<Entry> {
        if self.t.nodes[i].closed || !self.inf[i] {
            return None;
        }
        let (eval, n) = (self.val[i], &self.t.nodes[i]);
        let own = Entry { eval, mv: Move::NONE, plies: 0 };
        if !self.t.stands(i, &self.inf, WAY) || self.t.defaults(i, &self.inf, WAY) && default_of(n) == eval {
            return Some(own);
        }
        let (mut es, mut claims) = (Vec::new(), Vec::new());
        g.children(PosId(u64::from(n.id)), &mut es);
        if g.claims_on_edges() {
            g.claims(PosId(u64::from(n.id)), &mut claims);
        }
        let mut best: Option<Entry> = None;
        for e in &es {
            let claim = || claims.iter().find(|c| c.mv == e.mv).map_or(NONE, |c| c.eval_cp);
            let (number, below) = match self.t.node(e.child.0) {
                Some(j) if self.inf[j] => (self.val[j], self.plies[j]),
                Some(_) => (claim(), 0),
                None => (number_of(g, e, own_of(&g.core(e.child)), claim()), 0),
            };
            let plies = below.saturating_add(1).min(ENDLESS);
            if number == eval && best.is_none_or(|b| plies < b.plies) {
                best = Some(Entry { eval, mv: e.mv, plies });
            }
        }
        Some(best.unwrap_or(own))
    }

    /// The entry of every node, from nothing.
    pub fn place_all(&mut self, g: &impl GraphRead, mut out: impl FnMut(u64, Option<Entry>)) {
        self.touched.clear();
        let n = self.val.len();
        self.plies = vec![ENDLESS; n];
        // From the searches up: one ply more each time.
        let mut level: Vec<u32> = Vec::new();
        let mut next: Vec<u32> = Vec::new();
        for i in 0..n {
            let x = &self.t.nodes[i];
            if x.closed
                || !self.inf[i]
                || !self.t.stands(i, &self.inf, WAY)
                || self.t.defaults(i, &self.inf, WAY) && default_of(x) == self.val[i]
            {
                self.plies[i] = 0;
                level.push(i as u32);
            } else if x.leaf == self.val[i] || self.t.edges_of(i).iter().any(|e| !self.inf[e.0 as usize] && e.1 == self.val[i]) {
                next.push(i as u32);
            }
        }
        let mut d = 0;
        while (!level.is_empty() || !next.is_empty()) && d + 1 < ENDLESS {
            d += 1;
            for c in std::mem::take(&mut level) {
                let c = c as usize;
                if !self.inf[c] {
                    continue;
                }
                next.extend(
                    self.parents(c as u32)
                        .into_iter()
                        .filter(|&p| self.plies[p as usize] == ENDLESS && self.val[p as usize] == self.val[c]),
                );
            }
            for p in std::mem::take(&mut next) {
                if self.plies[p as usize] == ENDLESS {
                    self.plies[p as usize] = d;
                    level.push(p);
                }
            }
        }
        for i in 0..n {
            out(u64::from(self.t.nodes[i].id), self.entry(g, i));
        }
    }

    /// The entries that the changes since the last call may have changed.
    pub fn place(&mut self, g: &impl GraphRead, mut out: impl FnMut(u64, Option<Entry>)) {
        let touched = std::mem::take(&mut self.touched);
        self.plies.resize(self.val.len(), 0);
        let mut waiting: BTreeSet<(i64, u32)> = BTreeSet::new();
        for &i in &touched {
            waiting.insert((self.ord[self.comp[i as usize] as usize], i));
            waiting.extend(self.parents(i).into_iter().map(|p| (self.ord[self.comp[p as usize] as usize], p)));
        }
        // How far below only names the source of an eval: in a cycle it may
        // stay a little off until the next `place_all`.
        let mut more = waiting.len() + 5_000;
        while let Some((_, i)) = waiting.pop_first() {
            let e = self.entry(g, i as usize);
            out(u64::from(self.t.nodes[i as usize].id), e);
            let plies = e.map_or(0, |e| e.plies);
            if plies != self.plies[i as usize] {
                self.plies[i as usize] = plies;
                for p in self.parents(i).into_iter().filter(|&p| self.val[p as usize] == self.val[i as usize]) {
                    if more > 0 && waiting.insert((self.ord[self.comp[p as usize] as usize], p)) {
                        more -= 1;
                    }
                }
            }
        }
    }

    /// How many entries of a file are not the eval of their node.
    pub fn wrong_in(&self, get: impl Fn(u64) -> Option<Entry>) -> usize {
        let one = |i: usize| self.inf[i].then_some(self.val[i]);
        (0..self.val.len()).filter(|&i| !self.t.nodes[i].closed && get(u64::from(self.t.nodes[i].id)).map(|e| e.eval) != one(i)).count()
    }
}

/// Repeatable random numbers.
pub struct Dice(pub u64);

impl Dice {
    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) % n.max(1) as u64) as usize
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
                closed: false,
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

    /// math_god, 30-Dec-2026: a searched position showed 0.01 more than its
    /// line once one reply to the unsearched move had a search.
    #[test]
    fn a_position_nobody_searched_keeps_the_number_of_its_parents_line() {
        use av2_model::record::{F_BLACK_TO_MOVE, F_EXPANDED, derived};
        use av2_model::{Core, Ext, Fingerprint, GraphWrite};
        for black in [true, false] {
            let to = |x: i16| if black { x } else { -x };
            let mut g = av2_store::mem::MemGraph::new();
            // 0, searched, leads to 1, which its line gives 578.  1 has two
            // replies: 2, searched, and 3, that nobody looked at.
            for (id, eval) in [578, 578, 700, NONE].into_iter().enumerate() {
                let mut c = Core { eval_cp: if eval == NONE { NONE } else { to(eval) }, ..Core::default() };
                c.set_flag(F_BLACK_TO_MOVE, (id == 1) == black);
                c.set_flag(F_EXPANDED, id < 2);
                g.create(Fingerprint([id as u8; 12]), None, c).unwrap();
            }
            let edge = |c: u64| Edge { child: PosId(c), mv: Move(c as u16) };
            g.set_children(PosId(0), &[edge(1)]).unwrap();
            g.set_children(PosId(1), &[edge(2), edge(3)]).unwrap();
            let shown = |g: &av2_store::mem::MemGraph| {
                let mut live = Live::new(load_ready(g));
                let mut out = [None; 4];
                live.place_all(g, |id, e| out[id as usize] = e.map(|e| (to(e.eval), e.mv.0, e.plies)));
                let refreshed = {
                    let mut l = Live::new(load_ready(g));
                    l.refresh(g, &[0, 1, 2, 3]);
                    [0, 1].map(|i| to(l.val[i]))
                };
                assert_eq!(refreshed.map(Some), [0, 1].map(|i: usize| out[i].map(|e| e.0)), "read again, the same");
                (out[0].unwrap(), out[1].unwrap())
            };
            assert_eq!(shown(&g), ((578, 1, 1), (578, 0, 0)), "the line's own number");
            // A reply that is better than the line said counts at once.
            let mut c = g.core(PosId(2));
            c.eval_cp = to(500);
            g.put_core(PosId(2), c).unwrap();
            assert_eq!(shown(&g), ((500, 1, 2), (500, 2, 1)));
            // With its own search: 0.01 behind the last line of that.
            c.eval_cp = to(700);
            g.put_core(PosId(2), c).unwrap();
            g.put_ext(PosId(1), Ext { showcase_word: derived::bound_word(Some(to(620).into())), ..Ext::default() }).unwrap();
            assert_eq!(shown(&g).1.0, 621);
        }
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

    /// Two trees that read the positions of one batch again may read different
    /// ones, and see a later batch in some: no change was missed.
    #[test]
    fn two_trees_are_compared_on_the_same_positions() {
        use av2_model::record::{Closure, F_EXPANDED, Proof};
        use av2_model::{Core, Edge, Fingerprint, GraphWrite, Move, Status};
        let mut g = av2_store::mem::MemGraph::new();
        // 0 leads to 1 (expanded) and 2; 3 leads to 4.
        for (id, eval_cp) in [10, 20, 324, 40, 50].into_iter().enumerate() {
            g.create(Fingerprint([id as u8; 12]), None, Core { eval_cp, ..Core::default() }).unwrap();
        }
        for (p, children) in [(0, vec![1, 2]), (1, vec![2]), (3, vec![4])] {
            let mut c = g.core(PosId(p));
            c.set_flag(F_EXPANDED, true);
            g.put_core(PosId(p), c).unwrap();
            let es: Vec<Edge> = children.iter().map(|&c| Edge { child: PosId(c), mv: Move(c as u16) }).collect();
            g.set_children(PosId(p), &es).unwrap();
        }
        let search = |g: &mut av2_store::mem::MemGraph, id: u64, eval_cp: i16| {
            let c = Core { eval_cp, ..g.core(PosId(id)) };
            g.put_core(PosId(id), c).unwrap();
        };
        let mut live = Live::new(load_ready(&g));
        let mut c = g.core(PosId(1));
        c.set_status(Status::BlackWin, Closure::Minimax, Proof::None);
        g.put_core(PosId(1), c).unwrap();
        live.refresh(&g, &[1]);
        let mut new = Live::new(load_ready(&g));
        assert_eq!(live.apart(&new)[1..], [0, 0, 0]);
        // A later batch, seen while both read position 1 again.
        search(&mut g, 2, 328);
        live.refresh(&g, &[1]);
        new.refresh(&g, &[1]);
        assert_eq!(live.apart(&new)[1..], [0, 1, 0], "only the newer one read 0 again");
        let ids = around(&g, [1]);
        assert_eq!(ids, [0, 1]);
        assert_eq!(live.stale(&g, &ids), [0]);
        live.refresh(&g, &ids);
        new.refresh(&g, &ids);
        assert_eq!((live.apart(&new)[1..].to_vec(), live.stale(&g, &ids)), (vec![0, 0, 0], vec![]));
        // A change that one of them really missed still shows.
        search(&mut g, 4, 60);
        let new = Live::new(load_ready(&g));
        live.refresh(&g, &around(&g, [1]));
        assert_eq!(live.apart(&new)[1..], [0, 1, 0]);
        assert_eq!(live.stale(&g, &[0, 1, 3]), [3]);
    }

    /// Small random graphs full of cycles: after every batch (searches, first
    /// searches, new positions and moves, claims, proofs) the values are those
    /// of a tree read from nothing.
    #[test]
    fn one_batch_at_a_time_gives_the_whole_calculation() {
        use av2_model::record::{Closure, F_BLACK_TO_MOVE, F_EXPANDED, Proof, derived};
        use av2_model::{Core, Edge, Ext, Fingerprint, GraphWrite, Move, Status};
        let (mut cyclic, mut negative, mut grown, mut proven, mut followed) = (0, 0, 0, 0, 0);
        for seed in 1..=1_200u64 {
            let mut d = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut g = av2_store::mem::MemGraph::new();
            g.set_claims_on_edges(true).unwrap();
            let number = |d: &mut Dice| [NONE, -500, -200, -1, 0, 1, 200, 500, 700, 900][d.below(10)];
            let create = |g: &mut av2_store::mem::MemGraph, d: &mut Dice| {
                let mut fp = [0u8; 12];
                fp[..8].copy_from_slice(&g.len().to_le_bytes());
                let mut c = Core { eval_cp: number(d), ..Core::default() };
                c.set_flag(F_BLACK_TO_MOVE, d.below(2) == 0);
                g.create(Fingerprint(fp), None, c).unwrap().0
            };
            for _ in 0..4 {
                create(&mut g, &mut d);
            }
            let mut live = Live::new(load_ready(&g));
            let mut file: HashMap<u64, Entry> = HashMap::new();
            live.place_all(&g, |id, e| {
                e.map(|e| file.insert(id, e));
            });
            for step in 0..60 {
                let mut ids = Vec::new();
                for _ in 0..1 + d.below(3) {
                    let id = d.below(g.len() as usize) as u64;
                    let mut c = g.core(PosId(id));
                    ids.push(id);
                    match d.below(10) {
                        // New moves, to positions old and new.
                        0..=3 => {
                            let mut es = Vec::new();
                            g.children(PosId(id), &mut es);
                            for _ in 0..1 + d.below(3) {
                                let child =
                                    if g.len() > 5 && d.below(3) > 0 { d.below(g.len() as usize) as u64 } else { create(&mut g, &mut d) };
                                if child + 8 > g.len() {
                                    ids.push(child);
                                }
                                es.push(Edge { child: PosId(child), mv: Move(es.len() as u16 + 1) });
                            }
                            c.set_flag(F_EXPANDED, true);
                            g.put_core(PosId(id), c).unwrap();
                            g.set_children(PosId(id), &es).unwrap();
                        }
                        // Its own search, with its last line and claims.
                        4..=7 => {
                            c.eval_cp = number(&mut d);
                            g.put_core(PosId(id), c).unwrap();
                            let last = if c.eval_cp == NONE {
                                0
                            } else if c.black_to_move() {
                                c.eval_cp + 50
                            } else {
                                c.eval_cp - 50
                            };
                            g.put_ext(PosId(id), Ext { showcase_word: derived::bound_word(Some(last.into())), ..Ext::default() }).unwrap();
                            let mut es = Vec::new();
                            g.children(PosId(id), &mut es);
                            if !es.is_empty() {
                                let x = number(&mut d);
                                if x != NONE {
                                    let mv = es[d.below(es.len())].mv;
                                    g.put_claim(PosId(id), mv, x).unwrap();
                                }
                            }
                        }
                        8 => {
                            let s = [Status::WhiteWin, Status::BlackWin, Status::Draw][d.below(3)];
                            c.set_status(s, Closure::Minimax, Proof::None);
                            g.put_core(PosId(id), c).unwrap();
                            proven += 1;
                        }
                        // Written, but the same.
                        _ => {}
                    }
                }
                let before = live.t.nodes.len();
                live.refresh(&g, &ids);
                grown += usize::from(live.t.nodes.len() > before);
                let fresh = Live::new(load_ready(&g));
                assert_eq!(live.check(), 0, "seed {seed} step {step}");
                assert_eq!(live.apart(&fresh)[1..], [0, 0, 0], "seed {seed} step {step}");
                assert_eq!(fresh.apart(&live)[1..], [0, 0, 0], "seed {seed} step {step}");
                live.place(&g, |id, e| {
                    match e {
                        Some(e) => file.insert(id, e),
                        None => file.remove(&id),
                    };
                });
                assert_eq!(live.wrong_in(|id| file.get(&id).copied()), 0, "seed {seed} step {step}");
                // The move of an entry leads to a number worth the eval.
                for (&id, e) in file.iter().filter(|x| !x.1.mv.is_none() && g.core(PosId(*x.0)).is_open()) {
                    let mut es = Vec::new();
                    g.children(PosId(id), &mut es);
                    let to = es.iter().find(|x| x.mv == e.mv).unwrap();
                    let claim = g.claim(PosId(id), e.mv).unwrap_or(NONE);
                    let worth = match own_of(&g.core(to.child)) {
                        _ if file.contains_key(&to.child.0) && g.core(to.child).is_open() => file[&to.child.0].eval,
                        own => number_of(&g, to, own, claim),
                    };
                    assert_eq!(worth, e.eval, "seed {seed} step {step} position {id}");
                    followed += 1;
                }
                // From nothing, following the moves ends at a search in as
                // many plies as it says.
                let (mut again, mut all) = (Live::new(load_ready(&g)), HashMap::new());
                again.place_all(&g, |id, e| {
                    e.map(|e| all.insert(id, e));
                });
                for (&id, e) in all.iter().filter(|x| x.1.plies < ENDLESS) {
                    let (mut at, mut left) = (id, e.plies);
                    while let Some(x) = all.get(&at).filter(|x| !x.mv.is_none()) {
                        assert_eq!(x.plies, left, "seed {seed} step {step} position {id}");
                        let mut es = Vec::new();
                        g.children(PosId(at), &mut es);
                        at = es.iter().find(|y| y.mv == x.mv).unwrap().child.0;
                        left -= 1;
                    }
                    assert_eq!(left, 0, "seed {seed} step {step} position {id}");
                }
                for i in 0..live.t.nodes.len() {
                    for e in live.t.edges_of(i) {
                        let (p, c) = (live.comp[i], live.comp[e.0 as usize]);
                        assert!(p == c || live.ord[p as usize] > live.ord[c as usize], "children first");
                    }
                }
                cyclic += usize::from(live.solved > 0);
                negative += usize::from(live.val.iter().any(|&x| x != NONE && x < 0));
            }
        }
        assert!(
            cyclic > 5_000 && negative > 5_000 && grown > 5_000 && proven > 1_000 && followed > 50_000,
            "{cyclic} {negative} {grown} {proven} {followed}"
        );
    }
}
