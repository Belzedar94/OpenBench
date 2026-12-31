//! `views._walk_lines_to_root`: the canonical line of a position, the
//! breadcrumb every page prints and the line its opening is named from.
//!
//! A reverse breadth-first walk from the position over its parents, one ply
//! per layer, until the start position is reached or a ceiling is hit:
//! among transposed parents the start position comes first, then the open
//! ones, then by key and move; at a join point the first child (open ones
//! first, then by key) to claim a parent decides the path.  Bounded by v1's
//! ceilings (96 plies, 1,024 nodes, 64 per frontier, 16 parents per child).
//!
//! v1 serves this from a two-minute cache (`_lines_to_root`), so a line can
//! be up to that much older than the graph there; here it is computed fresh.
//!
//! The labels every list prints (contributor and account queues, notices,
//! milestones, campaigns, workers, name votes) come from the same walk:
//! [`format_san_line`] (`_format_san_line`), [`line_reading`] /
//! [`line_labels`] (`_line_readings_many`, `_line_labels`), [`san_line`]
//! (`_san_line`) and, for a request's declared route, [`route_reading`]
//! (`_walk_route_labels` over `_validated_play_route`).

use av2_model::key::Key;
use av2_model::{Edge, GraphRead, Move, PosId, Status};
use std::collections::{BTreeMap, HashMap, HashSet};

/// `views.LINEAGE_SEARCH_MAX_PLIES` and the other ceilings of the walk.
pub const LINEAGE_SEARCH_MAX_PLIES: usize = 96;
pub const LINEAGE_SEARCH_MAX_NODES: usize = 1024;
pub const LINEAGE_SEARCH_MAX_FRONTIER: usize = 64;
pub const LINEAGE_SEARCH_MAX_PARENTS_PER_CHILD: usize = 16;
pub const LINEAGE_SEARCH_MAX_EDGE_ROWS: usize = 4096;
/// Positions [`first_line`] looks at before it gives up.
const FIRST_LINE_MAX_NODES: usize = 2_000;

/// The ceilings of one walk (v1's module constants; tests lower them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_nodes: usize,
    pub max_frontier: usize,
    pub max_parents_per_child: usize,
    /// Edge rows read per ply over the whole frontier (the SQL `LIMIT`).
    pub max_edge_rows: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_nodes: LINEAGE_SEARCH_MAX_NODES,
            max_frontier: LINEAGE_SEARCH_MAX_FRONTIER,
            max_parents_per_child: LINEAGE_SEARCH_MAX_PARENTS_PER_CHILD,
            max_edge_rows: LINEAGE_SEARCH_MAX_EDGE_ROWS,
        }
    }
}
/// `_line_to_root`'s budget (the explorer's breadcrumb).
pub const EXPLORER_LINE_PLIES: usize = 64;

/// One position's canonical line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lineage {
    /// Where the line starts: the start position, or the deepest boundary
    /// the walk found.
    pub top: PosId,
    pub top_key: String,
    pub top_fen: String,
    /// The walk hit its own ceilings without a real boundary.
    pub capped: bool,
    /// `(move, position it leads to)` from `top` down to the position.
    pub steps: Vec<(Move, PosId)>,
    /// The key of each step's position, in the same order.
    pub keys: Vec<String>,
}

impl Lineage {
    /// The line starts at the start position.
    pub fn from_root(&self) -> bool {
        self.top_fen == av2_chess::start_fen()
    }

    /// `[top, *steps]` as keys: what `openings.match_line_keys` reads.
    pub fn line_keys(&self) -> Vec<&str> {
        std::iter::once(self.top_key.as_str()).chain(self.keys.iter().map(String::as_str)).collect()
    }

    /// The moves in UCI.
    pub fn ucis(&self) -> Vec<String> {
        self.steps.iter().map(|(m, _)| m.to_uci()).collect()
    }
}

struct Node {
    key: String,
    solved: bool,
}

