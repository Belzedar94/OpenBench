//! The incremental refresh of one campaign: an exact port of
//! `proof._refresh_campaign` (PN-4.3) with `compute_numbers` (PN-4.1), the
//! cycling-edge rule (PN-3.1 to PN-3.4) and the caps (PN-4.4), over the
//! in-memory [`ProofTable`] instead of `ProofNode` rows.
//!
//! What is reproduced on purpose, because it decides stored values:
//!
//! - **Gauss-Seidel inside a level for updated rows, Jacobi for created
//!   rows.**  v1 mutates the `ProofNode` objects of `existing` in place, so a
//!   parent computed later in the same level reads the NEW numbers of a child
//!   updated earlier in that level; a row created in the level is not in
//!   `existing`, so a later parent still prices that child from its edge.
//!   Here: the table is updated in place, and rows created in the current
//!   level are hidden from the level's later computations.
//! - **The row order of a level.**  v1 reads the level with no ORDER BY.
//!   Here the order is `ProofGraph::order_key` (default: id, D3; the
//!   `KeyOrdered` adapter gives v1's usual key order).
//! - The caps (64 levels, 2 re-entries per key after the seed level,
//!   50,000 processed rows checked after a level that changed something),
//!   the `PROOF_GUARD` event, the sticky primary, the cycle walks' tie rules.
//!
//! What disappears with one writer: skip-locked (PN-4.5), `ignore_conflicts`
//! losses, READ COMMITTED reads; the carrier cache of PN-3.3 is the table
//! itself (with one writer every number the cache holds equals the table's).

use crate::campaign::Campaign;
use crate::entropy;
use crate::gate::{GateConfig, GateLog, py_round};
use crate::graph::{Node, ProofGraph};
use crate::numbers::{self, Disagreement, Goal, LeafInput, PROOF_MAX_LEAF};
use crate::table::{IdMap, IdSet, ProofTable, Row};
use av2_model::{Edge, Move, PosId, Status};
use std::collections::HashSet;

pub const PROOF_MAX_PLIES: u32 = 64;
pub const PROOF_MAX_REVISITS: u8 = 2;
pub const PROOF_MAX_NODES: u64 = 50_000;
pub const PROOF_CYCLE_MAX_PLIES: u32 = 32;

/// How a move that comes back to its own position is priced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoopRule {
    /// PN-3.1 to PN-3.4 as v1: the move is priced as a leaf with
    /// `pn = 2^20`, in minimums and sums alike.
    #[default]
    V1,
    /// Only where a minimum is taken (pn with the attacker to move, dn with
    /// the defender), and never the minimum while another move has a finite
    /// number ([`returning_moves`]).  Rests on the numbers of
    /// [`crate::exact`].
    Exact,
}

/// Positions one move's walk may look at under [`LoopRule::Exact`]; a walk
/// that needs more claims no loop.
pub const PROOF_LOOP_MAX_NODES: usize = 4_096;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RefreshConfig {
    pub loops: LoopRule,
    pub max_plies: u32,
    pub max_revisits: u8,
    pub max_nodes: u64,
    pub cycle_max_plies: u32,
    pub gate: GateConfig,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        RefreshConfig {
            loops: LoopRule::V1,
            max_plies: PROOF_MAX_PLIES,
            max_revisits: PROOF_MAX_REVISITS,
            max_nodes: PROOF_MAX_NODES,
            cycle_max_plies: PROOF_CYCLE_MAX_PLIES,
            gate: GateConfig::default(),
        }
    }
}

impl RefreshConfig {
    /// No caps: the refresh runs to rest (what D2 would allow once the exact
    /// port is validated).  Used by the rebuild and by property tests.
    pub fn uncapped() -> RefreshConfig {
        RefreshConfig { max_plies: u32::MAX, max_revisits: u8::MAX, max_nodes: u64::MAX, ..RefreshConfig::default() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardReason {
    NodeBudget,
    PlyGuard,
}

impl GuardReason {
    pub fn v1(self) -> &'static str {
        match self {
            GuardReason::NodeBudget => "node-budget",
            GuardReason::PlyGuard => "ply-guard",
        }
    }
}

/// Events v1 writes as `DBEvent` rows; the writer turns them into facts.
#[derive(Clone, Debug, PartialEq)]
pub enum ProofEvent {
    /// `PROOF_GUARD` (PN-4.4).
    Guard { campaign: String, reason: GuardReason, processed: u64, plies: u32, seed_count: usize },
    /// `SOLVE_GATE_DISAGREE` (PN-2.10): payload already rounded like v1's.
    SolveGateDisagree { position: PosId, eval_cp: Option<i32>, annoyance: f64, factor: f64 },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RefreshReport {
    /// v1's return value: rows created + rows updated.
    pub written: u64,
    pub created: u64,
    pub updated: u64,
    pub processed: u64,
    pub plies: u32,
    /// Parents not re-entered because of the revisit cap (v1 drops them
    /// silently; counted here so that tests can tell "at rest" from "cut").
    pub revisits_dropped: u64,
    pub guard: Option<GuardReason>,
    pub events: Vec<ProofEvent>,
}

impl RefreshReport {
    pub fn absorb(&mut self, o: RefreshReport) {
        self.written += o.written;
        self.created += o.created;
        self.updated += o.updated;
        self.processed += o.processed;
        self.plies += o.plies;
        self.revisits_dropped += o.revisits_dropped;
        self.guard = self.guard.or(o.guard);
        self.events.extend(o.events);
    }
    /// Nothing was cut: the refreshed cone is at rest.
    pub fn at_rest(&self) -> bool {
        self.guard.is_none() && self.revisits_dropped == 0
    }
}

/// Per-call context: the batch's sequence number (row birth) and logical
/// time (gate log window).
pub struct RefreshCtx<'a> {
    pub seq: u64,
    pub now: f64,
    pub gate_log: &'a mut GateLog,
}

/// One out-edge with what the recurrences read of its child (v1's tuple
/// `(move_uci, child_id, child.status, child.eval_cp, child.fen)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildEdge {
    pub mv: Move,
    pub child: PosId,
    pub node: Node,
}

/// Result of PN-4.1 for one node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Computed {
    pub pn: u64,
    pub dn: u64,
    pub expanded: bool,
    pub selected: Move,
    /// Display-only proof entropy code ([`entropy`]); never read by the
    /// numbers.
    pub h: u16,
}

