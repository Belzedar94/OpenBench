//! Display-only proof entropy: an estimate of the proof work left below a
//! position, in bits (`docs/solver/PLAN.md` section 3, "Leaf
//! initialisation", agreed with jean on 1-Dec-2026).
//!
//! `H` is the log2 of the estimated number of solver leaves until the
//! position is proven for the campaign's target side:
//!
//! - an open leaf (unexpanded, or no children) at `e > 0` cp from the target
//!   side's point of view: `H = min(200, 80000 / e)` bits; `e <= 0` (or no
//!   eval at all): `+inf`;
//! - a proven win for the target side: `0`; a proven loss or a draw: `+inf`;
//! - attacker (target side to move): the minimum over every move with a
//!   value, an unexplored move at the leaf rule of its own value (jean,
//!   3-Dec-2026; `refresh::combine_value`), its own leaf only when no move
//!   has a value;
//! - defender: `log2(sum 2^H_i)` over the unresolved replies (log-sum-exp in
//!   base 2, computed with the maximum subtracted, in `f64`) once one has
//!   been searched, else its own leaf.  Replies the target side has proven
//!   (`H = 0`) cost no leaf and are left out; one reply at `+inf` makes the
//!   node `+inf`.
//!
//! The page shows it as "estimated proof nodes until closure":
//! `2^(H - 19.93)` millions of solver nodes ([`est_proof_mn`]).
//!
//! **Display only.**  `H` is computed alongside `pn`/`dn` by the same
//! refresh and the same rebuild, stored in the row's padding
//! ([`crate::table::Row::h`]), and read by nothing but the explorer and the
//! API: never by the numbers, the closures, the values, the queue priority
//! or the selector.

use crate::numbers::{Goal, PROOF_INFINITY};
use av2_model::Status;

/// Storage resolution: 1/32 bit (2^(1/32) is a 2% step in the node count).
pub const H_SCALE: f64 = 32.0;
/// Stored `H` is clamped to this many bits before it is encoded or
/// exponentiated (a sane range: 2^1000 is far beyond any real proof).
pub const H_MAX_BITS: f64 = 1000.0;
/// The stored code of `+inf` ("no proof expected").
pub const H_INF: u16 = u16::MAX;
/// The stored code of "no entropy": a defender position none of whose
/// replies has been searched, or a position nothing has searched (null).
pub const H_NONE: u16 = u16::MAX - 1;
/// Leaf ceiling: 100 defender decisions of effective branching 4.
pub const LEAF_MAX_BITS: f64 = 200.0;
/// Leaf scale: `80000 / e` bits at `e` cp (anchors: +200 -> 200 bits,
/// +1000 -> 80, +2000 -> 40).
pub const LEAF_BITS_CP: f64 = 80_000.0;
/// `log2(10^6)`: bits to millions of nodes.
pub const MN_OFFSET_BITS: f64 = 19.93;

/// `H` of an open leaf from its attacker score (centipawns from the target
/// side's point of view).
pub fn leaf_bits(attacker_score: Option<i32>) -> f64 {
    match attacker_score {
        Some(e) if e > 0 => (LEAF_BITS_CP / e as f64).min(LEAF_MAX_BITS),
        _ => f64::INFINITY,
    }
}

/// `H` of a closed position: `0` for the goal, `+inf` for any other result;
/// `None` while open.
pub fn terminal_bits(status: Status, goal: Goal) -> Option<f64> {
    match status {
        Status::Unknown => None,
        s if s == goal.status() => Some(0.0),
        _ => Some(f64::INFINITY),
    }
}

/// Attacker node: the cheapest child (`+inf` without one).
pub fn attacker_bits(children: impl IntoIterator<Item = f64>) -> f64 {
    children.into_iter().fold(f64::INFINITY, f64::min)
}

/// Defender node: `log2(sum 2^H_i)` over the unresolved replies.  Proven
/// replies (`H = 0`) are left out; any `+inf` reply gives `+inf`; no
/// unresolved reply at all gives `0` (everything is proven).
pub fn defender_bits(children: impl IntoIterator<Item = f64>) -> f64 {
    let open: Vec<f64> = children.into_iter().filter(|&h| h != 0.0).collect();
    if open.is_empty() {
        return 0.0;
    }
    if open.iter().any(|h| !h.is_finite()) {
        return f64::INFINITY;
    }
    let max = open.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let sum: f64 = open.iter().map(|&h| (h - max).exp2()).sum();
    (max + sum.log2()).min(H_MAX_BITS)
}

/// Combine the children's `H` at a node whose side to move is the attacker
/// (`or_node`) or the defender.
pub fn internal_bits(or_node: bool, children: impl IntoIterator<Item = f64>) -> f64 {
    if or_node { attacker_bits(children) } else { defender_bits(children) }
}

/// The value the proof numbers already decide: a node with `pn = 0` is
/// proven (`H = 0`), one with `pn = INF` is refuted (`+inf`).
pub fn bits_from_pn(pn: u64) -> Option<f64> {
    if pn == 0 {
        Some(0.0)
    } else if pn >= PROOF_INFINITY {
        Some(f64::INFINITY)
    } else {
        None
    }
}

/// The number of legal moves of a FEN, installed once by the process that
/// links the move generator (`av2-server`'s `main`; tests install their
/// own).  This crate does not link it.  Without it, a defender position
/// that is not expanded sums over its materialised replies only.
static LEGAL_COUNT: std::sync::OnceLock<fn(&str) -> Option<usize>> = std::sync::OnceLock::new();

/// Install the legal-move counter (first call wins).
pub fn set_legal_count(f: fn(&str) -> Option<usize>) {
    let _ = LEGAL_COUNT.set(f);
}

