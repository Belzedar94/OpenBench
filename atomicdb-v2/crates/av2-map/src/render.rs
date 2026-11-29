//! `render_map`: a bounded hierarchical document from one flat snapshot
//! (the body of `api/map/v1`).  Pure function of the snapshot, the query,
//! the opening catalogue and the hidden names.

use crate::snapshot::{
    ABSENT, M_ACTIVE, M_ANDOR, M_BLACK_WIN, M_CLOSED, M_CLOSURE_NONE, M_DISPUTED, M_DRAW, M_ENGINE, M_FRONTIER, M_HISTORICAL, M_MATE_PV,
    M_MINIMAX, M_NODES, M_POSITIONS, M_PROOF_NONE, M_QUEUED, M_STATUS_UNKNOWN, M_TB, M_TERMINAL, M_TRANSPOSITIONS, M_UNKNOWN, M_WHITE_WIN,
    Metrics, Node, Snapshot, SnapshotError, key_hex,
};
use av2_model::{Closure, Proof};
use av2_view::json::Json;
use av2_view::openings::{Catalog, OpeningNames};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::path::Path;

pub const API_SCHEMA: &str = "atomicdb.map.v1";
pub const DEFAULT_MARKS: usize = 500;
pub const MAX_MARKS: usize = 600;
pub const DEFAULT_DEPTH: u32 = 16;
pub const MAX_DEPTH: u32 = 32;
pub const MAX_WORK_ITEMS: usize = 16;

/// The three layouts (`WEIGHTS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Weight {
    Frontier,
    Explored,
    Compute,
}

impl Weight {
    pub fn parse(s: &str) -> Option<Weight> {
        Some(match s {
            "frontier" => Weight::Frontier,
            "explored" => Weight::Explored,
            "compute" => Weight::Compute,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Weight::Frontier => "frontier",
            Weight::Explored => "explored",
            Weight::Compute => "compute",
        }
    }
    /// `_weight(node, weight)`.
    pub fn of(self, node: &Node) -> u64 {
        match self {
            Weight::Frontier => node.m.get(M_FRONTIER),
            Weight::Explored => node.m.get(M_POSITIONS),
            Weight::Compute => node.m.get(M_NODES),
        }
    }
}

/// The opening names the map reads: the audited catalogue by exact key
/// (`openings.lookup_key`), with an approver's hides reading as unnamed
/// (community names are not the map's), and the catalogue's identity.
pub struct MapOpenings<'a> {
    pub names: &'a dyn OpeningNames,
    pub catalog_sha256: &'a str,
}

impl MapOpenings<'_> {
    fn lookup(&self, key: &str) -> Option<&str> {
        if self.names.hidden(key) { None } else { self.names.catalog_name(key) }
    }
}

/// The committed catalogue (`atomicdb/data/atomic_openings_v1.json`) and its
/// `catalog_sha256`, for [`MapOpenings`].
pub struct MapCatalog {
    pub catalog: Catalog,
    pub sha256: String,
}

impl MapCatalog {
    pub fn load(path: &Path) -> Result<MapCatalog, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        MapCatalog::parse(&text)
    }
    pub fn parse(text: &str) -> Result<MapCatalog, String> {
        let catalog = Catalog::parse(text)?;
        let doc = av2_view::json::parse(text)?;
        let sha256 = doc.get("catalog_sha256").and_then(Json::as_str).ok_or("catalogue: no catalog_sha256")?.to_string();
        Ok(MapCatalog { catalog, sha256 })
    }
    pub fn openings(&self) -> MapOpenings<'_> {
        MapOpenings { names: &self.catalog, catalog_sha256: &self.sha256 }
    }
}

/// `(name, exact, matched_ply)` of `compact_opening`.
#[derive(Clone, Debug)]
struct Opening {
    name: String,
    exact: bool,
    matched_ply: u32,
}

impl Opening {
    fn json(&self) -> Json {
        Json::Obj(vec![
            ("name".into(), Json::str(self.name.clone())),
            ("exact".into(), Json::Bool(self.exact)),
            ("matched_ply".into(), Json::Int(self.matched_ply as i64)),
        ])
    }
}

fn int(v: u64) -> Json {
    if v <= i64::MAX as u64 { Json::Int(v as i64) } else { Json::Num(v.to_string()) }
}

