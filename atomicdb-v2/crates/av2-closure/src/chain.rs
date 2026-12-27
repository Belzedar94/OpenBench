//! Won-line chains (MPV-5.1 to MPV-5.4): a stored witness line becomes real
//! positions and edges, each link closed with the same status and the same
//! proof grade as the node that owns the line.

use crate::{Out, Result, emit_closure, is_mate_pv, mv, slack_opt, split_line, won_line_text};
use av2_chess::mate::{Steps, verify_mate_pv, walk_pv};
use av2_expand::NewPosition;
use av2_model::record::NO_MATE;
use av2_model::{Closure, Edge, GraphRead, GraphWrite, Move, PosId, Proof, Status};
use av2_prepare::tb::ServerTables;
use av2_rules::climb::ClimbEnv;
use serde_json::Value;

/// `WON_LINE_MAX_PLIES`.
pub const WON_LINE_MAX_PLIES: usize = 64;

/// What a materialisation did (v1's dict).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Materialised {
    pub created_edges: usize,
    pub closed: usize,
    pub plies: usize,
    /// The links this call closed (their other parents must be re-evaluated).
    pub closed_keys: Vec<PosId>,
    /// `Some("witness-does-not-verify")` when `verify` refused the line.
    pub rejected: Option<&'static str>,
}

/// MPV-5.1 `won_line_materialisable`: a decisive `MATE_PV`, not DISPUTED,
/// with a non-empty `won_line`.
pub fn won_line_materialisable(g: &dyn GraphRead, pos: PosId) -> bool {
    let c = g.core(pos);
    is_mate_pv(c.status(), c.closure()) && c.proof() != Proof::Disputed && won_line_text(g, pos).split_whitespace().next().is_some()
}

/// The WDL the server's tables give for `fen` (TB-2.3), when there are tables.
fn tables_status(tables: Option<&ServerTables>, fen: &str) -> Option<Status> {
    let wdl = tables?.server_tables_wdl(fen)?;
    Some(av2_chess::wdl_to_status(wdl, fen.split_whitespace().nth(1) == Some("w")))
}

/// MPV-5.4 `_tb_line_still_wins`: legal, at least one ply, the end still won.
fn tb_line_still_wins(fen: &str, status: Status, line: &[&str], tables: Option<&ServerTables>) -> Result<bool> {
    let Some(fens) = walk_pv(fen, line, &mut Steps::unlimited())? else { return Ok(false) };
    if fens.len() < 2 {
        return Ok(false);
    }
    Ok(tables_status(tables, fens.last().unwrap()) == Some(status))
}