/// `_walk_lines_to_root([id], max_plies)` for one position; `None` when the
/// position has no FEN (unknown).
pub fn line_to_root(g: &dyn GraphRead, id: PosId, max_plies: usize) -> Option<Lineage> {
    let l = line_to_root_with(g, id, max_plies, &Limits::default())?;
    Some(rooted(g, id, l))
}

/// `l`, or the [`first_line`] when the walk ended before the start position.
fn rooted(g: &dyn GraphRead, id: PosId, l: Lineage) -> Lineage {
    if l.from_root() { l } else { first_line(g, id, PLAY_ROUTE_MAX_PLIES).unwrap_or(l) }
}

/// The line that first led to the position: from each position to its oldest
/// parent, which most often is the one it was reached from.  Where that ends
/// before the start position (a position that was in the tree before its
/// parents), the climb goes back and takes the next parent.  For the deep
/// positions whose parents are too many for [`line_to_root`]'s ceilings (Max,
/// 27-Dec-2026: "deep line, ply 24" tells nothing).  `None` when no line of
/// `max_plies` is found within [`FIRST_LINE_MAX_NODES`] positions.
fn first_line(g: &dyn GraphRead, id: PosId, max_plies: usize) -> Option<Lineage> {
    let start_fen = av2_chess::start_fen();
    let key_of = |p: PosId| g.fen(p).map(|f| Key::of_canonical_fen(&f).to_hex());
    // The parents of `p`, the oldest last: the next one to try.
    let parents = |p: PosId| {
        let mut v = Vec::new();
        g.parents(p, &mut v);
        v.sort_unstable_by(|a, b| b.cmp(a));
        v.dedup();
        v
    };
    let mut ebuf: Vec<Edge> = Vec::new();
    let mut seen: HashSet<PosId> = HashSet::from([id]);
    // Each position of the climb, the parents it has left, and the move it
    // was reached from (none for `id`).
    let mut climb: Vec<(PosId, Vec<PosId>, Option<Move>)> = vec![(id, parents(id), None)];
    loop {
        let plies = climb.len() - 1;
        let (cur, left, _) = climb.last_mut()?;
        let cur = *cur;
        if g.fen(cur)? == start_fen {
            break;
        }
        match left.pop().filter(|_| plies < max_plies) {
            Some(p) if seen.contains(&p) => {}
            Some(p) => {
                if seen.len() >= FIRST_LINE_MAX_NODES {
                    return None;
                }
                seen.insert(p);
                ebuf.clear();
                g.children(p, &mut ebuf);
                if let Some(e) = ebuf.iter().find(|e| e.child == cur) {
                    climb.push((p, parents(p), Some(e.mv)));
                }
            }
            None if plies == 0 => return None,
            None => {
                climb.pop();
            }
        }
    }
    let top = climb.last()?.0;
    let steps: Vec<(Move, PosId)> = climb.windows(2).rev().filter_map(|w| Some((w[1].2?, w[0].0))).collect();
    let keys = steps.iter().map(|&(_, p)| key_of(p)).collect::<Option<Vec<_>>>()?;
    Some(Lineage { top, top_key: key_of(top)?, top_fen: start_fen, capped: false, steps, keys })
}