/// Edges `(parent, move)` whose value comes back into the parent (PN-3.1).
pub type Cycling = HashSet<(u64, u16)>;

fn leaf_of(n: Node) -> LeafInput {
    LeafInput { black_to_move: n.black_to_move, status: n.status, eval_cp: n.eval_cp }
}

/// Entropy of a position priced as a leaf: closed by its result, open by
/// `known_cp`, its best known value (White POV; `+inf` without one), and its
/// number of pieces.
pub fn leaf_entropy(status: Status, known_cp: Option<i32>, pieces: Option<u32>, goal: Goal) -> f64 {
    if let Some(h) = entropy::terminal_bits(status, goal) {
        return h;
    }
    entropy::leaf_bits(goal.attacker_score(known_cp), pieces)
}

/// A best known value at or below 0 for the target side: no proof is
/// expected from there, whatever the subtree's entropy says (the value the
/// explorer shows as the move's score decides, jean 2-Dec: 1.c3 at 0).
fn hopeless(goal: Goal, known_cp: Option<i32>) -> bool {
    matches!(goal.attacker_score(known_cp), Some(s) if s <= 0)
}

/// The position has a search of its own (a real engine search: not a seed
/// from lines, not a claim on an edge, not merely queued): its own search
/// weight (`nodes_invested`), or an eval of its own on the record.
///
/// The eval counts too (#509 rollback, 2-Dec): reading only
/// `nodes_invested` left every position of production without an entropy.
/// With claims on edges (D4) a record's own eval only ever comes from its
/// own search, so this is the same predicate wherever that weight is
/// recorded, and the safe one where it is not.
pub fn own_search<G: ProofGraph + ?Sized>(g: &G, id: PosId) -> bool {
    g.value(id).nodes_invested > 0 || g.node(id).eval_cp.is_some()
}

/// A search of its own or search weight in its backing (a searched
/// descendant): what an attacker position needs to be priced as a leaf.
fn has_search<G: ProofGraph + ?Sized>(g: &G, id: PosId) -> bool {
    own_search(g, id) || g.value(id).backed_nodes > 0
}

fn code_value(code: u16) -> Option<f64> {
    (code != entropy::H_NONE).then(|| entropy::decode(code))
}

fn value_code(v: Option<f64>) -> u16 {
    v.map(entropy::encode).unwrap_or(entropy::H_NONE)
}

fn quantized(bits: f64) -> f64 {
    entropy::decode(entropy::encode(bits))
}

/// A position priced from its own best known value (when anything has
/// searched there): an attacker none of whose moves has a value, or a
/// defender none of whose replies has a search of its own (jean, 3-Dec:
/// "an unexplored Black node has the leaf value of its own eval").
fn leaf_value<G: ProofGraph + ?Sized>(g: &G, goal: Goal, id: PosId) -> Option<f64> {
    has_search(g, id).then(|| quantized(leaf_entropy(Status::Unknown, g.known_cp(id), g.pieces(id), goal)))
}

/// The value an attacker's move `parent -> e.child` counts at when its
/// child has no value of its own (jean, 3-Dec): the leaf rule on the move's
/// own best known value as `parent`'s row shows it (the child's backed value
/// or eval, else the claim on the edge): [`entropy::leaf_bits`] above 0,
/// `+inf` at or below 0, `None` without any value (left out of the min).
pub fn edge_estimate<G: ProofGraph + ?Sized>(g: &G, goal: Goal, parent: PosId, e: &Edge) -> Option<f64> {
    match goal.attacker_score(g.edge_known_cp(parent, e)) {
        Some(s) if s > 0 => Some(quantized(entropy::leaf_bits(Some(s), g.pieces_after(parent, e)))),
        Some(_) => Some(f64::INFINITY),
        None => None,
    }
}

/// A child's own value as its parents read it, from the stored rows
/// (`rows`): closed by its result, `+inf` at a best known value at or below
/// 0, a stored row's value, else the leaf rule.  `None`: the child has no
/// entropy (nothing searched there or below).
pub fn child_value<G: ProofGraph + ?Sized>(g: &G, goal: Goal, child: PosId, rows: &dyn Fn(PosId) -> Option<Row>) -> Option<f64> {
    let node = g.node(child);
    if let Some(h) = entropy::terminal_bits(node.status, goal) {
        return Some(h);
    }
    if hopeless(goal, g.known_cp(child)) {
        return Some(f64::INFINITY);
    }
    match rows(child) {
        Some(r) => code_value(r.h),
        None => leaf_value(g, goal, child),
    }
}

