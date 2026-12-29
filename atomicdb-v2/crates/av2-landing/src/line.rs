//! A search writes the positions of its own line (MoKy, 21-Dec-2026;
//! approved by jean, 22-Dec-2026, as a trial below one position).
//!
//! A landing gives a value to the first move of each of its lines (CLM-1).
//! This goes on along the best line: at most [`LINE_MAX_PLIES`] moves, only
//! while the search still covered [`crate::verify::PV_VERIFY_COVER_DEPTH`]
//! plies below, each position written as a click would write it
//! (`link::materialise_child`), with the line's eval where it has no value
//! of its own.  That value is a claim like the one the first move gets: no
//! nodes, so the page counts it "from lines only" and the first search of
//! the position replaces it.  Nothing is closed, and the line
//! requests no search.  Where another move order reaches one of its positions
//! and the value beats that parent's own search, the rule for any value nobody
//! searched holds: it does not count, and one search checks it (BKD-5.2).
//!
//! Measured first (32,000 stored lines, 21-Dec-2026): against a later search
//! of the same position the eval is typically 0.5 pawns off one ply down and
//! 1.2 pawns off seven plies down; no line at 5 pawns or more fell below 1.5.
//!
//! [`prepare_line`] runs outside the writer (the movegen); [`write_line`] is
//! the writer's half.

use crate::link::{self, DoorOutcome, LinkConfig};
use crate::prepare::PreparedLanding;
use crate::verify::{PreparedWalk, line_plies};
use av2_model::{GraphWrite, Move, PosId};
use av2_rules::RulesError;
use serde_json::Value;

/// The most moves of a line a landing writes, the first one included.
pub const LINE_MAX_PLIES: usize = 7;

/// The best line of a landing, ready to be written.
#[derive(Clone, Debug, Default)]
pub struct PreparedSpine {
    /// The line's eval on the stored scale (White's point of view).
    pub eval_cp: i16,
    /// Whether the new net gave it (`F_NEW_NET`): not always whose eval the
    /// position keeps, as a shorter search may name the same best move.
    pub new_net: bool,
    /// Its moves, already cut to what [`write_line`] may write.
    pub moves: Vec<String>,
    pub walk: PreparedWalk,
}

/// The first line of `p` with its movegen, or `None` when it writes nothing
/// beyond its first move: a search of some moves only, a tablebase result, a
/// line that mates, has no eval or no depth, or is too shallow or too short.
pub fn prepare_line(p: &PreparedLanding) -> Result<Option<PreparedSpine>, RulesError> {
    if p.restricted || p.tb != crate::prepare::TbPlan::None {
        return Ok(None);
    }
    let Some(line) = p.lines.first().filter(|_| !p.proofs.contains_key(&0)) else { return Ok(None) };
    if line.get("mate").is_some_and(|m| !m.is_null()) {
        return Ok(None);
    }
    let Some(eval_cp) = line.get("eval_cp").and_then(Value::as_i64).and_then(|v| i16::try_from(v).ok()) else { return Ok(None) };
    if i32::from(eval_cp).abs() >= av2_rules::conv::MATE_BAND {
        return Ok(None);
    }
    let Some(depth) = crate::apply::line_depth(line) else { return Ok(None) };
    let plies = line_plies(Some(depth)).min(LINE_MAX_PLIES);
    let pv: Vec<&str> = line.get("pv").and_then(Value::as_array).into_iter().flatten().map_while(Value::as_str).take(plies).collect();
    if pv.len() < 2 || line.get("move").and_then(Value::as_str) != Some(pv[0]) {
        return Ok(None);
    }
    let mut out = PreparedSpine { eval_cp, new_net: p.attribution.by_new_net(), ..Default::default() };
    let mut fen = p.fen.clone();
    for uci in pv {
        if !out.walk.legal(&fen)?.iter().any(|m| m == uci) {
            break;
        }
        fen = out.walk.child(&fen, uci)?.0.fen;
        out.moves.push(uci.to_string());
    }
    Ok((out.moves.len() >= 2).then_some(out))
}

/// What a line wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineWritten {
    /// Moves walked, the first one included.
    pub plies: usize,
    /// Positions that did not exist.
    pub created: usize,
    /// Positions that had no value and took the line's.
    pub valued: usize,
}

/// Write the line below `pos`, whose landing has been applied.  It stops
/// where the tree knows better: a closed position, or one with a search of
/// its own.  Nothing is written when the landing did not make this line the
/// position's best move (a shallower pass).  `after_step` runs each step's
/// climb and revival, as after a click.
pub fn write_line(
    g: &mut dyn GraphWrite,
    pos: PosId,
    line: &mut PreparedSpine,
    after_step: &mut dyn FnMut(&mut dyn GraphWrite, &DoorOutcome) -> Result<(), RulesError>,
) -> Result<LineWritten, RulesError> {
    let mut out = LineWritten::default();
    let PreparedSpine { eval_cp, new_net, moves, walk } = line;
    if !g.core(pos).is_open() || moves.first() != Some(&g.core(pos).best_move.to_uci()) {
        return Ok(out);
    }
    let mut visited = vec![pos];
    let mut node = pos;
    for uci in moves.iter() {
        let Some(fen) = g.fen(node) else { break };
        let (new, child_moves, node_moves) = walk.child(&fen, uci)?;
        let mv = Move::parse(uci).map_err(|e| RulesError::Rejected(e.to_string()))?;
        let mut step = link::materialise_child(g, LinkConfig::default(), node, mv, &new, &child_moves, Some(&node_moves))?;
        let child = step.pos.expect("the door returns the child");
        out.plies += 1;
        out.created += step.created as usize;
        let mut core = g.core(child);
        let ext = g.ext(child).unwrap_or_default();
        let searched = ext.nodes_invested > 0;
        if core.is_open() && !searched && core.eval().is_none() && core.backed().is_none() {
            core.set_eval(*eval_cp, *new_net);
            g.put_core(child, core)?;
            out.valued += 1;
            // The parents that were there before read the new value (CLM-3).
            // The line's own positions are not climbed: a backed value over
            // claims alone would make each of them a floor (BKD-3) for any
            // other move order, which asks for a search of it.
            let mut parents = Vec::new();
            g.parents(child, &mut parents);
            for p in parents {
                if p != node && !step.climb.backed.contains(&p) {
                    step.climb.backed.push(p);
                }
            }
        }
        after_step(g, &step)?;
        if visited.contains(&child) || searched || !g.core(child).is_open() {
            break;
        }
        visited.push(child);
        node = child;
    }
    Ok(out)
}

/// Whether `root` is `pos` or one of its ancestors, looking at no more than
/// `limit` positions, along first parents first (the move order that made
/// each position).  `parents` reads the parents of a few positions at once
/// from the committed graph.  Not found within the limit counts as no.
pub fn is_below(pos: PosId, root: PosId, limit: usize, mut parents: impl FnMut(PosId) -> Vec<PosId>) -> bool {
    let mut seen = std::collections::HashSet::from([pos]);
    let mut stack = vec![pos];
    while let Some(p) = stack.pop() {
        if p == root {
            return true;
        }
        if seen.len() >= limit {
            continue;
        }
        for q in parents(p).into_iter().rev() {
            if seen.insert(q) {
                stack.push(q);
            }
        }
    }
    false
}
