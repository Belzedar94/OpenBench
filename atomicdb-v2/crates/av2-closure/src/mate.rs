//! The writer half of a prepared line (MPV-2.6, MPV-2.7, MPV-2.8, MPV-3.1,
//! MPV-4.1): what `ingest_analysis` does with `mate_proofs[index]` for the
//! child the line's move leads to, in v1's order.

use crate::chain::materialise_won_line;
use crate::revoke::revoke_closure;
use crate::{Intent, Out, Result, emit_closure, key_hex, mate_json, mv, obj, proof_json, winner_status, winner_word, won_line_text};
use av2_chess::mate::Verdict;
use av2_model::record::NO_MATE;
use av2_model::{Closure, GraphWrite, PosId, Proof};
use av2_prepare::mate::PreparedLine;
use av2_prepare::tb::ServerTables;
use av2_rules::climb::ClimbEnv;
use av2_rules::exact::{slack_from_run, slack_from_witness_length};
use serde_json::json;

/// What one line did, for the landing's counters and seed lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineOutcome {
    /// Positions whose closure this line wrote: the child (closed or with an
    /// adopted certificate) and the links of its chain (`closed_keys`).
    pub closed_keys: Vec<PosId>,
    /// Positions revoked by MPV-3.1 (`revoked_here`).
    pub revoked: Vec<PosId>,
    /// The child was closed by its line (`closed_here += 1`).
    pub closed: bool,
    /// A certificate replaced the child's witness (`certified_here += 1`).
    pub certified: bool,
    /// v1 `continue`s here, before tracking the line's eval for the pass's
    /// best move: a new dispute (MPV-2.7).
    pub skip_best_eval: bool,
}

struct Line<'a> {
    winner_white: bool,
    pv_rest: &'a [String],
    verdict: &'static str,
    /// Mate: the proof's worst run; TB line: the line's slack.
    extra: Option<u32>,
}

fn view(p: &PreparedLine) -> Line<'_> {
    match p {
        PreparedLine::Mate { winner_white, pv_rest, verdict, worst_run } => {
            Line { winner_white: *winner_white, pv_rest, verdict: verdict.v1(), extra: *worst_run }
        }
        PreparedLine::TbLine { winner_white, pv_rest, slack } => {
            Line { winner_white: *winner_white, pv_rest, verdict: "TB_LINE", extra: Some(u32::from(*slack)) }
        }
    }
}

/// One line of a landing: `prepared` is `mate_proofs.get(index)` for the
/// line whose move leads from `parent` to `child`; `trusted` is the
/// delivering account's standing (REV-2.1).
#[allow(clippy::too_many_arguments)]
pub fn apply_prepared_line(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    parent: PosId,
    child: PosId,
    prepared: &PreparedLine,
    trusted: bool,
    tables: Option<&ServerTables>,
) -> Result<LineOutcome> {
    let mut o = LineOutcome::default();
    let p = view(prepared);
    if !g.core(child).is_open() && p.verdict == Verdict::NoMate.v1() {
        o.revoked = revoke_contradicted_mate(g, env, out, child, parent, &p)?;
    }
    if !g.core(child).is_open() && p.verdict == Verdict::Proven.v1() {
        let adopted = adopt_certified_line(g, env, out, child, parent, &p, tables)?;
        if !adopted.is_empty() {
            o.certified = true;
            o.closed_keys.extend(adopted);
        }
    }
    if !g.core(child).is_open() {
        return Ok(o);
    }
    if p.verdict == Verdict::NoMate.v1() {
        // MPV-2.7: the line is disputed; the child stays open.
        let mut c = g.core(child);
        c.set_status(c.status(), c.closure(), Proof::Disputed);
        g.put_core(child, c)?;
        crate::set_won_line(g, child, Some(&p.pv_rest.join(" ")))?;
        out.event(
            "MATE_PROOF_DISPUTED",
            json!({"key": key_hex(g, child), "parent": key_hex(g, parent), "winner": winner_word(p.winner_white),
                   "max_plies": p.pv_rest.len() + 2}),
        );
        out.intents.push(Intent::RefutePendingClaims { child, pv: p.pv_rest.to_vec() });
        out.intents.push(Intent::DisputedReanalysis { pos: child });
        o.skip_best_eval = true;
        return Ok(o);
    }
    let tb_line = p.verdict == "TB_LINE";
    if p.verdict != Verdict::Proven.v1() && !trusted {
        // MPV-2.8, the trust gate: kept as a pending claim (CLM-4.1).
        out.intents.push(Intent::RecordPendingClaim { child, parent, winner_white: p.winner_white, pv: p.pv_rest.to_vec(), tb_line });
        return Ok(o);
    }
    // MPV-2.6: close the child by its line.
    let n = p.pv_rest.len() as i64;
    let proof = if p.verdict == Verdict::Proven.v1() {
        Proof::AndOr
    } else if tb_line {
        Proof::TbLine
    } else {
        Proof::Engine
    };
    let mut c = g.core(child);
    c.set_status(winner_status(p.winner_white), Closure::MatePv, proof);
    if tb_line {
        c.mate_in = NO_MATE;
        c.clock_slack = p.extra.map(|s| s.min(100) as u8).unwrap_or(av2_model::record::NO_SLACK);
    } else {
        c.mate_in = n.min(i64::from(u16::MAX) - 1) as u16;
        c.clock_slack = if proof == Proof::AndOr && p.extra.is_some() {
            slack_from_run(p.extra.map(i64::from)).unwrap_or(0)
        } else {
            slack_from_witness_length(n)
        };
    }
    if let Some(first) = p.pv_rest.first() {
        c.best_move = mv(first);
    }
    g.put_core(child, c)?;
    crate::set_won_line(g, child, Some(&p.pv_rest.join(" ")))?;
    emit_closure(g, env, child, vec![]);
    o.closed_keys.push(child);
    let m = materialise_won_line(g, env, out, child, false, tables)?;
    o.closed_keys.extend(m.closed_keys);
    o.closed = true;
    Ok(o)
}