/// The value of the move `parent -> e` given its child's own value `own`:
/// the child's value when it has one; else, for an attacker's move, the
/// estimate from the move's own value ([`edge_estimate`]); for a defender's
/// reply, the defender's fallback: the eval of the last line of its MultiPV
/// analysis, else its own search eval ([`ProofGraph::reply_fallback_cp`]),
/// at the defender's own number of pieces (the replies that have no edge yet
/// count the same, so making the edges changes nothing).
pub fn move_value<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    parent_or: bool,
    parent: PosId,
    e: &Edge,
    parent_fallback: &dyn Fn() -> Option<i32>,
    own: Option<f64>,
) -> Option<f64> {
    if own.is_some() {
        return own;
    }
    if parent_or {
        return edge_estimate(g, goal, parent, e);
    }
    let cp = parent_fallback();
    Some(if hopeless(goal, cp) { f64::INFINITY } else { quantized(leaf_entropy(Status::Unknown, cp, g.pieces(parent), goal)) })
}

/// The value the row `parent -> e.child` shows and the parent combines:
/// [`move_value`] of the child's own value as its own page shows it
/// ([`own_entropy`]).  A child with no stored row of its own (before the
/// startup rebuild is installed, or one the refreshes have not reached yet)
/// is combined from its moves, exactly as on its own page, never read as a
/// leaf, so `H(P, m) == H(P after m)` on every row, and the parent's stored
/// value ([`stored_entropy`]) combines the very values its rows show.
pub fn row_value<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    parent_or: bool,
    parent: PosId,
    e: &Edge,
    parent_fallback: &dyn Fn() -> Option<i32>,
    rows: &dyn Fn(PosId) -> Option<Row>,
) -> Option<f64> {
    move_value(g, goal, parent_or, parent, e, parent_fallback, own_entropy(g, goal, e.child, rows))
}

/// [`row_value`] as the page and the API show it (the same function: the
/// stored refresh and the display read a row-less child the same way).
pub fn shown_row_value<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    parent_or: bool,
    parent: PosId,
    e: &Edge,
    parent_fallback: &dyn Fn() -> Option<i32>,
    rows: &dyn Fn(PosId) -> Option<Row>,
) -> Option<f64> {
    row_value(g, goal, parent_or, parent, e, parent_fallback, rows)
}

/// The entropy of the open position `id` from its moves (jean, 3-Dec):
///
/// - attacker to move: the minimum over every move that has a value (its
///   child's value; for a child with none, the estimate from the move's own
///   value, [`edge_estimate`]); its own leaf only when no move has any
///   value; `None` when it has none either;
/// - defender to move: once at least one reply has a search of its own,
///   the log2 of the sum of 2^H over its legal replies (unsearched ones from
///   the fallback); before that, its own leaf (queueing replies changes
///   nothing until one of them returns a search).
///
/// `+inf` at a best known value at or below 0 for the target side.
pub fn combine_value<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    id: PosId,
    node: Node,
    edges: &[Edge],
    value_of: &dyn Fn(PosId) -> Option<f64>,
) -> Option<f64> {
    if hopeless(goal, g.known_cp(id)) {
        return Some(f64::INFINITY);
    }
    let attacker = goal.is_or_node(node.black_to_move);
    // Read once, and only if a reply needs it (it parses the analysis).
    let fallback_cell = std::cell::OnceCell::new();
    let fallback = || *fallback_cell.get_or_init(|| g.reply_fallback_cp(id));
    if attacker {
        // jean, 3-Dec: "H(P) = min_i H(P_i)" over all moves, an unexplored
        // one at the estimate of its own value; no cap by White's own
        // estimate.  The own leaf only stands in when no move has a value.
        let vals: Vec<f64> = edges.iter().filter_map(|e| move_value(g, goal, true, id, e, &fallback, value_of(e.child))).collect();
        if vals.is_empty() {
            return leaf_value(g, goal, id);
        }
        return Some(quantized(entropy::attacker_bits(vals)));
    }
    if !edges.iter().any(|e| own_search(g, e.child)) {
        return leaf_value(g, goal, id);
    }
    // Two replies reaching the same position count it once (a first step on
    // transpositions; deeper ones still count once per path).
    let mut seen: Vec<PosId> = Vec::with_capacity(edges.len());
    let mut vals: Vec<f64> = Vec::with_capacity(edges.len());
    for e in edges {
        if seen.contains(&e.child) {
            continue;
        }
        seen.push(e.child);
        vals.push(move_value(g, goal, false, id, e, &fallback, value_of(e.child)).unwrap_or(f64::INFINITY));
    }
    // bmanbj, 3-Dec: the sum runs over every legal reply, materialised or
    // not, so queueing replies (which materialises their edges) cannot
    // change it until one comes back searched.  An expanded position's
    // edges are its whole move list; otherwise the missing replies count at
    // the fallback, as unsearched ones do.
    if !g.is_expanded(id)
        && let Some(n) = g.fen_of(id).and_then(|f| entropy::legal_count(&f))
        && n > edges.len()
    {
        let missing = move_value(g, goal, false, id, &edges[0], &fallback, None).unwrap_or(f64::INFINITY);
        vals.extend(std::iter::repeat_n(missing, n - edges.len()));
    }
    Some(quantized(entropy::defender_bits(vals)))
}