/// [`line_to_root`] under explicit ceilings.
pub fn line_to_root_with(g: &dyn GraphRead, id: PosId, max_plies: usize, lim: &Limits) -> Option<Lineage> {
    let start_fen = av2_chess::start_fen();
    let start_key = Key::of_canonical_fen(&start_fen).to_hex();
    let mut nodes: HashMap<PosId, Node> = HashMap::new();
    let node = |nodes: &mut HashMap<PosId, Node>, p: PosId| -> Option<()> {
        if let std::collections::hash_map::Entry::Vacant(e) = nodes.entry(p) {
            let fen = g.fen(p)?;
            e.insert(Node { key: Key::of_canonical_fen(&fen).to_hex(), solved: g.core(p).status() != Status::Unknown });
        }
        Some(())
    };
    node(&mut nodes, id)?;
    let key_of = |nodes: &HashMap<PosId, Node>, p: PosId| nodes[&p].key.clone();
    let mut frontier: Vec<PosId> = vec![id];
    let mut seen: HashSet<PosId> = HashSet::from([id]);
    let mut toward: HashMap<PosId, (PosId, Move)> = HashMap::new();
    let mut distance: HashMap<PosId, usize> = HashMap::from([(id, 0)]);
    let mut sources: Vec<(usize, String, PosId)> = Vec::new();
    let mut found_start = nodes[&id].key == start_key;
    let mut start_id: Option<PosId> = found_start.then_some(id);
    let mut pbuf: Vec<PosId> = Vec::new();
    let mut ebuf: Vec<Edge> = Vec::new();
    if !found_start {
        for _ in 0..max_plies.min(LINEAGE_SEARCH_MAX_PLIES) {
            if frontier.is_empty() {
                break;
            }
            // Every frontier child's parents, best first, at most 16.
            let mut parents_by_child: BTreeMap<PosId, Vec<(PosId, Move)>> = BTreeMap::new();
            for &child in &frontier {
                pbuf.clear();
                g.parents(child, &mut pbuf);
                let mut rows: Vec<(bool, bool, String, String, PosId, Move)> = Vec::new();
                let mut uniq: Vec<PosId> = pbuf.clone();
                uniq.sort();
                uniq.dedup();
                for &p in &uniq {
                    if node(&mut nodes, p).is_none() {
                        continue;
                    }
                    ebuf.clear();
                    g.children(p, &mut ebuf);
                    for e in ebuf.iter().filter(|e| e.child == child) {
                        let n = &nodes[&p];
                        rows.push((n.key != start_key, n.solved, n.key.clone(), e.mv.to_uci(), p, e.mv));
                    }
                }
                rows.sort_by(|a, b| (a.0, a.1, &a.2, &a.3).cmp(&(b.0, b.1, &b.2, &b.3)));
                rows.truncate(lim.max_parents_per_child);
                parents_by_child.insert(child, rows.into_iter().map(|r| (r.4, r.5)).collect());
            }
            // The SQL reads at most `max_edge_rows` rows per ply, ordered by
            // (rank, child, parent, move): every child gets its best parent
            // before any child gets a second one.
            let total: usize = parents_by_child.values().map(Vec::len).sum();
            if total > lim.max_edge_rows {
                let mut all: Vec<(usize, String, String, String, PosId, PosId, Move)> = Vec::new();
                for (&child, ps) in &parents_by_child {
                    for (rank, &(p, mv)) in ps.iter().enumerate() {
                        all.push((rank, nodes[&child].key.clone(), nodes[&p].key.clone(), mv.to_uci(), child, p, mv));
                    }
                }
                all.sort_by(|a, b| (a.0, &a.1, &a.2, &a.3).cmp(&(b.0, &b.1, &b.2, &b.3)));
                all.truncate(lim.max_edge_rows);
                parents_by_child.clear();
                for r in all {
                    parents_by_child.entry(r.4).or_default().push((r.5, r.6));
                }
            }
            let mut order = frontier.clone();
            order.sort_by(|a, b| (nodes[a].solved, &nodes[a].key).cmp(&(nodes[b].solved, &nodes[b].key)));
            let mut next: Vec<PosId> = Vec::new();
            for child in order {
                let parents = parents_by_child.get(&child).cloned().unwrap_or_default();
                if parents.is_empty() {
                    sources.push((distance[&child], key_of(&nodes, child), child));
                }
                for (p, mv) in parents {
                    if seen.contains(&p) {
                        continue;
                    }
                    let is_start = nodes[&p].key == start_key;
                    if !is_start && (seen.len() >= lim.max_nodes || next.len() >= lim.max_frontier) {
                        continue;
                    }
                    seen.insert(p);
                    distance.insert(p, distance[&child] + 1);
                    toward.insert(p, (child, mv));
                    next.push(p);
                    if is_start {
                        start_id = Some(p);
                    }
                }
            }
            frontier = next;
            if start_id.is_some() {
                found_start = true;
                break;
            }
        }
    }
    let mut capped = false;
    let mut top = if found_start {
        start_id.unwrap()
    } else if let Some(s) = sources.iter().min_by(|a, b| (std::cmp::Reverse(a.0), &a.1).cmp(&(std::cmp::Reverse(b.0), &b.1))) {
        s.2
    } else {
        capped = true;
        *seen
            .iter()
            .min_by(|a, b| (std::cmp::Reverse(distance[*a]), &nodes[*a].key).cmp(&(std::cmp::Reverse(distance[*b]), &nodes[*b].key)))
            .unwrap()
    };
    let mut steps: Vec<(Move, PosId)> = Vec::new();
    let mut cursor = top;
    while cursor != id {
        let Some(&(child, mv)) = toward.get(&cursor) else {
            steps.clear();
            top = id;
            break;
        };
        steps.push((mv, child));
        cursor = child;
    }
    let keys = steps.iter().map(|(_, p)| key_of(&nodes, *p)).collect();
    Some(Lineage { top_key: key_of(&nodes, top), top_fen: g.fen(top).unwrap_or_default(), top, capped, steps, keys })
}

