//! Stage (a) preparers (plan section 3.1): the expensive, pure work of a
//! landing, done before the writer sees it.  Everything here is a function of
//! its inputs, the movegen and the tablebase files: no graph, no clock.
//!
//! - [`mate::prepare_mate_proofs`] (MPV-2.4): which mate lines of a search
//!   verify, and what the bounded AND/OR proof says about each, with the
//!   wall-clock allowance replaced by a step budget (D1).
//! - [`tb`] (TB-2.2, TB-2.3, TB-3.1): validating a worker's WDL against the
//!   server's tables, the server's own TB closure of a searched position,
//!   and lines that end in a won ending.
//! - [`solve`], [`survive`], [`verdict`] (SOL-1, SOL-3, SOL-2.1 steps 1-2):
//!   the solver and survival certificates, replayed in full, and what a
//!   solver submission's verification hands the queue and the writer.
//! - [`provari_check`]: a `.pvr` proof checked by the pinned provari release
//!   in its sandbox (`docs/specs/provari-certificates.md`, phase 1).
//! - [`provari_walk`]: the positions of such a proof, listed from its root
//!   down.
//! - [`FsfZeroing`]:`av2_rules::exact::Zeroing` answered by the
//!   Fairy-Stockfish build, as v1's `logic.is_zeroing` does.
//!
//! Events v1 writes as `DBEvent` rows (`TB_REJECTED`, `TB_LINE_REJECTED`) are
//! returned as [`Event`] values for the writer to log.

mod atomic_moves;
pub mod container;
pub mod line;
pub mod mate;
pub mod provari_check;
pub mod provari_walk;
pub mod py;
pub mod rejection;
pub mod route;
pub mod solve;
pub mod survive;
pub mod tb;
pub mod verdict;

use av2_model::Move;
use serde_json::{Map, Value};

/// A `DBEvent` a preparer would have written: its kind and payload, exactly
/// as v1 builds them.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub kind: &'static str,
    pub payload: Map<String, Value>,
}

/// `av2_rules::exact::Zeroing` through the Fairy-Stockfish library: the
/// halfmove counter after the move, from the canonical FEN, is 0
/// (`logic.is_zeroing`).  An illegal move or an engine error answers `false`
/// (v1 raises there; no rule asks about a move that is not legal).
#[derive(Default, Debug, Clone, Copy)]
pub struct FsfZeroing;

impl av2_rules::exact::Zeroing for FsfZeroing {
    fn is_zeroing(&mut self, parent_fen: &str, mv: Move) -> bool {
        av2_chess::is_zeroing(parent_fen, &mv.to_uci()).unwrap_or(false)
    }
}