/// `_expanded_metrics`.
fn expanded_metrics(m: &Metrics) -> Json {
    let g = |i| int(m.get(i));
    Json::Obj(vec![
        ("positions".into(), g(M_POSITIONS)),
        ("closed".into(), g(M_CLOSED)),
        ("unknown".into(), g(M_UNKNOWN)),
        ("frontier".into(), g(M_FRONTIER)),
        ("historical".into(), g(M_HISTORICAL)),
        ("nodes".into(), g(M_NODES)),
        ("seconds".into(), if m.seconds_int { int(m.seconds as u64) } else { Json::Float(m.seconds) }),
        ("active_tasks".into(), g(M_ACTIVE)),
        ("queued_tasks".into(), g(M_QUEUED)),
        ("transpositions".into(), g(M_TRANSPOSITIONS)),
        (
            "status".into(),
            Json::Obj(vec![
                ("WHITE_WIN".into(), g(M_WHITE_WIN)),
                ("BLACK_WIN".into(), g(M_BLACK_WIN)),
                ("DRAW".into(), g(M_DRAW)),
                ("UNKNOWN".into(), g(M_STATUS_UNKNOWN)),
            ]),
        ),
        (
            "closure".into(),
            Json::Obj(vec![
                ("TB".into(), g(M_TB)),
                ("MATE_PV".into(), g(M_MATE_PV)),
                ("MINIMAX".into(), g(M_MINIMAX)),
                ("TERMINAL".into(), g(M_TERMINAL)),
                ("SOLVE".into(), int(m.solve())),
                ("NONE".into(), g(M_CLOSURE_NONE)),
            ]),
        ),
        (
            "proof".into(),
            Json::Obj(vec![
                ("ANDOR".into(), g(M_ANDOR)),
                ("ENGINE".into(), g(M_ENGINE)),
                ("DISPUTED".into(), g(M_DISPUTED)),
                ("NONE".into(), g(M_PROOF_NONE)),
            ]),
        ),
    ])
}

fn opt(s: Option<&str>) -> Json {
    s.map(Json::str).unwrap_or(Json::Null)
}

fn move_json(node: &Node) -> Json {
    if node.parent.is_none() {
        return Json::Null;
    }
    Json::Obj(vec![("uci".into(), opt(node.mv.as_deref())), ("san".into(), opt(node.san.as_deref()))])
}

/// `_san_token`: `N. SAN` on White's moves (odd depth), bare SAN on Black's.
fn san_token(node: &Node) -> String {
    let san = node.san.as_deref().unwrap_or("None");
    if node.depth % 2 == 1 { format!("{}. {}", node.depth.div_ceil(2), san) } else { san.to_string() }
}

struct Renderer<'a> {
    s: &'a Snapshot,
    weight: Weight,
    openings: &'a MapOpenings<'a>,
    hex: HashMap<u32, String>,
}