// ------------------------------------------------------- best history

/// The per-ply cost of [`best_line_to_root`], in centipawns: among equally
/// accurate histories the shorter wins.
pub const HISTORY_PLY_COST: i64 = 10;
/// The cost of a move whose own value is unknown (an unsearched position).
pub const HISTORY_UNKNOWN_COST: i64 = 200;

/// A position's value from White's side, as the explorer headlines it
/// (`roots::value_of`: a proven win is ±10,000, a draw 0).
/// Read through the edge (`GraphRead::edge_core`), so an unsearched child
/// valued only by the claim on its incoming edge counts as the explorer
/// shows it.
fn white_value(g: &dyn GraphRead, parent: PosId, e: &Edge) -> Option<i64> {
    let c = g.edge_core(parent, e);
    crate::roots::value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from)).map(i64::from)
}

/// What playing the edge `e` out of `parent` cost the side that moved: the
/// best value among `parent`'s valued children minus this one's, from the
/// mover's side.
fn move_cost(g: &dyn GraphRead, parent: PosId, e: &Edge, best: &mut HashMap<PosId, Option<i64>>, ebuf: &mut Vec<Edge>) -> i64 {
    let sign = if g.core(parent).black_to_move() { -1 } else { 1 };
    let top = *best.entry(parent).or_insert_with(|| {
        ebuf.clear();
        g.children(parent, ebuf);
        ebuf.iter().filter_map(|c| white_value(g, parent, c)).map(|v| v * sign).max()
    });
    match (top, white_value(g, parent, e)) {
        (Some(t), Some(v)) => (t - v * sign).max(0),
        _ => HISTORY_UNKNOWN_COST,
    }
}

/// The explorer's history of a position (jean_heibig, 10-Dec-2026): the
/// line from the start position that loses the fewest centipawns, both
/// sides summed, plus [`HISTORY_PLY_COST`] a ply.  A backward Dijkstra over
/// the parents under the same ceilings as [`line_to_root`]; when it hits
/// one, or the start position is out of reach, the breadth-first line
/// stands, so the answer is never worse than before.
pub fn best_line_to_root(g: &dyn GraphRead, id: PosId, max_plies: usize) -> Option<Lineage> {
    let l = best_line_to_root_with(g, id, max_plies, &Limits::default())?;
    Some(rooted(g, id, l))
}