/// The number of legal moves of `fen`, when a counter is installed.
pub fn legal_count(fen: &str) -> Option<usize> {
    LEGAL_COUNT.get().and_then(|f| f(fen))
}

/// The stored code of `bits` (`+inf` and NaN are [`H_INF`]).
pub fn encode(bits: f64) -> u16 {
    if !bits.is_finite() {
        return H_INF;
    }
    (bits.clamp(0.0, H_MAX_BITS) * H_SCALE).round() as u16
}

/// The bits of a stored code.
pub fn decode(code: u16) -> f64 {
    if code == H_INF { f64::INFINITY } else { code as f64 / H_SCALE }
}

/// The code of a row whose entropy is not known (rows loaded from v1, the
/// golden fixtures): what `pn` alone decides, else `+inf`.
pub fn code_from_pn(pn: u64) -> u16 {
    encode(bits_from_pn(pn).unwrap_or(f64::INFINITY))
}

/// "Estimated proof nodes until closure (MN)": `2^(H - 19.93)`, `None` at
/// `+inf`.
pub fn est_proof_mn(bits: f64) -> Option<f64> {
    bits.is_finite().then(|| (bits.min(H_MAX_BITS) - MN_OFFSET_BITS).exp2())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn leaf_anchors() {
        assert!(close(leaf_bits(Some(200)), 200.0));
        assert!(close(leaf_bits(Some(1_000)), 80.0));
        assert!(close(leaf_bits(Some(2_000)), 40.0));
        // Below +400 the ceiling holds.
        assert!(close(leaf_bits(Some(100)), 200.0));
        assert!(close(leaf_bits(Some(1)), 200.0));
    }

    #[test]
    fn a_leaf_at_or_below_zero_is_infinite() {
        assert_eq!(leaf_bits(Some(0)), f64::INFINITY);
        assert_eq!(leaf_bits(Some(-350)), f64::INFINITY);
        assert_eq!(leaf_bits(None), f64::INFINITY);
    }

    #[test]
    fn proven_win_is_zero_loss_and_draw_are_infinite() {
        assert_eq!(terminal_bits(Status::WhiteWin, Goal::WhiteWin), Some(0.0));
        assert_eq!(terminal_bits(Status::BlackWin, Goal::WhiteWin), Some(f64::INFINITY));
        assert_eq!(terminal_bits(Status::Draw, Goal::WhiteWin), Some(f64::INFINITY));
        assert_eq!(terminal_bits(Status::BlackWin, Goal::BlackWin), Some(0.0));
        assert_eq!(terminal_bits(Status::Unknown, Goal::WhiteWin), None);
        assert_eq!(bits_from_pn(0), Some(0.0));
        assert_eq!(bits_from_pn(PROOF_INFINITY), Some(f64::INFINITY));
        assert_eq!(bits_from_pn(7), None);
    }

    #[test]
    fn the_attacker_takes_the_minimum() {
        assert!(close(attacker_bits([80.0, 40.0, f64::INFINITY]), 40.0));
        assert!(close(attacker_bits([f64::INFINITY, 0.0]), 0.0));
        assert_eq!(attacker_bits([f64::INFINITY, f64::INFINITY]), f64::INFINITY);
        assert_eq!(attacker_bits([]), f64::INFINITY);
        assert!(close(internal_bits(true, [10.0, 3.0]), 3.0));
    }

    #[test]
    fn the_defender_adds_leaves_in_base_two() {
        // Two equal replies: one more bit.
        assert!(close(defender_bits([40.0, 40.0]), 41.0));
        // Four equal replies: two more bits.
        assert!(close(defender_bits([10.0, 10.0, 10.0, 10.0]), 12.0));
        // 2^3 + 2^1 = 10 leaves.
        assert!(close(defender_bits([3.0, 1.0]), 10f64.log2()));
        assert!(close(internal_bits(false, [3.0, 1.0]), 10f64.log2()));
        // Large values stay finite and exact (max subtraction).
        assert!(close(defender_bits([900.0, 900.0]), 901.0));
        assert!(defender_bits([999.0, 999.0, 999.0]) <= H_MAX_BITS);
    }

    #[test]
    fn proven_replies_are_left_out_and_an_infinite_one_wins() {
        assert!(close(defender_bits([0.0, 5.0]), 5.0));
        assert_eq!(defender_bits([0.0, 0.0]), 0.0);
        assert_eq!(defender_bits([5.0, f64::INFINITY]), f64::INFINITY);
        assert_eq!(defender_bits([0.0, f64::INFINITY]), f64::INFINITY);
    }

    #[test]
    fn codes_round_trip_and_clamp() {
        assert_eq!(encode(0.0), 0);
        assert_eq!(encode(f64::INFINITY), H_INF);
        assert_eq!(encode(f64::NAN), H_INF);
        assert!(close(decode(encode(80.0)), 80.0));
        assert!(close(decode(encode(41.0)), 41.0));
        assert!((decode(encode(10f64.log2())) - 10f64.log2()).abs() <= 0.5 / H_SCALE);
        assert!(close(decode(encode(5_000.0)), H_MAX_BITS));
        assert_eq!(decode(H_INF), f64::INFINITY);
        assert_eq!(code_from_pn(0), 0);
        assert_eq!(code_from_pn(12), H_INF);
    }

    #[test]
    fn millions_of_nodes() {
        // 2^19.93 nodes is one million.
        assert!(close(est_proof_mn(19.93).unwrap(), 1.0));
        assert!((est_proof_mn(20.0).unwrap() - 1.0497).abs() < 1e-3);
        assert!(est_proof_mn(0.0).unwrap() < 1e-5);
        assert_eq!(est_proof_mn(f64::INFINITY), None);
        assert!(est_proof_mn(5_000.0).unwrap().is_finite());
    }
}