impl<'a> Renderer<'a> {
    fn node(&self, i: u32) -> Result<&'a Node, SnapshotError> {
        if i == ABSENT {
            return Err(SnapshotError("node outside the snapshot".into()));
        }
        Ok(self.s.node(i))
    }

    fn hex(&mut self, i: u32) -> String {
        let s = self.s;
        self.hex.entry(i).or_insert_with(|| key_hex(&s.node(i).key)).clone()
    }

    fn lookup(&mut self, i: u32) -> Option<String> {
        let k = self.hex(i);
        self.openings.lookup(&k).map(str::to_string)
    }

    /// `_lineage_to_start`: display-tree keys from startpos's first child
    /// through `i`.
    fn lineage(&self, i: u32) -> Result<Vec<u32>, SnapshotError> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut current = Some(i);
        while let Some(c) = current {
            if !seen.insert(c) {
                return Err(SnapshotError("cycle in display parent lineage".into()));
            }
            let node = self.node(c)?;
            if node.parent.is_some() {
                out.push(c);
            }
            current = node.parent;
        }
        out.reverse();
        Ok(out)
    }

    /// `_materialise_line`.
    fn line(&self, lineage: &[u32]) -> (String, Vec<String>) {
        let tokens: Vec<String> = lineage.iter().map(|&k| san_token(self.s.node(k))).collect();
        let ucis = lineage.iter().map(|&k| self.s.node(k).mv.as_deref().unwrap_or("").to_string()).collect();
        (tokens.join(" "), ucis)
    }

    fn compact_summary(&mut self, i: u32, opening: Option<&Opening>) -> Json {
        let node = self.s.node(i);
        let active = node.m.get(M_ACTIVE);
        let queued = node.m.get(M_QUEUED);
        let (own_active, own_queued) = (node.wa, node.wq);
        let state = |a: u64, q: u64| {
            if a > 0 {
                "active"
            } else if q > 0 {
                "queued"
            } else {
                "idle"
            }
        };
        let mut pairs = vec![
            ("key".into(), Json::str(self.hex(i))),
            ("fen".into(), Json::str(&*node.fen)),
            ("status".into(), Json::str(node.status.v1())),
            ("closure".into(), if node.closure == Closure::None { Json::Null } else { Json::str(node.closure.v1()) }),
            ("proof".into(), if node.proof == Proof::None { Json::Null } else { Json::str(node.proof.v1()) }),
            ("eval_cp".into(), Json::opt_int(node.eval)),
            ("depth".into(), Json::Int(node.depth as i64)),
            ("move".into(), move_json(node)),
            ("metrics".into(), expanded_metrics(&node.m)),
            (
                "work".into(),
                Json::Obj(vec![
                    ("state".into(), Json::str(state(active, queued))),
                    ("active".into(), int(active)),
                    ("queued".into(), int(queued)),
                    ("own_active".into(), int(own_active)),
                    ("own_queued".into(), int(own_queued)),
                    ("exact_state".into(), Json::str(state(own_active, own_queued))),
                    ("subtree_active".into(), int(active)),
                    ("subtree_queued".into(), int(queued)),
                    ("descendant_active".into(), int(active.saturating_sub(own_active))),
                    ("descendant_queued".into(), int(queued.saturating_sub(own_queued))),
                ]),
            ),
            (
                "transpositions".into(),
                Json::Obj(vec![("incoming".into(), int(node.incoming)), ("alternate_parents".into(), int(node.alternate))]),
            ),
            ("weight".into(), int(self.weight.of(node))),
            ("zoomable".into(), Json::Bool(!node.children.is_empty())),
        ];
        if let Some(o) = opening {
            pairs.push(("opening".into(), o.json()));
        }
        Json::Obj(pairs)
    }

    /// `opening_for_lineage`.
    fn opening_for_lineage(&mut self, lineage: &[u32]) -> Option<Opening> {
        let mut current = None;
        let last = lineage.last().copied();
        for &k in lineage {
            if let Some(name) = self.lookup(k) {
                current = Some(Opening { name, exact: Some(k) == last, matched_ply: self.s.node(k).depth });
            }
        }
        current
    }

    fn render_node(
        &mut self,
        i: u32,
        line_san: &str,
        line_uci: &[String],
        ancestor: Option<&Opening>,
        visible: &HashMap<u32, Vec<u32>>,
    ) -> Result<Json, SnapshotError> {
        let node = self.node(i)?;
        let shown: &[u32] = visible.get(&i).map(Vec::as_slice).unwrap_or(&[]);
        let current = match self.lookup(i) {
            Some(name) => Some(Opening { name, exact: true, matched_ply: node.depth }),
            None => ancestor.map(|o| Opening { name: o.name.clone(), exact: false, matched_ply: o.matched_ply }),
        };
        let mut children = Vec::with_capacity(shown.len());
        for &c in shown {
            let child = self.node(c)?;
            let token = san_token(child);
            let child_san = if line_san.is_empty() { token } else { format!("{line_san} {token}") };
            let mut child_uci = line_uci.to_vec();
            child_uci.push(child.mv.as_deref().unwrap_or("").to_string());
            children.push(self.render_node(c, &child_san, &child_uci, current.as_ref(), visible)?);
        }
        let Json::Obj(mut pairs) = self.compact_summary(i, current.as_ref()) else { unreachable!() };
        pairs.extend([
            ("best_move".into(), opt(node.best_move.as_deref())),
            ("depth_invested".into(), Json::Int(node.depth_invested)),
            ("visits".into(), Json::Int(node.visits)),
            ("expanded".into(), Json::Bool(node.expanded)),
            ("line_san".into(), Json::str(line_san)),
            ("line_uci".into(), Json::Arr(line_uci.iter().map(Json::str).collect())),
            ("truncated".into(), Json::Bool(shown.len() < node.children.len())),
            ("hidden_children".into(), Json::Int((node.children.len() - shown.len()) as i64)),
            ("children".into(), Json::Arr(children)),
        ]);
        Ok(Json::Obj(pairs))
    }
}