/// A position's own entropy, as its own page and its `api/query` block
/// show it: closed by its result, `+inf` at a best known value at or below
/// 0, a stored row's value, a row-less position with moves combined from
/// them now, else the leaf rule.  `None`: no entropy.
///
/// A row-less position (before the startup rebuild is installed, or one no
/// refresh has reached) is combined live from its moves, each valued the
/// same way one level down, through at most [`ROWLESS_DEPTH`] row-less
/// positions with moves (then from the stored rows, else the leaf rule).
///
/// This one function is what a position's page shows, what every row
/// pointing at it shows ([`row_value`]) and what its parents' stored values
/// combine ([`stored_entropy`]), so a row always equals the position after
/// the move, whatever the depth.  A row-less page's header also equals the
/// combination of its own rows unless a chain of more than
/// [`ROWLESS_DEPTH`] row-less positions with moves hangs below it (the
/// bound keeps the cost fixed; the rebuild gives every position with moves
/// a row, so such chains only appear between rebuilds).
pub fn own_entropy<G: ProofGraph + ?Sized>(g: &G, goal: Goal, id: PosId, rows: &dyn Fn(PosId) -> Option<Row>) -> Option<f64> {
    own_entropy_at(g, goal, id, rows, ROWLESS_DEPTH)
}

/// How many row-less positions with moves a value reads through before it
/// falls back to the stored rows or the leaf rule ([`own_entropy`]).  The
/// same bound serves the page, the rows and the stored refresh; the entropy
/// pass walks up through as many row-less parents to keep stored values
/// fresh.  Each level costs one `out_edges` per row-less child, and a
/// combination only where that child has moves.
pub const ROWLESS_DEPTH: u8 = 2;

fn own_entropy_at<G: ProofGraph + ?Sized>(g: &G, goal: Goal, id: PosId, rows: &dyn Fn(PosId) -> Option<Row>, depth: u8) -> Option<f64> {
    if depth == 0 || rows(id).is_some() {
        return child_value(g, goal, id, rows);
    }
    let node = g.node(id);
    if let Some(h) = entropy::terminal_bits(node.status, goal) {
        return Some(h);
    }
    let mut edges = Vec::new();
    g.out_edges(id, &mut edges);
    if !edges.is_empty() {
        return combine_value(g, goal, id, node, &edges, &|c| own_entropy_at(g, goal, c, rows, depth - 1));
    }
    child_value(g, goal, id, rows)
}

/// Whether the open position `id`'s value is an estimate from its own
/// value rather than combined from its moves (display: `entropy_estimate`):
/// an attacker none of whose moves has a value, a defender none of whose
/// replies has a search of its own.  `false` for a closed position or one at
/// or below 0.
pub fn is_leaf_estimate<G: ProofGraph + ?Sized>(g: &G, goal: Goal, id: PosId, rows: &dyn Fn(PosId) -> Option<Row>) -> bool {
    let node = g.node(id);
    if node.status != Status::Unknown || hopeless(goal, g.known_cp(id)) {
        return false;
    }
    let mut edges = Vec::new();
    g.out_edges(id, &mut edges);
    if goal.is_or_node(node.black_to_move) {
        !edges.iter().any(|e| own_entropy(g, goal, e.child, rows).or_else(|| edge_estimate(g, goal, id, e)).is_some())
    } else {
        !edges.iter().any(|e| own_search(g, e.child))
    }
}

/// The value the rows of `id`'s parents give it, for a position with no
/// value of its own (jean, 3-Dec: the row and the position after the move
/// agree): an attacker parent's estimate from the move's value, a defender
/// parent's fallback.  With several parents, the cheapest.
pub fn parent_row_estimate<G: ProofGraph + ?Sized>(g: &G, goal: Goal, id: PosId) -> Option<f64> {
    let mut parents = Vec::new();
    g.in_parents(id, &mut parents);
    let mut edges = Vec::new();
    let mut best: Option<f64> = None;
    for p in parents {
        edges.clear();
        g.out_edges(p, &mut edges);
        let or_node = goal.is_or_node(g.node(p).black_to_move);
        for e in edges.iter().filter(|e| e.child == id) {
            if let Some(v) = move_value(g, goal, or_node, p, e, &|| g.reply_fallback_cp(p), None) {
                best = Some(best.map_or(v, |b| b.min(v)));
            }
        }
    }
    best
}

/// The stored code of the position `id` (rows, closed or open, with moves
/// or a leaf): what [`own_entropy`] reads back.  Its moves are valued as
/// their rows show them ([`row_value`]): a child with no stored row is
/// combined from its own moves, not read as a leaf.
pub fn stored_entropy<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    id: PosId,
    node: Node,
    expanded: bool,
    edges: &[Edge],
    rows: &dyn Fn(PosId) -> Option<Row>,
) -> u16 {
    let _ = expanded;
    if let Some(h) = entropy::terminal_bits(node.status, goal) {
        return entropy::encode(h);
    }
    if hopeless(goal, g.known_cp(id)) {
        return entropy::H_INF;
    }
    if !edges.is_empty() {
        value_code(combine_value(g, goal, id, node, edges, &|c| own_entropy(g, goal, c, rows)))
    } else {
        value_code(leaf_value(g, goal, id))
    }
}
/// PN-4.1 `compute_numbers`.
///
/// `child_row` answers "the child's ProofNode as the level sees it";
/// `previous` is this node's stored `selected_child` (`Move::NONE` = NULL).
#[allow(clippy::too_many_arguments)]
pub fn compute_numbers<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    gate: GateConfig,
    id: PosId,
    node: Node,
    children: &[ChildEdge],
    child_row: impl Fn(PosId) -> Option<Row>,
    previous: Move,
    cycling: &Cycling,
) -> (Computed, Option<Disagreement>) {
    compute_numbers_with(g, goal, gate, id, node, children, child_row, previous, cycling, LoopRule::V1, true)
}