/// [`best_line_to_root`] under explicit ceilings.
pub fn best_line_to_root_with(g: &dyn GraphRead, id: PosId, max_plies: usize, lim: &Limits) -> Option<Lineage> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let fallback = || line_to_root_with(g, id, max_plies, lim);
    let start_key = Key::of_canonical_fen(&av2_chess::start_fen()).to_hex();
    let key_of = |p: PosId| g.fen(p).map(|f| Key::of_canonical_fen(&f).to_hex());
    let own_key = key_of(id)?;
    if own_key == start_key {
        return fallback();
    }
    let max_plies = max_plies.min(LINEAGE_SEARCH_MAX_PLIES);
    let mut keys: HashMap<PosId, String> = HashMap::from([(id, own_key)]);
    let mut cost: HashMap<PosId, i64> = HashMap::from([(id, 0)]);
    let mut toward: HashMap<PosId, (PosId, Move)> = HashMap::new();
    let mut done: HashSet<PosId> = HashSet::new();
    let mut best: HashMap<PosId, Option<i64>> = HashMap::new();
    let mut heap = BinaryHeap::from([Reverse((0i64, 0usize, keys[&id].clone(), id))]);
    let (mut pbuf, mut ebuf, mut cbuf) = (Vec::new(), Vec::new(), Vec::new());
    let mut start: Option<PosId> = None;
    while let Some(Reverse((c, n, k, u))) = heap.pop() {
        if !done.insert(u) {
            continue;
        }
        if k == start_key {
            start = Some(u);
            break;
        }
        if n >= max_plies {
            continue;
        }
        pbuf.clear();
        g.parents(u, &mut pbuf);
        pbuf.sort();
        pbuf.dedup();
        for &p in pbuf.iter().take(lim.max_parents_per_child.max(1) * 4) {
            if done.contains(&p) {
                continue;
            }
            if !keys.contains_key(&p) {
                if keys.len() >= lim.max_nodes {
                    return fallback();
                }
                let Some(pk) = key_of(p) else { continue };
                keys.insert(p, pk);
            }
            ebuf.clear();
            g.children(p, &mut ebuf);
            let Some(edge) = ebuf.iter().find(|e| e.child == u).cloned() else { continue };
            let mv = edge.mv;
            let nc = c + move_cost(g, p, &edge, &mut best, &mut cbuf) + HISTORY_PLY_COST;
            if cost.get(&p).is_none_or(|&old| nc < old) {
                cost.insert(p, nc);
                toward.insert(p, (u, mv));
                heap.push(Reverse((nc, n + 1, keys[&p].clone(), p)));
            }
        }
    }
    let Some(top) = start else { return fallback() };
    let mut steps: Vec<(Move, PosId)> = Vec::new();
    let mut cursor = top;
    while cursor != id {
        let &(child, mv) = toward.get(&cursor)?;
        steps.push((mv, child));
        cursor = child;
    }
    let step_keys = steps.iter().map(|(_, p)| keys[p].clone()).collect();
    Some(Lineage { top_key: keys[&top].clone(), top_fen: g.fen(top).unwrap_or_default(), top, capped: false, steps, keys: step_keys })
}

// ---------------------------------------------------------------- labels

/// `views.SAN_HEAD_PLIES`: a truncated breadcrumb keeps at most this many
/// plies of its head (the opening), and the ellipsis goes in the middle.
pub const SAN_HEAD_PLIES: usize = 6;
/// The full label's budget (`_format_san_line(..., max_plies=512,
/// keep_head=True)`).
pub const FULL_LINE_PLIES: usize = 512;
/// `_line_labels_many`'s default preview budget.
pub const PREVIEW_PLIES: usize = 10;
/// `views.PLAY_ROUTE_MAX_PLIES`, `PLAY_ROUTE_MAX_CHARS`: the most a `?play=`
/// link (and the API's `moves=`) carries.  v1 had 64; 150 since rhaxier,
/// 21-Dec-2026 ("75 moves is a reasonable cap"), for middlegame lines.
pub const PLAY_ROUTE_MAX_PLIES: usize = 150;
pub const PLAY_ROUTE_MAX_CHARS: usize = PLAY_ROUTE_MAX_PLIES * 6;

/// One ply of a breadcrumb (v1's `{'uci', 'san', 'key', 'white'}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub uci: String,
    pub san: String,
    pub key: String,
    /// White made this move.
    pub white: bool,
}