/// A zoomable node waiting for its children: heaviest first, then shallower,
/// then key ((-weight, depth, key) of v1's heap), and its index.
type Candidate = (Reverse<u64>, u32, [u8; 32], u32);

/// `_select_visible`: best-first by weight from `root`, a popped parent's
/// children by `(-weight, uci, key)`, until `limit` marks.
fn select_visible(
    s: &Snapshot,
    root: u32,
    weight: Weight,
    limit: usize,
    relative_depth: u32,
) -> Result<(usize, HashMap<u32, Vec<u32>>), SnapshotError> {
    let mut selected = 1usize;
    let mut visible: HashMap<u32, Vec<u32>> = HashMap::new();
    let root_depth = s.node(root).depth;
    let mut candidates: BinaryHeap<Reverse<Candidate>> = BinaryHeap::new();
    let push = |candidates: &mut BinaryHeap<_>, i: u32| {
        let node = s.node(i);
        if !node.children.is_empty() && node.depth - root_depth < relative_depth {
            candidates.push(Reverse((Reverse(weight.of(node)), node.depth, node.key, i)));
        }
    };
    push(&mut candidates, root);
    while selected < limit {
        let Some(Reverse((_, _, _, parent))) = candidates.pop() else { break };
        let remaining = limit - selected;
        let kids = &s.node(parent).children;
        if kids.contains(&ABSENT) {
            return Err(SnapshotError("node outside the snapshot".into()));
        }
        let mut ordered: Vec<u32> = kids.clone();
        ordered.sort_by(|a, b| {
            let (na, nb) = (s.node(*a), s.node(*b));
            (Reverse(weight.of(na)), na.mv.as_deref().unwrap_or(""), na.key).cmp(&(
                Reverse(weight.of(nb)),
                nb.mv.as_deref().unwrap_or(""),
                nb.key,
            ))
        });
        ordered.truncate(remaining);
        for &c in &ordered {
            selected += 1;
            push(&mut candidates, c);
        }
        visible.insert(parent, ordered);
    }
    Ok((selected, visible))
}