/// The losing side's own mate (the 17-Dec-2026 poll jean asked for, closed
/// 19-Dec: 6 of 8 for "Yes, any PV-verified mate"): the position's own search
/// says its mover is mated, and its line verified and closed the child it
/// leads to for the winner.  The position closes `MATE_PV` on that line,
/// with the trust it already gets when a parent's line runs through it: the
/// engine answers for the other defences, so the grade is `ENGINE` even when
/// the child's own line is proven.  `line` is the whole line from `pos`
/// (its first move leads to `child`).  The caller decides that the search
/// counts (`av2_landing::apply::land`); false when nothing was written.
pub fn close_by_own_line(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    pos: PosId,
    child: PosId,
    line: &[String],
    winner_white: bool,
) -> Result<bool> {
    let c = g.core(pos);
    if !c.is_open() || line.is_empty() || g.core(child).status() != winner_status(winner_white) {
        return Ok(false);
    }
    let n = line.len() as i64;
    let mut c2 = c;
    c2.set_status(winner_status(winner_white), Closure::MatePv, Proof::Engine);
    c2.mate_in = n.min(i64::from(u16::MAX) - 1) as u16;
    c2.clock_slack = slack_from_witness_length(n);
    c2.best_move = mv(&line[0]);
    g.put_core(pos, c2)?;
    crate::set_won_line(g, pos, Some(&line.join(" ")))?;
    out.event("OWN_MATE_CLOSED", json!({"key": key_hex(g, pos), "winner": winner_word(winner_white), "mate_in": c2.mate_in}));
    emit_closure(g, env, pos, vec![]);
    Ok(true)
}

/// A mate that nobody's search brought here, proven for every defence: one a
/// quick look saw (jean_heibig, 29-Dec-2026).  The position closes `MATE_PV`,
/// grade `AND_OR`, as a landing closes a line's child (MPV-2.6), but the
/// line's own positions are not made (MPV-5.1): millions of positions close
/// this way, and the line stays readable on the position itself.
pub fn close_by_proven_line(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    pos: PosId,
    line: &[String],
    winner_white: bool,
    worst_run: Option<u32>,
) -> Result<bool> {
    let mut c = g.core(pos);
    if !c.is_open() || line.is_empty() {
        return Ok(false);
    }
    let n = line.len() as i64;
    c.set_status(winner_status(winner_white), Closure::MatePv, Proof::AndOr);
    c.mate_in = n.min(i64::from(u16::MAX) - 1) as u16;
    c.clock_slack = match worst_run {
        Some(run) => slack_from_run(Some(i64::from(run))).unwrap_or(0),
        None => slack_from_witness_length(n),
    };
    c.best_move = mv(&line[0]);
    g.put_core(pos, c)?;
    crate::set_won_line(g, pos, Some(&line.join(" ")))?;
    emit_closure(g, env, pos, vec![]);
    Ok(true)
}