/// [`compute_numbers`]; with `entropy == false` an open row's display-only
/// entropy is left at [`entropy::H_NONE`] (a closed row's is its result,
/// cheap either way).  The rebuild computes the numbers' fixpoint this way
/// and the entropy once afterwards ([`recompute_entropy`]): `h` never
/// decides what the fixpoint writes (`Row::same_values`), and reading it
/// while most rows are still missing would combine row-less children live,
/// only to be overwritten.
#[allow(clippy::too_many_arguments)]
pub fn compute_numbers_with<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    gate: GateConfig,
    id: PosId,
    node: Node,
    children: &[ChildEdge],
    child_row: impl Fn(PosId) -> Option<Row>,
    previous: Move,
    cycling: &Cycling,
    loops: LoopRule,
    entropy: bool,
) -> (Computed, Option<Disagreement>) {
    let stored_entropy = |g: &G, goal: Goal, id: PosId, node: Node, expanded: bool, edges: &[Edge], rows: &dyn Fn(PosId) -> Option<Row>| {
        if entropy { stored_entropy(g, goal, id, node, expanded, edges, rows) } else { entropy::H_NONE }
    };
    if let Some((pn, dn)) = numbers::terminal_numbers(node.status, goal) {
        let h = self::stored_entropy(g, goal, id, node, false, &[], &|c| child_row(c));
        return (Computed { pn, dn, expanded: false, selected: Move::NONE, h }, None);
    }
    // An open position whose move list is not complete is a frontier leaf:
    // the replies that happen to exist (requests, links) do not make its
    // numbers (owner, 1-Dec; v1 PN-4.1 step 3 built them from those replies).
    if children.is_empty() || !g.is_expanded(id) {
        let annoyance = gate.full(|| g.gate_row(id));
        let ((pn, dn), why) = numbers::leaf_numbers(leaf_of(node), goal, None, annoyance, true);
        let edges: Vec<Edge> = children.iter().map(|e| Edge { child: e.child, mv: e.mv }).collect();
        let h = stored_entropy(g, goal, id, node, false, &edges, &|c| child_row(c));
        return (Computed { pn, dn, expanded: false, selected: Move::NONE, h }, why);
    }
    let mut nums: Vec<(u64, u64)> = Vec::with_capacity(children.len());
    let mut marked: Vec<bool> = Vec::with_capacity(children.len());
    let or_node = goal.is_or_node(node.black_to_move);
    for e in children {
        let cycles = !cycling.is_empty() && cycling.contains(&(id.0, e.mv.0));
        let exact = loops == LoopRule::Exact;
        marked.push(cycles && exact);
        let row = if cycles && !exact { None } else { child_row(e.child) };
        nums.push(match row {
            Some(r) => (r.pn, r.dn),
            None => {
                let annoyance = gate.shallow(|| g.fen_of(e.child), e.node.eval_cp);
                let ((mut pn, dn), _) = numbers::leaf_numbers(leaf_of(e.node), goal, None, annoyance, false);
                if cycles && !exact {
                    pn = PROOF_MAX_LEAF;
                }
                (pn, dn)
            }
        });
    }
    if marked.contains(&true) {
        let min_side = |n: &(u64, u64)| if or_node { n.0 } else { n.1 };
        let other = nums.iter().zip(&marked).any(|(n, m)| !m && min_side(n) < numbers::PROOF_INFINITY);
        let price = if other { numbers::PROOF_INFINITY } else { PROOF_MAX_LEAF };
        for (n, _) in nums.iter_mut().zip(&marked).filter(|(_, m)| **m) {
            if or_node { n.0 = price } else { n.1 = price }
        }
    }
    let (pn, dn) = numbers::internal_numbers(or_node, &nums).expect("children is not empty");
    let index = if or_node {
        let best = argmin(&nums, |n| n.0);
        let held = if previous.is_none() { None } else { children.iter().position(|e| e.mv == previous) };
        numbers::sticky_index(best, held, &nums)
    } else {
        argmin(&nums, |n| n.1)
    };
    // Display only: from the same child rows (the child's own value even on
    // a cycling edge), after the numbers.
    let edges: Vec<Edge> = children.iter().map(|e| Edge { child: e.child, mv: e.mv }).collect();
    let h = stored_entropy(g, goal, id, node, true, &edges, &|c| child_row(c));
    (Computed { pn, dn, expanded: true, selected: children[index].mv, h }, None)
}

/// `min(range(n), key=lambda i: (v_i, i))`: the first minimum.
fn argmin(nums: &[(u64, u64)], f: impl Fn(&(u64, u64)) -> u64) -> usize {
    let mut best = 0;
    for i in 1..nums.len() {
        if f(&nums[i]) < f(&nums[best]) {
            best = i;
        }
    }
    best
}

/// PN-3.2 `_carrier_next`: the open child with a row that carries `node`'s
/// dn (`want_dn`) or pn; ties keep the first in edge order.
fn carrier_next<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    table: &ProofTable,
    node: PosId,
    want_dn: bool,
    buf: &mut Vec<Edge>,
) -> Option<PosId> {
    let or_node = goal.is_or_node(g.node(node).black_to_move);
    buf.clear();
    g.out_edges(node, buf);
    let mut best: Option<(PosId, u64)> = None;
    for e in buf.iter() {
        if g.node(e.child).status != Status::Unknown {
            continue;
        }
        let Some(r) = table.get(e.child) else { continue };
        let value = if want_dn { r.dn } else { r.pn };
        match best {
            None => best = Some((e.child, value)),
            Some((_, bv)) => {
                let better = if want_dn {
                    if or_node { value > bv } else { value < bv }
                } else if or_node {
                    value < bv
                } else {
                    value > bv
                };
                if better {
                    best = Some((e.child, value));
                }
            }
        }
    }
    best.map(|b| b.0)
}