/// MPV-5.1 `materialise_won_line(pos, verify)`.  The walk is v1's
/// step-by-step one (`_materialise_stepwise`); v1's batched form writes the
/// same rows (its own tests check it), only ids would differ.
pub fn materialise_won_line(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    pos: PosId,
    verify: bool,
    tables: Option<&ServerTables>,
) -> Result<Materialised> {
    let _ = out;
    if !won_line_materialisable(g, pos) {
        return Ok(Materialised::default());
    }
    let owner = g.core(pos);
    let fen = g.fen(pos).unwrap_or_default();
    let line_text = won_line_text(g, pos);
    let line: Vec<String> = split_line(&line_text);
    let tb_line = owner.proof() == Proof::TbLine;
    if verify {
        let refs: Vec<&str> = line.iter().map(String::as_str).collect();
        let ok = if tb_line {
            tb_line_still_wins(&fen, owner.status(), &refs, tables)?
        } else {
            verify_mate_pv(&fen, &refs, owner.status() == Status::WhiteWin, &mut Steps::unlimited())?
        };
        if !ok {
            return Ok(Materialised { rejected: Some("witness-does-not-verify"), ..Materialised::default() });
        }
    }
    let grade = match owner.proof() {
        p @ (Proof::AndOr | Proof::Engine | Proof::TbLine) => p,
        _ => Proof::None,
    };
    let slack = owner.clock_slack;
    let mut report = Materialised::default();
    let mut node = pos;
    let mut node_fen = fen;
    for (index, uci) in line.iter().take(WON_LINE_MAX_PLIES).enumerate() {
        if !av2_chess::legal_moves(&node_fen)?.iter().any(|m| m == uci) {
            break;
        }
        let campaign = g.ext(node).map(|e| e.campaign).filter(|&c| c != 0);
        let np = NewPosition::from_fen(&av2_chess::apply_move(&node_fen, uci)?)?;
        let (child, _) = av2_expand::get_or_create_position(g, &np, campaign)?;
        // `Edge.objects.get_or_create(parent=node, move_uci=uci)`.
        let m = Move::parse(uci).map_err(|_| crate::DoorError::Expand(format!("move {uci}")))?;
        let mut edges: Vec<Edge> = Vec::new();
        g.children(node, &mut edges);
        if !edges.iter().any(|e| e.mv == m) {
            edges.push(Edge { child, mv: m });
            g.set_children(node, &edges)?;
            report.created_edges += 1;
        }
        report.plies += 1;
        let suffix: Vec<String> = line[index + 1..].to_vec();
        if close_link(g, env, owner.status(), child, &suffix, tb_line, grade, slack, tables)? {
            report.closed += 1;
            report.closed_keys.push(child);
        }
        node = child;
        node_fen = np.fen;
    }
    Ok(report)
}

/// MPV-5.3 `_close_won_line_link`: true when this call closed the link.
#[allow(clippy::too_many_arguments)]
fn close_link(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    status: Status,
    child: PosId,
    suffix: &[String],
    tb_line: bool,
    grade: Proof,
    slack: u8,
    tables: Option<&ServerTables>,
) -> Result<bool> {
    let mut closed = false;
    if tb_line && suffix.is_empty() && g.core(child).is_open() && close_tb_line_end(g, env, child, status, tables)? {
        closed = true;
    }
    if !suffix.is_empty() && g.core(child).is_open() {
        let mut c = g.core(child);
        c.set_status(status, Closure::MatePv, grade);
        c.mate_in = if tb_line { NO_MATE } else { suffix.len().min(u16::MAX as usize - 1) as u16 };
        c.best_move = mv(&suffix[0]);
        c.clock_slack = slack;
        g.put_core(child, c)?;
        crate::set_won_line(g, child, Some(&suffix.join(" ")))?;
        emit_closure(g, env, child, vec![]);
        closed = true;
    }
    Ok(closed)
}

/// MPV-5.4 `_close_tb_line_end`: the last node of a `TB_LINE` closes as `TB`
/// from the server's own tables (slack 0), only if they still give the
/// line's verdict.
fn close_tb_line_end(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    end: PosId,
    status: Status,
    tables: Option<&ServerTables>,
) -> Result<bool> {
    let fen = g.fen(end).unwrap_or_default();
    if tables_status(tables, &fen) != Some(status) {
        return Ok(false);
    }
    let mut c = g.core(end);
    c.set_status(status, Closure::Tb, c.proof());
    c.clock_slack = 0;
    let white = fen.split_whitespace().nth(1) == Some("w");
    let wdl = if (status == Status::WhiteWin) == white { 2 } else { -2 };
    if let Some(m) = tables.filter(|_| status != Status::Draw).and_then(|t| t.mate(&fen, wdl)) {
        c.mate_in = m;
    }
    g.put_core(end, c)?;
    emit_closure(
        g,
        env,
        end,
        vec![("dtz".into(), Value::Null), ("dtz_verified".into(), Value::Bool(false)), ("clock_slack".into(), Value::from(0))],
    );
    Ok(true)
}

/// The slack a chain hands down (for callers that want it as an option).
pub fn inherited_slack(g: &dyn GraphRead, pos: PosId) -> Option<u8> {
    slack_opt(g.core(pos).clock_slack)
}
