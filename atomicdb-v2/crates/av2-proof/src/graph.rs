//! What the proof numbers read of the graph.
//!
//! A small trait instead of `av2_rules` types, so this crate does not wait
//! for the statuses/cascade port: the proof refresh only needs, per
//! position, its status, eval, side to move and out-edges (in v1 edge-id
//! order), and its parents.  Every `av2_model::GraphRead` (the committed
//! store, the writer's batch overlay, `MemGraph`) is a `ProofGraph` through
//! the blanket impl.

use crate::gate::GateRow;
use av2_model::record::NO_CP;
use av2_model::{Edge, GraphRead, Move, PosId, Status};

/// Per-position facts the recurrences read (v1 `Position.only('key', 'fen',
/// 'status', 'eval_cp')`; side to move replaces the FEN).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    pub status: Status,
    /// White POV, `None` = NULL.
    pub eval_cp: Option<i32>,
    pub black_to_move: bool,
}

pub trait ProofGraph {
    /// Number of positions (ids `0..len`).
    fn positions(&self) -> u64;
    fn node(&self, id: PosId) -> Node;
    /// The child of `e` as the parent `parent` reads it: with claims on
    /// edges (D4) its `eval_cp` is the claim on that edge when the child has
    /// no search of its own (`GraphRead::edge_core`); else `node(e.child)`.
    fn edge_node(&self, parent: PosId, e: &Edge) -> Node {
        let _ = parent;
        self.node(e.child)
    }
    /// The best known value of a position, White POV (`best_known_eval`
    /// without the status: the backed value, else the eval): what the
    /// explorer shows as its score.  Only the display-only entropy reads it.
    fn known_cp(&self, id: PosId) -> Option<i32> {
        self.node(id).eval_cp
    }
    /// [`ProofGraph::known_cp`] of the child of `e` as `parent` reads it
    /// (with claims on edges, the claim stands for a child's missing eval).
    fn edge_known_cp(&self, parent: PosId, e: &Edge) -> Option<i32> {
        self.edge_node(parent, e).eval_cp
    }
    /// The value standing in for a reply of the defender `id` that nobody
    /// has valued (jean, 2-Dec): the eval of the LAST line of its current
    /// MultiPV analysis (anything outside the reported lines is no better
    /// for the defender than the worst line shown; a mate line carries its
    /// mate-converted `eval_cp`), else its own search eval, else its backed
    /// value (never the backed value first: siblings' work moves it).
    /// White POV.
    fn reply_fallback_cp(&self, id: PosId) -> Option<i32> {
        self.known_cp(id)
    }
    /// The number of pieces of a position (`None`: its board is not known).
    /// Only the display-only entropy reads it.
    fn pieces(&self, _id: PosId) -> Option<u32> {
        None
    }
    /// The number of pieces after the move `parent -> e`, read from the
    /// parent's board: the pieces of `e.child`.
    fn pieces_after(&self, _parent: PosId, e: &Edge) -> Option<u32> {
        self.pieces(e.child)
    }
    /// Out-edges in v1 edge-id order (the order the store keeps).
    fn out_edges(&self, id: PosId, out: &mut Vec<Edge>);
    /// Whether the position's move list is complete (`Position.expanded`).
    /// An open position that is not expanded is a frontier leaf for its
    /// numbers, whatever replies exist (owner, 1-Dec: PN-4.1 changed).
    fn is_expanded(&self, _id: PosId) -> bool {
        true
    }
    /// Parents, each once.
    fn in_parents(&self, id: PosId, out: &mut Vec<PosId>);
    /// The order of rows inside one refresh level and the tie-break of the
    /// frontier listing (v1: `position_id`, the sha256 hex key).  Default:
    /// the id (owner decision D3, ties by id).  An adapter can return the
    /// key fingerprint to reproduce v1's database order (see `KeyOrdered`).
    fn order_key(&self, id: PosId) -> u128 {
        id.0 as u128
    }
    /// The canonical FEN (only read with the solve gate on).
    fn fen_of(&self, id: PosId) -> Option<String>;
    /// The full row the gate estimator reads (frontier leaves, root numbers).
    fn gate_row(&self, id: PosId) -> GateRow;
    /// The backed-value columns the value walker reads (PN-9.2).  The
    /// default (nothing backed, nothing invested) is for graphs that only
    /// serve the proof numbers.
    fn value(&self, _id: PosId) -> ValueInfo {
        ValueInfo::default()
    }
}