/// MPV-3.1 `_revoke_contradicted_mate`: an exhaustive search refuted the
/// witness of an already closed child, and covers its stored distance.
fn revoke_contradicted_mate(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    child: PosId,
    parent: PosId,
    p: &Line,
) -> Result<Vec<PosId>> {
    let c = g.core(child);
    let searched = p.pv_rest.len() + 2;
    if c.status() != winner_status(p.winner_white)
        || c.closure() != Closure::MatePv
        || c.proof() == Proof::AndOr
        || c.mate_in == NO_MATE
        || usize::from(c.mate_in) > searched
    {
        return Ok(vec![]);
    }
    out.event(
        "MATE_PROOF_DISPUTED",
        obj(vec![
            ("key", json!(key_hex(g, child))),
            ("parent", json!(key_hex(g, parent))),
            ("winner", json!(winner_word(p.winner_white))),
            ("max_plies", json!(searched)),
            ("was_closed", json!(true)),
            ("claimed_mate_in", json!(c.mate_in)),
        ]),
    );
    Ok(revoke_closure(g, env, out, child, "mate-witness-refuted", true, true)?.revoked)
}

/// MPV-4.1 `_adopt_certified_line`: a PROVEN verdict replaces an uncertified
/// witness of the same sign entirely, in either direction.
fn adopt_certified_line(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    child: PosId,
    parent: PosId,
    p: &Line,
    tables: Option<&ServerTables>,
) -> Result<Vec<PosId>> {
    let c = g.core(child);
    // v1: an uncertified MATE_PV witness of the same sign.  Owner, 1-Dec-2026:
    // also any win of the same sign that has no mate distance (a tablebase
    // line, or a MINIMAX closure standing on one): the proven line measures
    // it.  The status never changes; a closure that has its distance and
    // an AND/OR certificate is never touched.
    let uncertified = c.closure() == Closure::MatePv && c.proof() != Proof::AndOr;
    if c.status() != winner_status(p.winner_white) || !(uncertified || c.unmeasured()) || p.pv_rest.is_empty() {
        return Ok(vec![]);
    }
    certify_line(g, env, out, child, parent, p, tables, "MATE_WITNESS_CERTIFIED")
}

/// The "improve distance" request (owner, 1-Dec-2026, behind the writer's
/// switch): a PROVEN line shorter than a closed child's distance replaces
/// it, whatever the child's grade (an AND/OR witness included).  The status
/// never changes, a child closed the other way is never touched, and a
/// tablebase closure or a terminal position is left alone.
pub fn improve_with_line(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    parent: PosId,
    child: PosId,
    prepared: &PreparedLine,
    tables: Option<&ServerTables>,
) -> Result<Vec<PosId>> {
    let p = view(prepared);
    let c = g.core(child);
    if p.verdict != Verdict::Proven.v1() || c.status() != winner_status(p.winner_white) || p.pv_rest.is_empty() {
        return Ok(vec![]);
    }
    if matches!(c.closure(), Closure::Tb | Closure::Terminal) || !c.mate().is_some_and(|m| (p.pv_rest.len() as u64) < u64::from(m)) {
        return Ok(vec![]);
    }
    certify_line(g, env, out, child, parent, &p, tables, "MATE_DISTANCE_IMPROVED")
}

/// Write `p` as `child`'s certified witness (MATE_PV, AND/OR, its distance,
/// slack and line), log `event`, materialise the chain.
#[allow(clippy::too_many_arguments)]
fn certify_line(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    child: PosId,
    parent: PosId,
    p: &Line,
    tables: Option<&ServerTables>,
    event: &'static str,
) -> Result<Vec<PosId>> {
    let c = g.core(child);
    let was_proof = proof_json(c.proof());
    let was_mate_in = mate_json(c.mate_in);
    let was_line = won_line_text(g, child);
    let n = p.pv_rest.len() as i64;
    let line = p.pv_rest.join(" ");
    let mut c2 = c;
    // The certified line is the position's own witness now: a MINIMAX
    // closure measured this way becomes MATE_PV, so the distance refresh
    // reads the line (v1's adoption only ever met MATE_PV, unchanged).
    c2.set_status(c.status(), Closure::MatePv, Proof::AndOr);
    c2.mate_in = n.min(i64::from(u16::MAX) - 1) as u16;
    c2.best_move = mv(&p.pv_rest[0]);
    c2.clock_slack = match p.extra {
        Some(run) => slack_from_run(Some(i64::from(run))).unwrap_or(0),
        None => slack_from_witness_length(n),
    };
    g.put_core(child, c2)?;
    crate::set_won_line(g, child, Some(&line))?;
    out.event(
        event,
        obj(vec![
            ("key", json!(key_hex(g, child))),
            ("parent", json!(key_hex(g, parent))),
            ("winner", json!(winner_word(p.winner_white))),
            ("mate_in", json!(c2.mate_in)),
            ("was_mate_in", was_mate_in),
            ("was_proof", was_proof),
            ("line_changed", json!(was_line != line)),
        ]),
    );
    let m = materialise_won_line(g, env, out, child, false, tables)?;
    let mut keys = vec![child];
    keys.extend(m.closed_keys);
    Ok(keys)
}
