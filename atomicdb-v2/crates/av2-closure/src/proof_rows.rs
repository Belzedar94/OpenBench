//! The positions of an accepted provari proof, writer side
//! (`docs/specs/provari-certificates.md`, "The positions of a proof").
//!
//! [`apply_provari`](crate::provari::apply_provari) closes the position a
//! proof is for.  [`write_rows`] writes the rows of the proof below it that it
//! is given, some at a time and children before parents: a position the tree
//! lacks is created closed; an open one closes.  A proof never makes a mate
//! longer: a win of the same side that nothing proved (an engine's line) keeps
//! everything when its mate is the shorter one, and is replaced whole, its
//! distance, margin and line included, when it is not.
//! A win with a proof of its own takes a lower mate bound and a larger 50-move
//! margin.  TERMINAL and TB closures are never touched, and a position closed
//! otherwise is left alone and named in the answer, for a human to look at.
//!
//! Every row closes as the proof's own position does (`SOLVE`, `PROVARI`), so
//! the closures of a provari release can still be listed.  A position created
//! here is born closed and emits nothing, as a terminal child does; one that
//! was in the tree emits its closure and is climbed from.

use crate::{Result, emit_closure};
use av2_expand::NewPosition;
use av2_model::record::{F_EXPANDED, NO_MATE};
use av2_model::{Closure, Core, Edge, GraphRead, GraphWrite, Move, PosId, Proof, Status};
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::conv::{closure_is_independent, is_verified};
use av2_rules::read::{by_provari, proof_length, set_proof_length};
use serde_json::Value;

/// One position of a proof, ready to write.
#[derive(Clone, Debug, PartialEq)]
pub struct ProofRow {
    pub new: NewPosition,
    /// Plies to mate at most (`None`: a line may end in the tablebases).
    pub mate: Option<u16>,
    /// The 50-move counter up to which the proof holds.
    pub slack: u8,
    /// The winner's move (`Move::NONE` with the loser to move).
    pub best: Move,
    /// The proof's moves, each to an earlier row.
    pub next: Vec<(Move, u32)>,
    /// `next` is every legal move.
    pub whole: bool,
}

/// What one part wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowsOut {
    /// The positions of the rows handled, in order.  Fewer than asked when
    /// `most_climbs` was reached.
    pub ids: Vec<PosId>,
    pub created: u64,
    pub closed: u64,
    pub improved: u64,
    /// Positions closed as something else.
    pub conflicts: Vec<PosId>,
    /// The last of `conflicts` has a proven result: nothing after it was
    /// written.
    pub against: bool,
}

/// What a row makes of a position that is open or won by the same side.
struct Change {
    core: Core,
    /// The length to keep as the proof's own.
    length: Option<Option<u16>>,
    /// The result is the proof's now, whatever was there.
    replaced: bool,
}

/// `root`: see `root_margin` of [`write_rows`].
fn change(g: &dyn GraphRead, id: PosId, before: &Core, win: Status, row: &ProofRow, root: bool) -> Change {
    let mut out = Change { core: *before, length: None, replaced: false };
    if matches!(before.closure(), Closure::Terminal | Closure::Tb) {
        return out;
    }
    let c = &mut out.core;
    // A margin survives only with a proof that stands on its own: a
    // MINIMAX one belongs to its children, and follows them.
    let own = closure_is_independent(before);
    let slack = if own && !root { before.slack().map_or(row.slack, |s| s.max(row.slack)) } else { row.slack };
    let shorter = row.mate.is_some_and(|m| c.mate().is_none_or(|old| m < old));
    let as_short = c.mate().is_none() || row.mate == c.mate();
    if shorter || (!is_verified(before) && as_short) {
        c.set_status(win, Closure::Solve, Proof::Provari);
        (c.mate_in, c.best_move, c.clock_slack) = (row.mate.unwrap_or(NO_MATE), row.best, slack);
        (out.length, out.replaced) = (Some(row.mate), true);
    } else if is_verified(before) {
        if by_provari(before) && row.mate.is_some_and(|m| proof_length(g, id, before).is_none_or(|had| m < had)) {
            out.length = Some(row.mate);
        }
        if own {
            c.clock_slack = slack;
        }
        if c.best_move.is_none() && c.mate() == row.mate {
            c.best_move = row.best;
        }
    }
    out
}