/// v1 `Position.backed_eval, backed_move, backed_plies, nodes_invested,
/// backed_nodes` (the columns `proof._VALUE_CHILD_COLUMNS` reads).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ValueInfo {
    /// White POV, `None` = NULL.
    pub backed_eval: Option<i32>,
    /// `Move::NONE` = NULL (or empty).
    pub backed_move: Move,
    pub backed_plies: u32,
    pub nodes_invested: u64,
    pub backed_nodes: u64,
}

impl<G: GraphRead + ?Sized> ProofGraph for G {
    fn positions(&self) -> u64 {
        self.len()
    }
    #[inline]
    fn node(&self, id: PosId) -> Node {
        let c = self.core(id);
        Node { status: c.status(), eval_cp: (c.eval_cp != NO_CP).then_some(c.eval_cp as i32), black_to_move: c.black_to_move() }
    }
    fn edge_node(&self, parent: PosId, e: &Edge) -> Node {
        let c = self.edge_core(parent, e);
        Node { status: c.status(), eval_cp: (c.eval_cp != NO_CP).then_some(c.eval_cp as i32), black_to_move: c.black_to_move() }
    }
    fn known_cp(&self, id: PosId) -> Option<i32> {
        let c = self.core(id);
        c.backed().map(i32::from).or((c.eval_cp != NO_CP).then_some(c.eval_cp as i32))
    }
    fn edge_known_cp(&self, parent: PosId, e: &Edge) -> Option<i32> {
        let c = self.edge_core(parent, e);
        c.backed().map(i32::from).or((c.eval_cp != NO_CP).then_some(c.eval_cp as i32))
    }
    fn reply_fallback_cp(&self, id: PosId) -> Option<i32> {
        let last = self
            .ext(id)
            .filter(|e| !e.analysis.is_none())
            .and_then(|e| self.blob(e.analysis))
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| last_line_cp(&v));
        // Without stored lines, the defender's OWN search eval, never its
        // backed value first: work on sibling replies moves the backed value
        // (down to a mate score once they are solved) and must not make an
        // unexplored reply look cheap (jean, 3-Dec).  Backed only if the
        // position has no eval of its own.
        let c = self.core(id);
        last.or((c.eval_cp != NO_CP).then_some(c.eval_cp as i32)).or_else(|| c.backed().map(i32::from))
    }
    fn pieces(&self, id: PosId) -> Option<u32> {
        self.packed(id).pieces()
    }
    fn pieces_after(&self, parent: PosId, e: &Edge) -> Option<u32> {
        self.packed(parent).pieces_after(e.mv).or_else(|| self.packed(e.child).pieces())
    }
    #[inline]
    fn out_edges(&self, id: PosId, out: &mut Vec<Edge>) {
        self.children(id, out)
    }
    #[inline]
    fn is_expanded(&self, id: PosId) -> bool {
        self.core(id).expanded()
    }
    #[inline]
    fn in_parents(&self, id: PosId, out: &mut Vec<PosId>) {
        self.parents(id, out)
    }
    fn fen_of(&self, id: PosId) -> Option<String> {
        self.fen(id)
    }
    fn gate_row(&self, id: PosId) -> GateRow {
        let c = self.core(id);
        let analysis = self
            .ext(id)
            .filter(|e| !e.analysis.is_none())
            .and_then(|e| self.blob(e.analysis))
            .and_then(|b| serde_json::from_slice(&b).ok());
        GateRow {
            fen: self.fen(id),
            eval_cp: (c.eval_cp != NO_CP).then_some(c.eval_cp as i32),
            last_analysis: analysis,
            mate_in: c.mate().map(u32::from),
        }
    }
    #[inline]
    fn value(&self, id: PosId) -> ValueInfo {
        let c = self.core(id);
        let (nodes_invested, backed_nodes) = self.ext(id).map(|e| (e.nodes_invested, e.backed_nodes)).unwrap_or((0, 0));
        ValueInfo {
            backed_eval: c.backed().map(i32::from),
            backed_move: c.backed_move,
            backed_plies: u32::from(c.backed_plies),
            nodes_invested,
            backed_nodes,
        }
    }
}

