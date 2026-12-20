//! Building a snapshot: `conquest_map.bounded_database_rows` (the
//! budgeted best-first slice, here over the store's graph) and
//! `build_snapshot_data` (the cycle-safe display tree and its post-order
//! aggregates), line by line.
//!
//! Determinism: every order v1 uses is already a total order on content
//! (UCI text, then the 64-hex position key; the budget is a count of
//! positions, never a clock), so the port keeps v1's orders exactly and a
//! snapshot built here from the rows v1 reads has v1's identity.  Nothing
//! here writes.

use crate::snapshot::{
    ABSENT, Key32, M_ACTIVE, M_ANDOR, M_BLACK_WIN, M_CLOSED, M_CLOSURE_NONE, M_DISPUTED, M_DRAW, M_ENGINE, M_FRONTIER, M_HISTORICAL,
    M_MATE_PV, M_MINIMAX, M_NODES, M_POSITIONS, M_PROOF_NONE, M_QUEUED, M_SOLVE, M_STATUS_UNKNOWN, M_TB, M_TERMINAL, M_TRANSPOSITIONS,
    M_UNKNOWN, M_WHITE_WIN, Meta, Metrics, Node, SNAPSHOT_SCHEMA, Snapshot, SnapshotError, err, key_hex,
};
use av2_model::key::Key;
use av2_model::{Closure, Edge, GraphRead, PosId, Proof, Status};
use av2_view::json::Json;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

/// `ingest.DEAD / 2`: at or below it a position's scheduler priority is a
/// tombstone (historical, not frontier).  Local, like v1's.
pub const HISTORICAL_PRIORITY_CUTOFF: f64 = -500_000_000.0;
/// Budget of the published projection (`DEFAULT_MAX_POSITIONS`).
pub const DEFAULT_MAX_POSITIONS: u64 = 600_000;
/// Parents popped per round of the best-first read (`BUILD_PARENT_BATCH`).
pub const BUILD_PARENT_BATCH: usize = 500;

const MISSING_REGRET: i128 = 1_000_000_000_000_000_000_000_000_000_000; // 10**30
const EXACT_UTILITY: i128 = 1_000_000_000_000_000; // 10**15

/// One position as v1's build reads it (`_POSITION_FIELDS`).
#[derive(Clone, Debug, PartialEq)]
pub struct PositionRow {
    pub key: Key32,
    pub fen: String,
    pub eval_cp: Option<i64>,
    pub backed_eval: Option<i64>,
    pub status: Status,
    pub closure: Closure,
    pub proof: Proof,
    pub best_move: Option<String>,
    pub depth_invested: i64,
    pub nodes_invested: u64,
    pub time_invested: f64,
    pub visits: i64,
    pub priority: f64,
    pub expanded: bool,
}

impl PositionRow {
    /// A row with v1's defaults (`_normalise_position` of a bare dict).
    pub fn new(key: Key32, fen: &str) -> PositionRow {
        PositionRow {
            key,
            fen: fen.to_string(),
            eval_cp: None,
            backed_eval: None,
            status: Status::Unknown,
            closure: Closure::None,
            proof: Proof::None,
            best_move: None,
            depth_invested: 0,
            nodes_invested: 0,
            time_invested: 0.0,
            visits: 0,
            priority: 0.0,
            expanded: false,
        }
    }
}

/// One stored edge (`Edge.parent_id`, `child_id`, `move_uci`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeRow {
    pub parent: Key32,
    pub child: Key32,
    pub uci: String,
}

/// The open task states the snapshot counts (`AnalysisTask.state`); any
/// other state is ignored, as in v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Leased,
    Pending,
    Other,
}

/// `{'max_positions', 'parents_read', 'complete'}` of a bounded read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Projection {
    pub max_positions: u64,
    pub parents_read: u64,
    pub complete: bool,
}