impl Lineage {
    /// The steps with their SAN (pyffish's, as `pf.get_san_moves` writes it
    /// from the top position) and who moved: v1's breadcrumb records.  A
    /// move SAN cannot name keeps its UCI.
    pub fn named_steps(&self, g: &dyn GraphRead) -> Vec<Step> {
        let mut white = self.top_fen.split_whitespace().nth(1) == Some("w");
        let mut fen = self.top_fen.clone();
        let mut out = Vec::with_capacity(self.steps.len());
        for ((mv, child), key) in self.steps.iter().zip(&self.keys) {
            let uci = mv.to_uci();
            let san = av2_chess::san_plus(&fen, &uci).unwrap_or_else(|_| uci.clone());
            out.push(Step { uci, san, key: key.clone(), white });
            white = !white;
            fen = g.fen(*child).unwrap_or_default();
        }
        out
    }
}

/// `views._format_san_line(top, line, max_plies, keep_head)`: the numbered
/// SAN breadcrumb from the start position, the ellipsis in the middle when
/// too long; of a line the walk could not root, `… tail` when it ran out of
/// budget (`capped`, or `LINEAGE_SEARCH_MAX_PLIES` plies), `… fragment` when
/// it ran out of ancestors.
pub fn format_san_line(from_start: bool, capped: bool, line: &[Step], max_plies: usize, keep_head: bool) -> String {
    if line.is_empty() {
        return if from_start { String::new() } else { "\u{2026}".into() };
    }
    if !from_start {
        if line.len() >= LINEAGE_SEARCH_MAX_PLIES || capped {
            let tail: Vec<&str> = line[line.len().saturating_sub(4)..].iter().map(|s| s.san.as_str()).collect();
            return format!("\u{2026} {}", tail.join(" "));
        }
        let all: Vec<&str> = line.iter().map(|s| s.san.as_str()).collect();
        return format!("\u{2026} {}", all.join(" "));
    }
    let mut parts: Vec<String> = Vec::with_capacity(line.len());
    let mut n = 1;
    for (i, st) in line.iter().enumerate() {
        if st.white {
            parts.push(format!("{n}. {}", st.san));
        } else {
            parts.push(if i == 0 { format!("{n}... {}", st.san) } else { st.san.clone() });
            n += 1;
        }
    }
    if parts.len() <= max_plies {
        return parts.join(" ");
    }
    if keep_head {
        return format!("{} \u{2026}", parts[..max_plies].join(" "));
    }
    let head = SAN_HEAD_PLIES.min(2.max(max_plies.saturating_sub(1) / 2));
    let tail = 1.max(max_plies as i64 - head as i64 - 1) as usize;
    format!("{} \u{2026} {}", parts[..head].join(" "), parts[parts.len() - tail..].join(" "))
}

/// A position's labels (v1 `_line_readings_many`): `preview` and `full`
/// from ONE walk, and the opening named from the same line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineReading {
    pub preview: String,
    pub full: String,
    /// `""` when the line crosses no named position (or no names given).
    pub opening: String,
    /// Who proposed it when it is a community name.
    pub named_by: Option<String>,
}

fn reading(
    from_start: bool,
    capped: bool,
    line: &[Step],
    keys: &[&str],
    preview_plies: usize,
    names: Option<&dyn crate::openings::OpeningNames>,
) -> LineReading {
    let (opening, named_by) = names.map(|n| crate::openings::opening_and_credit_for_keys(n, keys)).unwrap_or((String::new(), None));
    LineReading {
        preview: format_san_line(from_start, capped, line, preview_plies, false),
        full: format_san_line(from_start, capped, line, FULL_LINE_PLIES, true),
        opening,
        named_by,
    }
}

/// `views._line_readings_many([key], preview_plies, credit=True)` for one
/// position: its canonical line (96 plies) told three ways.  `None` when
/// the position has no FEN.  `names`: the opening catalogue and community
/// names (`None`: no opening, v1's `opening=False`).
pub fn line_reading(
    g: &dyn GraphRead,
    id: PosId,
    preview_plies: usize,
    names: Option<&dyn crate::openings::OpeningNames>,
) -> Option<LineReading> {
    let l = line_to_root(g, id, LINEAGE_SEARCH_MAX_PLIES)?;
    let steps = l.named_steps(g);
    Some(reading(l.from_root(), l.capped, &steps, &l.line_keys(), preview_plies, names))
}

