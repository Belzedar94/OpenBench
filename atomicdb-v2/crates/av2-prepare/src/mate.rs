//! `prepare_mate_proofs` (MPV-2.4) with a step budget instead of v1's
//! wall-clock allowance (owner decision D1).

use crate::{Event, line, tb::ServerTables};
use av2_chess::mate::{PROOF_BUDGET_POSITIONS, Steps, Verdict, prove_forced_mate, verify_mate_pv};
use av2_chess::{self as chess};
use serde_json::Value;
use std::collections::BTreeMap;

/// The steps one landing's mate checks may spend, shared by the line
/// verifications, the AND/OR proofs and the TB lines (D1).  v1 shares one
/// wall-clock allowance the same way (`ONLINE_MATE_PROOF_SECONDS`: 2.5 s in
/// the repository, 1.0 s hot-patched on production).  Calibrated so that
/// the budget bites as rarely as production's 1.0 s does: see
/// `docs/stage-a.md`, "Calibrating the mate-proof budget".
pub const ONLINE_MATE_PROOF_STEPS: u64 = 56_000;

/// What a prepared line says (v1's tuple `(winner_white, pv_rest, verdict,
/// extra)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreparedLine {
    /// A mate line that verified: the proof's verdict and, when proven, the
    /// worst reversible run of the proven strategy.
    Mate { winner_white: bool, pv_rest: Vec<String>, verdict: Verdict, worst_run: Option<u32> },
    /// A line into a won ending the server's tables confirm (TB-3.1), with
    /// the line's clock slack.
    TbLine { winner_white: bool, pv_rest: Vec<String>, slack: u8 },
}

impl PreparedLine {
    pub fn winner_white(&self) -> bool {
        match self {
            PreparedLine::Mate { winner_white, .. } | PreparedLine::TbLine { winner_white, .. } => *winner_white,
        }
    }
    pub fn pv_rest(&self) -> &[String] {
        match self {
            PreparedLine::Mate { pv_rest, .. } | PreparedLine::TbLine { pv_rest, .. } => pv_rest,
        }
    }
    /// v1's verdict string: `PROVEN`, `NO_MATE`, `INCONCLUSIVE` or `TB_LINE`.
    pub fn verdict_v1(&self) -> &'static str {
        match self {
            PreparedLine::Mate { verdict, .. } => verdict.v1(),
            PreparedLine::TbLine { .. } => "TB_LINE",
        }
    }
}

/// The result of preparing one landing's lines.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prepared {
    /// By line index (v1's dict keys).
    pub lines: BTreeMap<usize, PreparedLine>,
    pub events: Vec<Event>,
    /// Steps spent out of the budget.
    pub steps_spent: u64,
    /// The budget ran out somewhere (some answer may differ from an
    /// unlimited run: a dropped mate line, an INCONCLUSIVE proof, TB lines
    /// not tried).
    pub exhausted: bool,
}

/// `ingest.prepare_mate_proofs(parent_fen, lines, budget_positions, deadline)`
/// with `steps` in place of the deadline (`None` = v1's `deadline_seconds=None`).
///
/// 1. Candidates: lines with a mate score, a non-empty PV starting with a
///    legal move; the child after that move; kept when the rest of the PV
///    verifies as a mate for the side the score names.
/// 2. Shortest witnesses first (then line index): the bounded AND/OR proof
///    with `max_plies = len + 2`, the PV as hint; INCONCLUSIVE without trying
///    when the budget is already spent.
/// 3. Every other line, in index order, until the budget is spent: a line
///    into a won ending (TB-3.1), when `tables` are given.
pub fn prepare_mate_proofs(
    parent_fen: &str,
    lines: &[Value],
    budget_positions: u64,
    steps: Option<u64>,
    tables: Option<&ServerTables>,
) -> chess::Result<Prepared> {
    let mut budget = steps.map(Steps::new).unwrap_or_else(Steps::unlimited);
    let legal = chess::legal_moves(parent_fen)?;
    let mut out = Prepared::default();
    let mut candidates = Vec::new();
    for (index, ln) in lines.iter().enumerate() {
        let (Some(mate), Some(pv), Some(mv)) = (line::mate(ln), line::pv(ln), line::mv(ln)) else { continue };
        if pv.is_empty() || !legal.iter().any(|m| m == mv) || pv[0] != mv {
            continue;
        }
        let Ok(child) = chess::apply_move(parent_fen, mv) else { continue };
        let winner_white = mate > 0.0;
        let pv_rest: Vec<String> = pv[1..].to_vec();
        let refs: Vec<&str> = pv_rest.iter().map(String::as_str).collect();
        if !verify_mate_pv(&child, &refs, winner_white, &mut budget)? {
            continue;
        }
        candidates.push((pv_rest.len(), index, child, winner_white, pv_rest));
    }
    candidates.sort_by_key(|c| (c.0, c.1));
    for (_, index, child, winner_white, pv_rest) in candidates {
        let (verdict, worst_run) = if budget.exhausted() {
            (Verdict::Inconclusive, None)
        } else {
            let refs: Vec<&str> = pv_rest.iter().map(String::as_str).collect();
            let p = prove_forced_mate(&child, winner_white, pv_rest.len() as u32 + 2, budget_positions, &refs, true, &mut budget)?;
            (p.verdict, p.worst_run)
        };
        out.lines.insert(index, PreparedLine::Mate { winner_white, pv_rest, verdict, worst_run });
    }
    for (index, ln) in lines.iter().enumerate() {
        if out.lines.contains_key(&index) {
            continue;
        }
        if budget.exhausted() {
            break;
        }
        if let Some(t) = tables
            && let Some((winner_white, pv_rest, slack)) = t.prepare_tb_line(parent_fen, ln, &legal, &mut budget, &mut out.events)
        {
            out.lines.insert(index, PreparedLine::TbLine { winner_white, pv_rest, slack });
        }
    }
    out.steps_spent = budget.spent();
    out.exhausted = budget.exhausted();
    Ok(out)
}

/// v1's defaults: 200,000 positions per proof, [`ONLINE_MATE_PROOF_STEPS`]
/// for the whole landing.
pub fn prepare_mate_proofs_default(parent_fen: &str, lines: &[Value], tables: Option<&ServerTables>) -> chess::Result<Prepared> {
    prepare_mate_proofs(parent_fen, lines, PROOF_BUDGET_POSITIONS, Some(ONLINE_MATE_PROOF_STEPS), tables)
}