/// The SAN of a display edge (`_san_for_edge`): `pyffish.get_san` with the
/// atomic check suffix (`av2_chess::san_plus`), the move's UCI when it raises.
pub fn san_for_edge(parent_fen: &str, uci: &str) -> String {
    av2_chess::san_plus(parent_fen, uci).unwrap_or_else(|_| uci.to_string())
}

/// `_validate_position`.
fn validate_position(p: &PositionRow) -> Result<(), SnapshotError> {
    if p.fen.is_empty() {
        return err("invalid database position FEN");
    }
    if p.depth_invested < 0 || p.visits < 0 {
        return err("invalid database counter");
    }
    if !p.time_invested.is_finite() || p.time_invested < 0.0 {
        return err("invalid database engine time");
    }
    if !p.priority.is_finite() {
        return err("invalid database priority");
    }
    Ok(())
}

/// `_position_utility`: exact statuses as +-10**15 / 0, else the RAW point
/// eval (never the backed value: the layout's regret keeps the raw eval).
pub fn position_utility(status: Status, eval_cp: Option<i64>) -> Option<i128> {
    match status {
        Status::WhiteWin => Some(EXACT_UTILITY),
        Status::BlackWin => Some(-EXACT_UTILITY),
        Status::Draw => Some(0),
        Status::Unknown => eval_cp.map(i128::from),
    }
}

fn utility(p: &PositionRow) -> Option<i128> {
    position_utility(p.status, p.eval_cp)
}

/// `ingest.known_eval_of`: proven status, else backed, else point eval.
pub fn known_eval_of(status: Status, backed: Option<i64>, eval: Option<i64>) -> Option<i64> {
    match status {
        Status::WhiteWin => Some(10_000),
        Status::BlackWin => Some(-10_000),
        Status::Draw => Some(0),
        Status::Unknown => backed.or(eval),
    }
}

fn white_to_move(fen: &str) -> bool {
    fen.split_whitespace().nth(1) == Some("w")
}

/// `_own_metrics`.
fn own_metrics(p: &PositionRow, active: u64, queued: u64, alternate: u64) -> Metrics {
    let mut m = Metrics::default();
    let historical = p.priority <= HISTORICAL_PRIORITY_CUTOFF;
    let unknown = p.status == Status::Unknown;
    m.c[M_POSITIONS] = 1;
    m.c[M_CLOSED] = (!unknown) as u64;
    m.c[M_UNKNOWN] = unknown as u64;
    m.c[M_FRONTIER] = (unknown && !historical) as u64;
    m.c[M_HISTORICAL] = historical as u64;
    m.c[M_NODES] = p.nodes_invested;
    m.seconds = p.time_invested;
    m.c[M_ACTIVE] = active;
    m.c[M_QUEUED] = queued;
    m.c[M_TRANSPOSITIONS] = alternate;
    m.c[match p.status {
        Status::WhiteWin => M_WHITE_WIN,
        Status::BlackWin => M_BLACK_WIN,
        Status::Draw => M_DRAW,
        Status::Unknown => M_STATUS_UNKNOWN,
    }] = 1;
    m.c[match p.closure {
        Closure::Tb => M_TB,
        Closure::MatePv => M_MATE_PV,
        Closure::Minimax => M_MINIMAX,
        Closure::Terminal => M_TERMINAL,
        Closure::Solve => M_SOLVE,
        Closure::None => M_CLOSURE_NONE,
    }] = 1;
    m.c[match p.proof {
        // A provari proof is a checked proof: counted with ANDOR (the map's
        // counters are a public contract, docs/api-contract.md 3.7).
        Proof::AndOr | Proof::Provari => M_ANDOR,
        // An engine line into a tablebase win: engine evidence, like ENGINE.
        Proof::Engine | Proof::TbLine => M_ENGINE,
        Proof::Disputed => M_DISPUTED,
        Proof::None => M_PROOF_NONE,
    }] = 1;
    m
}