/// PN-3.1 `_cycling_edges` for the parents of one level.
///
/// `children[i]` are the edges of `parents[i]`.  Walks follow value carriers
/// (PN-3.2) for at most `cap` steps; every doubtful stop claims no cycle.
pub fn cycling_edges<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    parents: &[PosId],
    children: &[&[ChildEdge]],
    table: &ProofTable,
    cap: u32,
) -> Cycling {
    let mut cycling = Cycling::new();
    // The table does not change during detection, so a node's carrier is
    // memoised for the whole call (walks share their tails).
    let mut memo: IdMap<[Option<Option<PosId>>; 2]> = IdMap::default();
    let mut buf = Vec::new();
    let mut seen: Vec<PosId> = Vec::new();
    for (pi, &parent) in parents.iter().enumerate() {
        for e in children[pi] {
            if e.node.status != Status::Unknown || !table.has(e.child) {
                continue;
            }
            for want_dn in [true, false] {
                if cycling.contains(&(parent.0, e.mv.0)) {
                    break;
                }
                let mut node = e.child;
                seen.clear();
                seen.push(node);
                for _ in 0..cap {
                    let slot = &mut memo.entry(node.0).or_insert([None, None])[want_dn as usize];
                    let below = match slot {
                        Some(b) => *b,
                        None => {
                            let b = carrier_next(g, goal, table, node, want_dn, &mut buf);
                            *slot = Some(b);
                            b
                        }
                    };
                    let Some(below) = below else { break };
                    if below == parent {
                        cycling.insert((parent.0, e.mv.0));
                        break;
                    }
                    if seen.contains(&below) {
                        break;
                    }
                    seen.push(below);
                    node = below;
                }
            }
        }
    }
    cycling
}

/// The moves of `parents` whose number stands on the parent's own number
/// ([`LoopRule::Exact`]): from the child, a minimum is followed to its
/// cheapest move (a move with no row of its own ends the walk there), a sum
/// to all its moves.  A number standing on the parent's is at least as large
/// as the parent's stored one, so smaller numbers are not followed.
pub fn returning_moves<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    gate: GateConfig,
    parents: &[PosId],
    children: &[&[ChildEdge]],
    table: &ProofTable,
) -> Cycling {
    let mut out = Cycling::new();
    let mut buf: Vec<Edge> = Vec::new();
    let mut seen = IdSet::default();
    let mut stack: Vec<PosId> = Vec::new();
    for (pi, &parent) in parents.iter().enumerate() {
        let node = g.node(parent);
        let Some(own) = table.get(parent) else { continue };
        if node.status != Status::Unknown || !own.expanded {
            continue;
        }
        let want_dn = !goal.is_or_node(node.black_to_move);
        let of = |r: &Row| if want_dn { r.dn } else { r.pn };
        let least = of(&own);
        for e in children[pi] {
            let follow = |c: PosId, r: &Row| g.node(c).status == Status::Unknown && r.expanded && of(r) >= least;
            if !table.get(e.child).is_some_and(|r| follow(e.child, &r)) {
                continue;
            }
            seen.clear();
            seen.insert(e.child.0);
            stack.clear();
            stack.push(e.child);
            'walk: while let Some(at) = stack.pop() {
                buf.clear();
                g.out_edges(at, &mut buf);
                let min = goal.is_or_node(g.node(at).black_to_move) != want_dn;
                let mut step = |c: PosId| {
                    if c == parent {
                        return true;
                    }
                    if table.get(c).is_some_and(|r| follow(c, &r)) && seen.insert(c.0) {
                        stack.push(c);
                    }
                    false
                };
                if min {
                    let mut best: Option<(u64, Option<PosId>)> = None;
                    for x in &buf {
                        let (v, to) = match table.get(x.child) {
                            Some(r) => (of(&r), Some(x.child)),
                            None => {
                                let n = g.edge_node(at, x);
                                let annoyance = gate.shallow(|| g.fen_of(x.child), n.eval_cp);
                                let v = numbers::leaf_numbers(leaf_of(n), goal, None, annoyance, false).0;
                                (if want_dn { v.1 } else { v.0 }, None)
                            }
                        };
                        // At the same number a move that ends the walk stands.
                        if best.is_none_or(|(b, t)| v < b || (v == b && t.is_some() && to.is_none())) {
                            best = Some((v, to));
                        }
                    }
                    if let Some((_, Some(c))) = best
                        && step(c)
                    {
                        out.insert((parent.0, e.mv.0));
                        break 'walk;
                    }
                } else {
                    for x in &buf {
                        if step(x.child) {
                            out.insert((parent.0, e.mv.0));
                            break 'walk;
                        }
                    }
                }
                if seen.len() > PROOF_LOOP_MAX_NODES {
                    break;
                }
            }
        }
    }
    out
}

/// Read the out-edges of `ids` with their children's facts.
pub fn load_children<G: ProofGraph + ?Sized>(g: &G, ids: &[PosId], edges: &mut Vec<ChildEdge>, offsets: &mut Vec<usize>) {
    edges.clear();
    offsets.clear();
    offsets.push(0);
    let mut buf = Vec::new();
    for &id in ids {
        buf.clear();
        g.out_edges(id, &mut buf);
        for e in &buf {
            edges.push(ChildEdge { mv: e.mv, child: e.child, node: g.edge_node(id, e) });
        }
        offsets.push(edges.len());
    }
}

