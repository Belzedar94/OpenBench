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

use av2_model::key::Key;
use av2_model::{Edge, GraphRead, Move, PosId, Status};
use std::collections::{BTreeMap, HashMap, HashSet};

/// `views.LINEAGE_SEARCH_MAX_PLIES` and the other ceilings of the walk.
pub const LINEAGE_SEARCH_MAX_PLIES: usize = 96;
pub const LINEAGE_SEARCH_MAX_NODES: usize = 1024;
pub const LINEAGE_SEARCH_MAX_FRONTIER: usize = 64;
pub const LINEAGE_SEARCH_MAX_PARENTS_PER_CHILD: usize = 16;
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
    /// The walk hit its own ceilings without a real boundary ("deep line",
    /// never an orphan fragment).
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
                rows.truncate(LINEAGE_SEARCH_MAX_PARENTS_PER_CHILD);
                parents_by_child.insert(child, rows.into_iter().map(|r| (r.4, r.5)).collect());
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
                    if !is_start && (seen.len() >= LINEAGE_SEARCH_MAX_NODES || next.len() >= LINEAGE_SEARCH_MAX_FRONTIER) {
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