/// `render_map(snapshot, root_key, weight, limit, relative_depth, hidden)`
/// (hides come in through `openings`).
pub fn render_map(
    s: &Snapshot,
    root: u32,
    weight: Weight,
    limit: usize,
    relative_depth: u32,
    openings: &MapOpenings<'_>,
) -> Result<Json, SnapshotError> {
    let mut r = Renderer { s, weight, openings, hex: HashMap::new() };
    let (marks, visible) = select_visible(s, root, weight, limit, relative_depth)?;
    let root_lineage = r.lineage(root)?;
    let (root_line_san, root_line_uci) = r.line(&root_lineage);
    let start = s.meta.start;
    let mut lineage_keys = vec![start];
    lineage_keys.extend(&root_lineage);

    let root_opening = r.opening_for_lineage(&lineage_keys);
    let work: Vec<u32> = match &s.meta.work {
        Some(w) => w.clone(),
        None => (0..s.nodes.len() as u32).filter(|&i| s.node(i).wa > 0 || s.node(i).wq > 0).collect(),
    };
    if work.contains(&ABSENT) {
        return Err(SnapshotError("node outside the snapshot".into()));
    }
    let mut ordered_work = work.clone();
    ordered_work.sort_by_key(|&i| {
        let n = s.node(i);
        (Reverse(n.wa > 0), Reverse(n.wa), Reverse(n.wq), n.depth, n.key)
    });
    ordered_work.truncate(MAX_WORK_ITEMS);
    let mut work_items = Vec::new();
    for &k in &ordered_work {
        let lineage = r.lineage(k)?;
        let (line_san, line_uci) = r.line(&lineage);
        let mut keys = vec![start];
        keys.extend(&lineage);
        let opening = r.opening_for_lineage(&keys);
        let Json::Obj(mut pairs) = r.compact_summary(k, opening.as_ref()) else { unreachable!() };
        pairs.push(("line_san".into(), Json::str(line_san)));
        pairs.push(("line_uci".into(), Json::Arr(line_uci.into_iter().map(Json::Str).collect())));
        work_items.push(Json::Obj(pairs));
    }

    let mut lineage_positions = Vec::with_capacity(lineage_keys.len());
    for &k in &lineage_keys {
        let node = r.node(k)?;
        lineage_positions.push(Json::Obj(vec![
            ("key".into(), Json::str(r.hex(k))),
            ("depth".into(), Json::Int(node.depth as i64)),
            ("move".into(), move_json(node)),
        ]));
    }
    let mut first_moves = Vec::new();
    for &k in &r.node(start)?.children.clone() {
        r.node(k)?;
        let opening = r.lookup(k).map(|name| Opening { name, exact: true, matched_ply: s.node(k).depth });
        first_moves.push(r.compact_summary(k, opening.as_ref()));
    }
    let root_json = r.render_node(root, &root_line_san, &root_line_uci, root_opening.as_ref(), &visible)?;
    let meta = &s.meta;
    let m = |name: &str| meta.get(name).cloned().unwrap_or(Json::Null);
    let snapshot = Json::Obj(vec![
        ("id".into(), Json::str(s.id())),
        ("generated_at".into(), m("generated_at")),
        ("root_key".into(), m("root_key")),
        ("start_key".into(), m("start_key")),
        ("positions".into(), m("positions")),
        ("edges".into(), m("edges")),
        ("max_depth".into(), m("max_depth")),
        ("opening_catalog_sha256".into(), Json::str(openings.catalog_sha256)),
    ]);
    let semantics = Json::Obj(vec![
        ("tier".into(), Json::str("practical-tier-1")),
        ("pov".into(), Json::str("white")),
        ("weight".into(), Json::str(weight.name())),
        (
            "display_tree".into(),
            Json::str("minimum startpos depth; one stable minimum-depth parent; otherwise lowest mover regret, UCI, then parent key"),
        ),
        (
            "frontier".into(),
            Json::str("startpos-reachable UNKNOWN positions whose scheduler priority is above the historical tombstone boundary"),
        ),
        ("status".into(), Json::str("exact practical closure; never inferred from eval")),
        ("eval".into(), Json::str("heuristic White-POV centipawns; never proof-closing")),
        ("transpositions".into(), Json::str("alternate reachable incoming edges not used as display parent")),
        (
            "opening".into(),
            Json::str("last exact position-key match on the startpos lineage; unnamed continuations retain that label until replaced"),
        ),
        (
            "work".into(),
            Json::str(
                "state/active/queued are subtree-compatible v1 fields; exact_state and own_* describe this exact position; descendant_* exclude this exact position",
            ),
        ),
    ]);
    let root_hex = r.hex(root);
    let start_hex = r.hex(start);
    Ok(Json::Obj(vec![
        ("schema".into(), Json::str(API_SCHEMA)),
        ("snapshot".into(), snapshot),
        ("semantics".into(), semantics),
        (
            "request".into(),
            Json::Obj(vec![
                ("root".into(), Json::str(root_hex.clone())),
                ("weight".into(), Json::str(weight.name())),
                ("limit".into(), Json::Int(limit as i64)),
                ("depth".into(), Json::Int(relative_depth as i64)),
            ]),
        ),
        ("marks".into(), Json::Int(marks as i64)),
        ("zoomable".into(), Json::Bool(!s.node(root).children.is_empty())),
        ("work_items".into(), Json::Arr(work_items)),
        ("work_items_total".into(), Json::Int(work.len() as i64)),
        ("work_items_truncated".into(), Json::Bool(work.len() > MAX_WORK_ITEMS)),
        (
            "lineage".into(),
            Json::Obj(vec![
                ("start_key".into(), Json::str(start_hex)),
                ("root_key".into(), Json::str(root_hex)),
                ("line_san".into(), Json::str(root_line_san)),
                ("line_uci".into(), Json::Arr(root_line_uci.into_iter().map(Json::Str).collect())),
                ("positions".into(), Json::Arr(lineage_positions)),
            ]),
        ),
        ("first_moves".into(), Json::Arr(first_moves)),
        ("root".into(), root_json),
    ]))
}