fn disagreement_event(ctx: &mut RefreshCtx<'_>, id: PosId, why: Option<Disagreement>, events: &mut Vec<ProofEvent>) {
    if let Some(d) = why
        && ctx.gate_log.admit(id.0, ctx.now)
    {
        events.push(ProofEvent::SolveGateDisagree {
            position: id,
            eval_cp: d.eval_cp,
            annoyance: py_round(d.annoyance, 4),
            factor: py_round(d.factor, 3),
        });
    }
}

/// PN-4.3 `_refresh_campaign`.  `seeds` must already be deduplicated in
/// first-seen order (PN-4.2 does it once for all campaigns).
pub fn refresh_campaign<G: ProofGraph + ?Sized>(
    g: &G,
    table: &mut ProofTable,
    campaign: &Campaign,
    seeds: &[PosId],
    cfg: &RefreshConfig,
    ctx: &mut RefreshCtx<'_>,
) -> RefreshReport {
    let goal = campaign.goal;
    let n = g.positions();
    let mut rep = RefreshReport::default();
    let mut frontier: Vec<PosId> = seeds.to_vec();
    let mut visits: IdMap<u8> = IdMap::default();
    let mut created_level = IdSet::default();
    let mut level: Vec<PosId> = Vec::new();
    let mut edges: Vec<ChildEdge> = Vec::new();
    let mut offsets: Vec<usize> = Vec::new();
    let mut propagate: Vec<PosId> = Vec::new();
    let mut parents_buf: Vec<PosId> = Vec::new();
    let mut h_dirty: Vec<PosId> = Vec::new();
    let mut broke = false;
    while !frontier.is_empty() && rep.plies < cfg.max_plies {
        rep.plies += 1;
        level.clear();
        level.extend(frontier.iter().copied().filter(|id| id.0 < n));
        level.sort_unstable_by_key(|&id| (g.order_key(id), id.0));
        level.dedup();
        if level.is_empty() {
            broke = true;
            break;
        }
        load_children(g, &level, &mut edges, &mut offsets);
        let per_node: Vec<&[ChildEdge]> = (0..level.len()).map(|i| &edges[offsets[i]..offsets[i + 1]]).collect();
        let cycling = match cfg.loops {
            LoopRule::V1 => cycling_edges(g, goal, &level, &per_node, table, cfg.cycle_max_plies),
            LoopRule::Exact => returning_moves(g, goal, cfg.gate, &level, &per_node, table),
        };
        created_level.clear();
        propagate.clear();
        for (i, &id) in level.iter().enumerate() {
            rep.processed += 1;
            let old = table.get(id);
            let previous = old.map(|r| r.selected).unwrap_or(Move::NONE);
            let (c, why) = {
                let t: &ProofTable = table;
                let hidden = &created_level;
                compute_numbers_with(
                    g,
                    goal,
                    cfg.gate,
                    id,
                    g.node(id),
                    per_node[i],
                    |cid| if hidden.contains(&cid.0) { None } else { t.get(cid) },
                    previous,
                    &cycling,
                    cfg.loops,
                    true,
                )
            };
            disagreement_event(ctx, id, why, &mut rep.events);
            let row = Row { pn: c.pn, dn: c.dn, expanded: c.expanded, selected: c.selected, born: ctx.seq, h: c.h };
            match old {
                None => {
                    table.put(id, row);
                    created_level.insert(id.0);
                    rep.created += 1;
                    rep.written += 1;
                    propagate.push(id);
                    h_dirty.push(id);
                }
                Some(o) if o.same_values(&row) => {
                    // Display only: a new entropy with the same numbers is
                    // neither a write nor a reason to visit the parents
                    // here; `propagate_entropy` carries it up afterwards
                    // (with every written row: a parent computed in the
                    // same level as a new row, or cut by a cap, may have
                    // read a child's entropy that has changed since).
                    if o.h != row.h {
                        table.set_h(id, row.h);
                        h_dirty.push(id);
                    }
                }
                Some(o) => {
                    table.put(id, Row { born: o.born, ..row });
                    rep.updated += 1;
                    rep.written += 1;
                    propagate.push(id);
                    h_dirty.push(id);
                }
            }
        }
        if propagate.is_empty() {
            broke = true;
            break;
        }
        if rep.processed >= cfg.max_nodes {
            rep.guard = Some(GuardReason::NodeBudget);
            broke = true;
            break;
        }
        // set(parent ids of edges whose child was propagated)
        let mut next = IdSet::default();
        for &c in &propagate {
            parents_buf.clear();
            g.in_parents(c, &mut parents_buf);
            next.extend(parents_buf.iter().map(|p| p.0));
        }
        let mut next: Vec<u64> = next.into_iter().collect();
        next.sort_unstable();
        frontier.clear();
        for k in next {
            let seen = visits.entry(k).or_insert(0);
            if *seen < cfg.max_revisits {
                *seen += 1;
                frontier.push(PosId(k));
            } else {
                rep.revisits_dropped += 1;
            }
        }
    }
    if !broke && !frontier.is_empty() {
        rep.guard = Some(GuardReason::PlyGuard);
    }
    if !h_dirty.is_empty() {
        propagate_entropy(g, goal, table, &h_dirty, cfg.max_revisits.saturating_add(1), cfg.max_nodes);
    }
    if let Some(reason) = rep.guard {
        rep.events.push(ProofEvent::Guard {
            campaign: campaign.name.clone(),
            reason,
            processed: rep.processed,
            plies: rep.plies,
            seed_count: seeds.len(),
        });
    }
    rep
}