/// `views._line_labels(key, preview_plies)`: `(preview, full)` of the
/// canonical line; `("", "")` for an unknown position.
pub fn line_labels(g: &dyn GraphRead, id: PosId, preview_plies: usize) -> (String, String) {
    line_reading(g, id, preview_plies, None).map(|r| (r.preview, r.full)).unwrap_or_default()
}

/// `views._san_line(key, max_plies, keep_head)`: one label of the canonical
/// line walked `max(64, max_plies)` plies.
pub fn san_line(g: &dyn GraphRead, id: PosId, max_plies: usize, keep_head: bool) -> String {
    let Some(l) = line_to_root(g, id, max_plies.max(EXPLORER_LINE_PLIES)) else { return String::new() };
    format_san_line(l.from_root(), l.capped, &l.named_steps(g), max_plies, keep_head)
}

/// `views._validated_play_route(route, target_key)` for a label: the route
/// (comma-separated UCI from the start position) replayed under the Atomic
/// rules, every prefix present in the tree, no position twice, ending on
/// `target_key`.  `None` wherever v1 raises `PlayRouteError` (or a subclass).
pub fn validated_route(g: &dyn GraphRead, raw: &str, target_key: &str) -> Option<(Vec<Step>, Vec<String>)> {
    if raw.len() > PLAY_ROUTE_MAX_CHARS {
        return None;
    }
    let ucis: Vec<String> = if raw.is_empty() { vec![] } else { raw.split(',').map(str::to_string).collect() };
    if ucis.len() > PLAY_ROUTE_MAX_PLIES || !ucis.iter().all(|u| is_play_uci(u)) {
        return None;
    }
    let mut fen = av2_chess::start_fen();
    let mut keys = vec![Key::of_canonical_fen(&av2_chess::canonical_fen(&fen)).to_hex()];
    let mut seen: HashSet<String> = keys.iter().cloned().collect();
    let mut white = true;
    let mut line = Vec::with_capacity(ucis.len());
    for uci in &ucis {
        if !av2_chess::legal_moves(&fen).ok()?.iter().any(|m| m == uci) {
            return None;
        }
        let san = av2_chess::san_plus(&fen, uci).ok()?;
        fen = av2_chess::apply_move(&fen, uci).ok()?;
        let key = av2_chess::key_of(&fen).to_hex();
        if !seen.insert(key.clone()) {
            return None; // PlayRouteLoop
        }
        keys.push(key.clone());
        line.push(Step { uci: uci.clone(), san, key, white });
        white = !white;
    }
    if keys.last().map(String::as_str) != Some(target_key) {
        return None;
    }
    let present = |k: &str| Key::from_hex(k).ok().and_then(|k| g.lookup(&k.fingerprint())).is_some();
    if !keys.iter().all(|k| present(k)) {
        return None;
    }
    Some((line, keys))
}

/// `views.PLAY_UCI_RE`: `^[a-h][1-8][a-h][1-8][qrbn]?$`.
fn is_play_uci(u: &str) -> bool {
    let b = u.as_bytes();
    (b.len() == 4 || b.len() == 5)
        && (b'a'..=b'h').contains(&b[0])
        && (b'1'..=b'8').contains(&b[1])
        && (b'a'..=b'h').contains(&b[2])
        && (b'1'..=b'8').contains(&b[3])
        && (b.len() == 4 || b"qrbn".contains(&b[4]))
}

/// `views._walk_route_labels(route, target_key, preview_plies)`: the labels
/// of a request's declared route, with the opening named from it
/// (`_opening_name_for_keys`: no credit); `None` when the route no longer
/// validates (callers then fall back to [`line_reading`]).
pub fn route_reading(
    g: &dyn GraphRead,
    route: &str,
    target_key: &str,
    preview_plies: usize,
    names: Option<&dyn crate::openings::OpeningNames>,
) -> Option<LineReading> {
    if route.is_empty() || target_key.is_empty() {
        return None;
    }
    let (line, keys) = validated_route(g, route, target_key)?;
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut r = reading(true, false, &line, &keys, preview_plies, names);
    r.named_by = None;
    Some(r)
}
