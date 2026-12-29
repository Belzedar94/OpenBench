//! How the rules read the graph: a node's edges with their children's
//! records, ext records with v1's defaults, the witness line.

use crate::conv::uci_order;
use crate::exact::Kid;
use av2_model::graph::GraphError;
use av2_model::record::derived;
use av2_model::{Closure, Core, Edge, Ext, GraphRead, GraphWrite, Move, PosId, Proof};

/// The edges of `id` with the children's records, ordered by move name (v1
/// `Edge.objects.filter(parent=pos).select_related('child').order_by('move_uci')`).
pub fn kids_by_move(g: &dyn GraphRead, id: PosId, buf: &mut Vec<Edge>) -> Vec<Kid> {
    buf.clear();
    g.children(id, buf);
    let mut kids: Vec<Kid> = buf.iter().map(|e| Kid { mv: e.mv, id: e.child, core: g.edge_core(id, e) }).collect();
    kids.sort_by_key(|k| uci_order(k.mv));
    kids
}

/// The edges of `id` with the children's records, in edge order (v1 edge id
/// order: movegen order of a fresh expansion).
pub fn kids_in_edge_order(g: &dyn GraphRead, id: PosId, buf: &mut Vec<Edge>) -> Vec<Kid> {
    buf.clear();
    g.children(id, buf);
    buf.iter().map(|e| Kid { mv: e.mv, id: e.child, core: g.edge_core(id, e) }).collect()
}

/// The ext record, or v1's defaults (every counter 0, no blobs).
#[inline]
pub fn ext_of(g: &dyn GraphRead, id: PosId) -> Ext {
    g.ext(id).unwrap_or_default()
}

/// The stored witness line (`Position.won_line`): its length in plies and
/// its first move.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WonLine {
    pub plies: usize,
    pub first: Move,
}

pub fn won_line(g: &dyn GraphRead, id: PosId) -> WonLine {
    let Some(ext) = g.ext(id) else { return WonLine::default() };
    if ext.won_line.is_none() {
        return WonLine::default();
    }
    let Some(bytes) = g.blob(ext.won_line) else { return WonLine::default() };
    won_line_of_text(&String::from_utf8_lossy(&bytes))
}

/// The witness line `text` (moves separated by spaces): its length in plies
/// and its first move.
pub fn won_line_of_text(text: &str) -> WonLine {
    let mut it = text.split_whitespace();
    let first = it.next().map(|s| Move::parse(s).unwrap_or(Move::NONE)).unwrap_or(Move::NONE);
    let plies = if first.is_none() && text.split_whitespace().next().is_none() { 0 } else { 1 + it.count() };
    WonLine { plies, first }
}

/// The length of the stored witness line in plies: the derived word when the
/// store has derived it (the rule diet, `derived.rs`), else the text.
pub fn won_line_plies(g: &dyn GraphRead, id: PosId) -> usize {
    let Some(ext) = g.ext(id) else { return 0 };
    if ext.won_line.is_none() {
        return 0;
    }
    derived::witness_of(ext.witness_word).unwrap_or_else(|| won_line(g, id).plies)
}

/// Closed by a provari proof of its own.
pub fn by_provari(core: &Core) -> bool {
    core.closure() == Closure::Solve && core.proof() == Proof::Provari
}

/// The length of the provari proof of a position [`by_provari`], if it has
/// one: `mate_in`, or what [`set_proof_length`] kept when a shorter mate took
/// its place there.
pub fn proof_length(g: &dyn GraphRead, id: PosId, core: &Core) -> Option<u16> {
    match g.ext(id).filter(|e| e.won_line.is_none()).and_then(|e| derived::witness_of(e.witness_word)) {
        Some(0) => None,
        Some(n) => Some(n as u16),
        None => core.mate(),
    }
}

/// `plies` is the length of the proof of `id`, written as [`by_provari`]:
/// kept apart (in the word of a line it does not have; 0 = the proof has no
/// length) while `mate_in` holds another.
pub fn set_proof_length(g: &mut dyn GraphWrite, id: PosId, plies: Option<u16>) -> Result<(), GraphError> {
    let mut ext = g.ext(id).unwrap_or_default();
    let same = g.core(id).mate() == plies;
    if !ext.won_line.is_none() {
        if same {
            return Ok(());
        }
        // The line of an older closure: the proof took its place.
        ext.won_line = av2_model::BlobRef::NONE;
        g.put_ext(id, ext)?;
        ext = g.ext(id).unwrap_or_default();
    }
    let word = if same { derived::NOT_DERIVED } else { derived::witness_word(plies.unwrap_or(0) as usize) };
    if ext.witness_word != word {
        ext.witness_word = word;
        g.put_ext(id, ext)?;
    }
    Ok(())
}

/// DTM-4.1 `_own_witness_plies`: the distance a node claims by itself.
/// None unless its closure is `MATE_PV`; none for a `TB_LINE` proof; else the
/// length of `won_line`, or the stored `mate_in` when the line is empty.
/// `from_line` says the line gave it; its first move (read by DTM-1.1 and
/// DTM-2.1 only when the own witness sets the best move) is
/// [`OwnWitness::line_first`], which reads the text.
pub fn own_witness(g: &dyn GraphRead, id: PosId, core: &Core) -> OwnWitness {
    // A provari proof (SOLVE, PROVARI) claims its own bound, `M<=moves`; a
    // tablebase-assisted one claims none (spec "What the tree gets",
    // docs/specs/provari-certificates.md).
    if by_provari(core) {
        return OwnWitness { plies: proof_length(g, id, core).map(i64::from), from_line: false };
    }
    if core.closure() != Closure::MatePv || core.proof() == Proof::TbLine {
        return OwnWitness::default();
    }
    let plies = won_line_plies(g, id);
    if plies > 0 {
        OwnWitness { plies: Some(plies as i64), from_line: true }
    } else {
        OwnWitness { plies: core.mate().map(i64::from), from_line: false }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnWitness {
    /// `_own_witness_plies`.
    pub plies: Option<i64>,
    /// The plies are the length of a non-empty `won_line`.
    pub from_line: bool,
}

impl OwnWitness {
    /// `won_line.split()[0]` when the line is not empty (the text).
    pub fn line_first(&self, g: &dyn GraphRead, id: PosId) -> Option<Move> {
        self.from_line.then(|| won_line(g, id).first)
    }
}