/// Whether [`write_rows`] would change nothing at `id`, the position of a row
/// other than the last.  Off the writer: a proof of 1,000 positions that are
/// all in the tree and solved is common (31-Dec-2026), and took the writer
/// half a second.
pub fn settled(g: &dyn GraphRead, win: Status, row: &ProofRow, id: PosId) -> bool {
    let before = g.core(id);
    if before.is_open() || before.status() != win || (row.whole && !before.expanded()) {
        return false;
    }
    let c = change(g, id, &before, win, row, false);
    if c.core != before || c.length.is_some() {
        return false;
    }
    let mut edges: Vec<Edge> = Vec::new();
    g.children(id, &mut edges);
    row.next.iter().all(|(mv, _)| edges.iter().any(|e| e.mv == *mv))
}

/// Write `rows[from..to]`; `known` gives the positions of the earlier rows
/// they lead to.  Stops after `most_climbs` positions the tree already had
/// changed, and climbs from those once; and before a position with another
/// proven result (`RowsOut::against`).  `root_margin`: the margin found on the
/// proof's own position, the last row, is not the proof's (an upload from
/// before 23-Dec-2026 could keep an engine's), and the proof's replaces it.
#[allow(clippy::too_many_arguments)]
pub fn write_rows(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    win: Status,
    rows: &[ProofRow],
    from: usize,
    to: usize,
    known: &dyn Fn(u32) -> Option<PosId>,
    extra: &[(String, Value)],
    most_climbs: usize,
    root_margin: bool,
) -> Result<RowsOut> {
    let mut out = RowsOut::default();
    let mut seeds = Vec::new();
    let mut edges: Vec<Edge> = Vec::new();
    for (i, row) in rows.iter().enumerate().take(to).skip(from) {
        if seeds.len() >= most_climbs {
            break;
        }
        let (id, created) = av2_expand::get_or_create_position(g, &row.new, None)?;
        let before = g.core(id);
        if !before.is_open() && before.status() != win {
            out.conflicts.push(id);
            if is_verified(&before) {
                out.against = true;
                break;
            }
            out.ids.push(id);
            continue;
        }
        let root = root_margin && i + 1 == rows.len() && (before.closure(), before.proof()) == (Closure::Solve, Proof::Provari);
        let Change { core: mut c, length, replaced } = change(g, id, &before, win, row, root);
        if replaced && !before.is_open() {
            crate::set_won_line(g, id, None)?;
        }
        // The moves first: a climb from here reads them.
        edges.clear();
        g.children(id, &mut edges);
        let had = edges.len();
        for (mv, to) in &row.next {
            if !edges.iter().any(|e| e.mv == *mv) {
                let child = match (*to as usize).checked_sub(from) {
                    Some(k) => out.ids.get(k).copied(),
                    None => known(*to),
                };
                let child = child.ok_or_else(|| crate::DoorError::Expand(format!("row {to} of the proof is not written yet")))?;
                edges.push(Edge { child, mv: *mv });
            }
        }
        if edges.len() > had {
            g.set_children(id, &edges)?;
        }
        if row.whole {
            c.set_flag(F_EXPANDED, true);
        }
        if c != before {
            g.put_core(id, c)?;
        }
        if let Some(plies) = length {
            set_proof_length(g, id, plies)?;
        }
        if created {
            out.created += 1;
        } else if before.is_open() {
            emit_closure(g, env, id, extra.to_vec());
            out.closed += 1;
            seeds.push(id);
        } else if (c.mate_in, c.clock_slack, c.proof()) != (before.mate_in, before.clock_slack, before.proof()) {
            out.improved += 1;
            seeds.push(id);
        }
        out.ids.push(id);
    }
    if !seeds.is_empty() {
        climb(g, &seeds, &seeds, env)?;
    }
    Ok(out)
}