/// Display only: recompute the entropy of the rows `ids` (in that order)
/// and carry every change up as [`propagate_entropy`] does.  The rebuild's
/// one entropy pass after the numbers' fixpoint, and the chunked one-off
/// recompute of a live table ([`crate::Proofs::recompute_entropy`]).
/// Writes nothing but `h`.  Same caps.  Returns the nodes recomputed.
pub fn recompute_entropy<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    table: &mut ProofTable,
    ids: &[PosId],
    max_visits: u8,
    max_nodes: u64,
) -> u64 {
    entropy_pass(g, goal, table, ids, &[], max_visits, max_nodes)
}

/// Display only: carry entropy changes that left `pn`/`dn` unchanged up to
/// the parents (the numbers' refresh stops where the numbers stop changing,
/// so without this a leaf whose eval moves inside one eval band would never
/// update its ancestors' entropy).  Writes nothing but `h`, never creates a
/// row, and never touches the numbers.  Caps: `max_visits` recomputations
/// per node (cycles), `max_nodes` in total.  Returns the nodes recomputed.
pub fn propagate_entropy<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    table: &mut ProofTable,
    changed: &[PosId],
    max_visits: u8,
    max_nodes: u64,
) -> u64 {
    entropy_pass(g, goal, table, &[], changed, max_visits, max_nodes)
}

/// Display only: positions whose entropy inputs changed outside the
/// numbers' refresh (`touched`: a backed value, an eval, a status, an
/// analysis, a claim on an out-edge, the out-edges; the writer records them
/// for every batch).  Each is recomputed itself (its children's values may
/// have moved) and the rows that read it unconditionally (its own value,
/// which they read, may have moved even where its stored entropy did not):
/// its parents with a row, and those above row-less parents up to
/// [`ROWLESS_DEPTH`] of them.  Then the changes go up as in
/// [`propagate_entropy`].  Same caps.
pub fn touch_entropy<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    table: &mut ProofTable,
    touched: &[PosId],
    max_visits: u8,
    max_nodes: u64,
) -> u64 {
    entropy_pass(g, goal, table, touched, touched, max_visits, max_nodes)
}

fn entropy_pass<G: ProofGraph + ?Sized>(
    g: &G,
    goal: Goal,
    table: &mut ProofTable,
    recompute: &[PosId],
    changed: &[PosId],
    max_visits: u8,
    max_nodes: u64,
) -> u64 {
    let n = g.positions();
    let mut q: std::collections::VecDeque<PosId> = std::collections::VecDeque::new();
    let mut queued = IdSet::default();
    let mut visits: IdMap<u8> = IdMap::default();
    let mut parents: Vec<PosId> = Vec::new();
    let mut hop: Vec<PosId> = Vec::new();
    let mut next_hop: Vec<PosId> = Vec::new();
    let mut walked: Vec<PosId> = Vec::new();
    let mut buf: Vec<Edge> = Vec::new();
    // The rows that read `id`: its parents with a row, and those above up to
    // `ROWLESS_DEPTH` row-less parents (a row-less position is combined from
    // its moves where it is read, [`own_entropy`]).  Bounded by the fan-in
    // over at most `ROWLESS_DEPTH + 1` levels; `walked` cuts cycles.
    let mut push_parents = |id: PosId, q: &mut std::collections::VecDeque<PosId>, queued: &mut IdSet, table: &ProofTable| {
        hop.clear();
        hop.push(id);
        walked.clear();
        for level in 0..=ROWLESS_DEPTH {
            next_hop.clear();
            for &x in hop.iter() {
                parents.clear();
                g.in_parents(x, &mut parents);
                for &p in parents.iter() {
                    if table.has(p) {
                        if queued.insert(p.0) {
                            q.push_back(p);
                        }
                    } else if level < ROWLESS_DEPTH && !walked.contains(&p) {
                        walked.push(p);
                        next_hop.push(p);
                    }
                }
            }
            if next_hop.is_empty() {
                break;
            }
            std::mem::swap(&mut hop, &mut next_hop);
        }
    };
    for &c in recompute {
        if c.0 < n && table.has(c) && queued.insert(c.0) {
            q.push_back(c);
        }
    }
    for &c in changed {
        if c.0 < n {
            push_parents(c, &mut q, &mut queued, table);
        }
    }
    let mut processed = 0u64;
    while let Some(id) = q.pop_front() {
        queued.remove(&id.0);
        if processed >= max_nodes {
            break;
        }
        let Some(row) = table.get(id) else { continue };
        let node = g.node(id);
        if node.status != Status::Unknown {
            continue;
        }
        // Every row reads its moves, expanded or not (jean, 3-Dec: an
        // attacker takes the min over all its moves, a defender combines its
        // replies even before its move list is complete).
        let v = visits.entry(id.0).or_insert(0);
        if *v >= max_visits {
            continue;
        }
        *v += 1;
        processed += 1;
        buf.clear();
        g.out_edges(id, &mut buf);
        let h = {
            let t: &ProofTable = table;
            stored_entropy(g, goal, id, node, row.expanded, &buf, &|c| t.get(c))
        };
        if h != row.h {
            table.set_h(id, h);
            push_parents(id, &mut q, &mut queued, table);
        }
    }
    processed
}