/// What a build is given besides the rows.
pub struct BuildOptions<'a> {
    /// The previously published snapshot: keep its display parents where
    /// still valid, reuse its SAN of unchanged display edges.
    pub prior: Option<&'a Snapshot>,
    /// The start position's key (`logic.key_of(logic.start_fen())`).
    pub root_key: Key32,
    /// `generated_at` as v1 writes it: ISO-8601 UTC with microseconds and
    /// `Z` (see [`format_generated_at`]).
    pub generated_at: String,
    pub projection: Option<Projection>,
    /// `_san_for_edge(parent_fen, uci)`.
    pub san: &'a dyn Fn(&str, &str) -> String,
}

/// `datetime.isoformat(timespec='microseconds')` of a UTC instant, with `Z`.
pub fn format_generated_at(unix_micros: i64) -> String {
    let secs = unix_micros.div_euclid(1_000_000);
    let micros = unix_micros.rem_euclid(1_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{micros:06}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// `build_snapshot_data`: one cycle-safe display tree and every post-order
/// aggregate, sealed.
pub fn build_snapshot_data(
    position_rows: &[PositionRow],
    edge_rows: &[EdgeRow],
    task_rows: &[(Key32, TaskState)],
    opts: &BuildOptions<'_>,
) -> Result<Snapshot, SnapshotError> {
    // positions: key -> row (a later row of the same key replaces it).
    let mut pos_index: HashMap<Key32, usize> = HashMap::with_capacity(position_rows.len());
    for (i, row) in position_rows.iter().enumerate() {
        validate_position(row)?;
        pos_index.insert(row.key, i);
    }
    let root_key = opts.root_key;
    if !pos_index.contains_key(&root_key) {
        return err("Atomic start position is absent");
    }
    let row = |k: &Key32| &position_rows[pos_index[k]];

    let mut adjacency: HashMap<Key32, Vec<(&str, Key32)>> = HashMap::new();
    let mut incoming: HashMap<Key32, Vec<(Key32, &str)>> = HashMap::new();
    for e in edge_rows {
        if !pos_index.contains_key(&e.parent) || !pos_index.contains_key(&e.child) {
            continue;
        }
        adjacency.entry(e.parent).or_default().push((e.uci.as_str(), e.child));
        incoming.entry(e.child).or_default().push((e.parent, e.uci.as_str()));
    }
    for edges in adjacency.values_mut() {
        edges.sort();
    }
    for edges in incoming.values_mut() {
        edges.sort();
    }
    let no_out: Vec<(&str, Key32)> = Vec::new();
    let no_in: Vec<(Key32, &str)> = Vec::new();
    let out_of = |k: &Key32| adjacency.get(k).unwrap_or(&no_out);
    let in_of = |k: &Key32| incoming.get(k).unwrap_or(&no_in);

    // Minimum startpos depth, breadth first.
    let mut depth: HashMap<Key32, u32> = HashMap::new();
    depth.insert(root_key, 0);
    let mut queue = VecDeque::from([root_key]);
    while let Some(parent) = queue.pop_front() {
        let child_depth = depth[&parent] + 1;
        for (_uci, child) in out_of(&parent) {
            if !depth.contains_key(child) {
                depth.insert(*child, child_depth);
                queue.push_back(*child);
            }
        }
    }
    let mut ordered: Vec<Key32> = depth.keys().copied().collect();
    ordered.sort_unstable_by_key(|k| (depth[k], *k));

    // The prior snapshot's display parent (`r`), as a key.
    let prior_parent = |k: &Key32| -> Option<Key32> {
        let prior = opts.prior?;
        let node = prior.node(prior.find(k)?);
        let p = node.parent?;
        (p != ABSENT).then(|| prior.node(p).key)
    };
    let regret = |parent: &Key32, child: &Key32| -> i128 {
        let selected = utility(row(child));
        let known: Vec<i128> = out_of(parent).iter().filter_map(|(_u, c)| utility(row(c))).collect();
        match selected {
            None => {
                if known.is_empty() {
                    0
                } else {
                    MISSING_REGRET
                }
            }
            Some(_) if known.is_empty() => 0,
            Some(s) => {
                let best = if white_to_move(&row(parent).fen) { *known.iter().max().unwrap() } else { *known.iter().min().unwrap() };
                (best - s).abs()
            }
        }
    };

    let mut display_parent: HashMap<Key32, (Key32, &str)> = HashMap::new();
    let mut display_children: HashMap<Key32, Vec<Key32>> = HashMap::new();
    for child in &ordered {
        if *child == root_key {
            continue;
        }
        let d = depth[child];
        let candidates: Vec<(Key32, &str)> =
            in_of(child).iter().filter(|(p, _)| depth.get(p).is_some_and(|pd| pd + 1 == d)).copied().collect();
        if candidates.is_empty() {
            return err("reachable node has no minimum-depth parent");
        }
        let previous = prior_parent(child);
        let chosen = match candidates.iter().find(|(p, _)| Some(*p) == previous) {
            Some(c) => *c,
            None => *candidates.iter().min_by(|a, b| (regret(&a.0, child), a.1, a.0).cmp(&(regret(&b.0, child), b.1, b.0))).unwrap(),
        };
        display_parent.insert(*child, chosen);
        display_children.entry(chosen.0).or_default().push(*child);
    }
    for kids in display_children.values_mut() {
        kids.sort_unstable_by(|a, b| (display_parent[a].1, a).cmp(&(display_parent[b].1, b)));
    }

    let mut task_counts: HashMap<Key32, (u64, u64)> = HashMap::new();
    for (k, state) in task_rows {
        if !depth.contains_key(k) {
            continue;
        }
        let slot = task_counts.entry(*k).or_default();
        match state {
            TaskState::Leased => slot.0 += 1,
            TaskState::Pending => slot.1 += 1,
            TaskState::Other => {}
        }
    }

    // Nodes in (depth, key) order; indices follow that order.
    let node_index: HashMap<Key32, u32> = ordered.iter().enumerate().map(|(i, k)| (*k, i as u32)).collect();
    let mut nodes: Vec<Node> = Vec::with_capacity(ordered.len());
    let san_prior = opts.prior.filter(|p| prior_has_check_marks(p));
    for key in &ordered {
        let p = row(key);
        let parent = display_parent.get(key).copied();
        let reachable_incoming = in_of(key).iter().filter(|(pk, _)| depth.contains_key(pk)).count() as u64;
        let alternate = if *key == root_key { reachable_incoming } else { reachable_incoming.saturating_sub(1) };
        let (active, queued) = task_counts.get(key).copied().unwrap_or((0, 0));
        let san = parent.map(|(pk, uci)| prior_san(san_prior, key, &pk, uci).unwrap_or_else(|| (opts.san)(&row(&pk).fen, uci)));
        nodes.push(Node {
            key: *key,
            fen: p.fen.clone().into_boxed_str(),
            status: p.status,
            closure: p.closure,
            proof: p.proof,
            eval: known_eval_of(p.status, p.backed_eval, p.eval_cp),
            best_move: p.best_move.clone().map(String::into_boxed_str),
            depth: depth[key],
            parent: parent.map(|(pk, _)| node_index[&pk]),
            mv: parent.map(|(_, uci)| uci.into()),
            san: san.map(String::into_boxed_str),
            incoming: reachable_incoming,
            alternate,
            children: display_children.get(key).map(|ks| ks.iter().map(|k| node_index[k]).collect()).unwrap_or_default(),
            m: own_metrics(p, active, queued, alternate),
            wa: active,
            wq: queued,
            depth_invested: p.depth_invested,
            visits: p.visits,
            expanded: p.expanded,
        });
    }
    // Every child is attributed once, so descending (depth, key) is a
    // complete post-order even when the graph has cycles.
    for i in (0..nodes.len()).rev() {
        if let Some(p) = nodes[i].parent {
            let add = nodes[i].m;
            nodes[p as usize].m.add(&add);
        }
    }

    let reachable_edges: u64 = ordered.iter().map(|p| out_of(p).iter().filter(|(_, c)| depth.contains_key(c)).count() as u64).sum();
    let max_depth = ordered.last().map(|k| depth[k]).unwrap_or(0) as u64;
    let work: Vec<u32> = (0..nodes.len() as u32).filter(|&i| nodes[i as usize].wa > 0 || nodes[i as usize].wq > 0).collect();
    let root_hex = key_hex(&root_key);
    let mut raw = vec![
        ("generated_at".to_string(), Json::str(opts.generated_at.clone())),
        ("root_key".to_string(), Json::str(root_hex.clone())),
        ("start_key".to_string(), Json::str(root_hex)),
        ("positions".to_string(), Json::Int(ordered.len() as i64)),
        ("edges".to_string(), Json::Int(reachable_edges as i64)),
        ("max_depth".to_string(), Json::Int(max_depth as i64)),
        ("unreachable_positions".to_string(), Json::Int(pos_index.len() as i64 - ordered.len() as i64)),
    ];
    if let Some(p) = opts.projection {
        raw.push((
            "projection".to_string(),
            Json::Obj(vec![
                ("max_positions".into(), Json::Int(p.max_positions as i64)),
                ("parents_read".into(), Json::Int(p.parents_read as i64)),
                ("complete".into(), Json::Bool(p.complete)),
            ]),
        ));
    }
    raw.push(("work_keys".to_string(), Json::Arr(work.iter().map(|&i| Json::str(key_hex(&nodes[i as usize].key))).collect())));
    let meta = Meta {
        id: None,
        raw,
        generated_at: opts.generated_at.clone(),
        root: 0,
        start: 0,
        positions: ordered.len() as u64,
        edges: reachable_edges,
        max_depth,
        work: Some(work),
    };
    let mut snapshot = Snapshot { schema: SNAPSHOT_SCHEMA.to_string(), meta, nodes, index: node_index };
    snapshot.seal();
    Ok(snapshot)
}

/// Can the prior snapshot's SAN be reused?  Not when it was written before
/// SAN carried check marks (v1 and the first v2 maps): such a snapshot has
/// no SAN ending in `+` or `#` anywhere, and reusing it would keep the marks
/// off every unchanged edge for good.  A map with no check at all only loses
/// the cache for one build.
pub fn prior_has_check_marks(prior: &Snapshot) -> bool {
    prior.nodes.iter().any(|n| n.san.as_deref().is_some_and(|s| s.ends_with(['+', '#'])))
}

/// `_prior_san`: the SAN of the same display edge in the prior snapshot
/// (`prior` already passed [`prior_has_check_marks`]).
fn prior_san(prior: Option<&Snapshot>, key: &Key32, parent: &Key32, uci: &str) -> Option<String> {
    let prior = prior?;
    let node = prior.node(prior.find(key)?);
    let p = node.parent?;
    if p == ABSENT || prior.node(p).key != *parent || node.mv.as_deref() != Some(uci) {
        return None;
    }
    node.san.as_deref().filter(|s| !s.is_empty()).map(str::to_string)
}

// ------------------------------------------------------------ the store side

/// What the bounded read needs besides the graph: the two facts the graph
/// records do not hold.
pub trait MapSource {
    fn graph(&self) -> &dyn GraphRead;
    /// v1's stored `Position.priority` (only its tombstone boundary matters
    /// here: at or below [`HISTORICAL_PRIORITY_CUTOFF`] = historical).
    ///
    /// Coordinator decision (29-Nov): read the loader's `v1prio.col`
    /// (`av2_queue::env::V1Priority`) for as long as v2 keeps v1's stored
    /// priority.  When computed priority is switched on
    /// (`QueueConfig::computed_priority`), the selector provides the
    /// tombstone flag here instead: a value at or below the cutoff for a
    /// tombstone, above it otherwise (`docs/queue.md` 7.1, `docs/map.md`).
    fn priority(&self, _id: PosId) -> f64 {
        0.0
    }
    /// The open tasks of one position: `(LEASED, PENDING)` counts.
    fn open_tasks(&self, _id: PosId) -> (u64, u64) {
        (0, 0)
    }
}

/// A position of the graph as a row.
pub fn row_of(src: &dyn MapSource, id: PosId) -> PositionRow {
    let g = src.graph();
    let fen = g.fen(id).unwrap_or_default();
    let core = g.core(id);
    let ext = g.ext(id).unwrap_or_default();
    PositionRow {
        key: Key::of_canonical_fen(&fen).0,
        fen,
        eval_cp: core.eval().map(i64::from),
        backed_eval: core.backed().map(i64::from),
        status: core.status(),
        closure: core.closure(),
        proof: core.proof(),
        best_move: (!core.best_move.is_none()).then(|| core.best_move.to_uci()),
        depth_invested: ext.depth_invested as i64,
        nodes_invested: ext.nodes_invested,
        time_invested: ext.time_invested,
        visits: ext.visits as i64,
        priority: src.priority(id),
        expanded: core.expanded(),
    }
}

/// A parent waiting to be read: most search invested first, then discovery
/// depth, then key ((-nodes, depth, key) of v1's heap).
type ReadEntry = (Reverse<u64>, u64, Key32, PosId);

/// What a bounded read returns: rows, edge rows, open-task rows, receipt.
pub struct Slice {
    pub rows: Vec<PositionRow>,
    pub edges: Vec<EdgeRow>,
    pub tasks: Vec<(Key32, TaskState)>,
    pub projection: Projection,
}

/// `bounded_database_rows` over the graph: best-first from `root` by search
/// invested (ties: discovery depth, then key), a parent's children all
/// together or not at all, stopping at the first parent whose new children
/// would exceed `max_positions`.
pub fn bounded_rows(src: &dyn MapSource, max_positions: u64, root: PosId) -> Result<Slice, SnapshotError> {
    if max_positions < 1 {
        return err("max_positions must be positive");
    }
    let g = src.graph();
    if root.0 >= g.len() || g.fen(root).is_none() {
        return err("Atomic start position is absent");
    }
    let mut rows: Vec<PositionRow> = Vec::new();
    let mut included: HashMap<Key32, PosId> = HashMap::new();
    let mut key_cache: HashMap<PosId, Key32> = HashMap::new();
    let mut key_of =
        |id: PosId| -> Key32 { *key_cache.entry(id).or_insert_with(|| Key::of_canonical_fen(&g.fen(id).unwrap_or_default()).0) };

    let first = row_of(src, root);
    let mut heap: BinaryHeap<Reverse<ReadEntry>> = BinaryHeap::new();
    heap.push(Reverse((Reverse(first.nodes_invested), 0, first.key, root)));
    included.insert(first.key, root);
    rows.push(first);
    let mut edges_out: Vec<EdgeRow> = Vec::new();
    let mut parents_read = 0u64;
    let mut complete = true;
    let mut buf: Vec<Edge> = Vec::new();
    while !heap.is_empty() {
        let take = BUILD_PARENT_BATCH.min(heap.len());
        let batch: Vec<(u64, Key32, PosId)> = (0..take).map(|_| heap.pop().unwrap().0).map(|(_, d, k, id)| (d, k, id)).collect();
        let mut accepted_new: Vec<(u64, Key32, PosId)> = Vec::new();
        let mut pending: HashSet<Key32> = HashSet::new();
        let mut stopped = false;
        for (depth, parent_key, parent) in batch {
            buf.clear();
            g.children(parent, &mut buf);
            let mut edges: Vec<(String, Key32, PosId)> = buf.iter().map(|e| (e.mv.to_uci(), key_of(e.child), e.child)).collect();
            edges.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
            let mut new: Vec<(Key32, PosId)> = Vec::new();
            let mut seen: HashSet<Key32> = HashSet::new();
            for (_, ck, cid) in &edges {
                if !included.contains_key(ck) && !pending.contains(ck) && seen.insert(*ck) {
                    new.push((*ck, *cid));
                }
            }
            if (rows.len() + pending.len() + new.len()) as u64 > max_positions {
                stopped = true;
                break;
            }
            parents_read += 1;
            for (ck, cid) in &new {
                pending.insert(*ck);
                accepted_new.push((depth + 1, *ck, *cid));
            }
            edges_out.extend(edges.into_iter().map(|(uci, ck, _)| EdgeRow { parent: parent_key, child: ck, uci }));
        }
        for (depth, _key, id) in accepted_new {
            let r = row_of(src, id);
            heap.push(Reverse((Reverse(r.nodes_invested), depth, r.key, id)));
            included.insert(r.key, id);
            rows.push(r);
        }
        if stopped {
            complete = false;
            break;
        }
    }
    let mut tasks = Vec::new();
    for r in &rows {
        let (leased, pending) = src.open_tasks(included[&r.key]);
        tasks.extend(std::iter::repeat_n((r.key, TaskState::Leased), leased as usize));
        tasks.extend(std::iter::repeat_n((r.key, TaskState::Pending), pending as usize));
    }
    Ok(Slice { rows, edges: edges_out, tasks, projection: Projection { max_positions, parents_read, complete } })
}

/// `build_snapshot_from_database`: a bounded slice of the graph from the
/// start position, built into a sealed snapshot (SAN by the movegen, as
/// v1's `pyffish.get_san`).
pub fn build_from_source(
    src: &dyn MapSource,
    prior: Option<&Snapshot>,
    generated_at: &str,
    max_positions: u64,
) -> Result<Snapshot, SnapshotError> {
    let root_key = av2_chess::root_key();
    let root = src.graph().lookup(&root_key.fingerprint()).ok_or_else(|| SnapshotError("Atomic start position is absent".into()))?;
    build_from_root(src, root, root_key.0, prior, generated_at, max_positions, &san_for_edge)
}

/// [`build_from_source`] from any root (v1's `root_key` argument).
pub fn build_from_root(
    src: &dyn MapSource,
    root: PosId,
    root_key: Key32,
    prior: Option<&Snapshot>,
    generated_at: &str,
    max_positions: u64,
    san: &dyn Fn(&str, &str) -> String,
) -> Result<Snapshot, SnapshotError> {
    let slice = bounded_rows(src, max_positions, root)?;
    build_snapshot_data(
        &slice.rows,
        &slice.edges,
        &slice.tasks,
        &BuildOptions { prior, root_key, generated_at: generated_at.to_string(), projection: Some(slice.projection), san },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_at_is_python_isoformat() {
        // datetime(2026, 11, 28, 12, 0, 0, 123456, tzinfo=utc)
        assert_eq!(format_generated_at(1_795_867_200_123_456), "2026-11-28T12:00:00.123456Z");
        assert_eq!(format_generated_at(0), "1970-01-01T00:00:00.000000Z");
        assert_eq!(format_generated_at(951_782_400_000_001), "2000-02-29T00:00:00.000001Z");
    }

    #[test]
    fn utility_and_known_eval() {
        assert_eq!(position_utility(Status::Unknown, Some(370)), Some(370));
        assert_eq!(position_utility(Status::WhiteWin, Some(-5)), Some(EXACT_UTILITY));
        assert_eq!(known_eval_of(Status::Unknown, Some(436), Some(370)), Some(436));
        assert_eq!(known_eval_of(Status::WhiteWin, Some(420), Some(370)), Some(10_000));
        assert_eq!(known_eval_of(Status::Unknown, None, Some(30)), Some(30));
    }
}