/// A graph whose level order and frontier tie-break follow v1's key order
/// (`order_key` = the 96-bit key fingerprint, which sorts like the hex key).
pub struct KeyOrdered<'a, G: ?Sized> {
    pub graph: &'a G,
    /// `keys[id]` = big-endian value of the fingerprint.
    pub keys: &'a [u128],
}

impl<G: ProofGraph + ?Sized> ProofGraph for KeyOrdered<'_, G> {
    fn positions(&self) -> u64 {
        self.graph.positions()
    }
    fn node(&self, id: PosId) -> Node {
        self.graph.node(id)
    }
    fn edge_node(&self, parent: PosId, e: &Edge) -> Node {
        self.graph.edge_node(parent, e)
    }
    fn known_cp(&self, id: PosId) -> Option<i32> {
        self.graph.known_cp(id)
    }
    fn edge_known_cp(&self, parent: PosId, e: &Edge) -> Option<i32> {
        self.graph.edge_known_cp(parent, e)
    }
    fn reply_fallback_cp(&self, id: PosId) -> Option<i32> {
        self.graph.reply_fallback_cp(id)
    }
    fn out_edges(&self, id: PosId, out: &mut Vec<Edge>) {
        self.graph.out_edges(id, out)
    }
    fn is_expanded(&self, id: PosId) -> bool {
        self.graph.is_expanded(id)
    }
    fn in_parents(&self, id: PosId, out: &mut Vec<PosId>) {
        self.graph.in_parents(id, out)
    }
    fn order_key(&self, id: PosId) -> u128 {
        self.keys.get(id.index()).copied().unwrap_or(id.0 as u128)
    }
    fn fen_of(&self, id: PosId) -> Option<String> {
        self.graph.fen_of(id)
    }
    fn gate_row(&self, id: PosId) -> GateRow {
        self.graph.gate_row(id)
    }
    fn value(&self, id: PosId) -> ValueInfo {
        self.graph.value(id)
    }
}

/// The eval (White POV) of the last current line of a stored analysis
/// (`last_analysis`: lines in MultiPV order; `prior_pass` lines belong to an
/// earlier wider pass and are skipped).  A line without `eval_cp` but with a
/// `mate` (moves, White POV sign) reads as `±(10000 - |mate|)`.
pub fn last_line_cp(analysis: &serde_json::Value) -> Option<i32> {
    let line = analysis
        .as_array()?
        .iter()
        .rev()
        .find(|l| l.is_object() && !l.get("prior_pass").and_then(serde_json::Value::as_bool).unwrap_or(false))?;
    if let Some(cp) = line.get("eval_cp").and_then(serde_json::Value::as_f64) {
        return Some(cp as i32);
    }
    let m = line.get("mate").and_then(serde_json::Value::as_i64)?;
    let n = m.unsigned_abs().min(9_999) as i32;
    Some(if m > 0 { 10_000 - n } else { n - 10_000 })
}

/// Fingerprint bytes as an order key.
pub fn fingerprint_order(fp: &av2_model::Fingerprint) -> u128 {
    let mut b = [0u8; 16];
    b[..12].copy_from_slice(&fp.0);
    u128::from_be_bytes(b)
}
