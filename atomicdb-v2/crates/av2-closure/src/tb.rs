//! Tablebase closures, writer side: TB-2.4 (`_apply_prepared_tb`) and the
//! plan of the TB sweep (TB-5.1 `close_queued_by_tables`).  Validation and
//! probes are preparers (`av2_prepare::tb`), routing is TB-2.5
//! (`av2_prepare::tb::route_landing`).

use crate::{Out, Result, emit_closure};
use av2_model::record::NO_SLACK;
use av2_model::{Closure, GraphRead, GraphWrite, Key, PosId, Status};
use av2_prepare::tb::{OWN_MEN, PreparedTb, ServerTables};
use av2_rules::climb::{ClimbEnv, ClimbReport, climb};
use av2_rules::effects::ClosureSource;
use av2_rules::exact::slack_from_dtz;
use serde_json::Value;

/// TB-2.4 `_apply_prepared_tb(key, prepared)`: close `pos` from a validated
/// table result, then climb from it (cascade, backed values).  False, with
/// nothing written, when the prepared result is not this position's, or the
/// position closed, changed or stopped being TB-shaped meanwhile.  `mate_in`
/// is written when the mate length tables hold the position; proof, `won_line`
/// and `best_move` are not touched.
pub fn apply_prepared_tb(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    pos: PosId,
    prepared: &PreparedTb,
) -> Result<Option<ClimbReport>> {
    let _ = out;
    let Some(fen) = g.fen(pos) else { return Ok(None) };
    if Key::of_canonical_fen(&fen) != prepared.key {
        return Ok(None);
    }
    let mut c = g.core(pos);
    if !c.is_open() || fen != prepared.fen || !av2_chess::tb_applicable(&fen, if prepared.own { OWN_MEN } else { 6 }) {
        return Ok(None);
    }
    let stm_white = fen.split_whitespace().nth(1) == Some("w");
    let status = av2_chess::wdl_to_status(prepared.wdl, stm_white);
    c.set_status(status, Closure::Tb, c.proof());
    c.clock_slack = if status == Status::Draw { NO_SLACK } else { slack_from_dtz(prepared.dtz) };
    if let Some(m) = prepared.mate {
        c.mate_in = m;
    }
    g.put_core(pos, c)?;
    let slack = if c.clock_slack == NO_SLACK { Value::Null } else { Value::from(c.clock_slack) };
    let mut extra = vec![
        ("dtz".into(), prepared.dtz.map(Value::from).unwrap_or(Value::Null)),
        ("dtz_verified".into(), Value::Bool(prepared.dtz_verified)),
        ("clock_slack".into(), slack),
    ];
    if prepared.own {
        extra.push(("own_tables".into(), Value::Bool(true)));
    }
    emit_closure(g, env, pos, extra);
    Ok(Some(climb(g, &[pos], &[pos], env)?))
}

/// Write the tables' mate lengths to positions already closed by the tables,
/// then climb from the ones that changed.  Returns how many did.
pub fn write_lengths(g: &mut dyn GraphWrite, env: &mut ClimbEnv, rows: &[(PosId, u16)]) -> Result<u64> {
    let mut changed = Vec::new();
    for &(pos, mate) in rows {
        let mut c = g.core(pos);
        if c.closure() == Closure::Tb && matches!(c.status(), Status::WhiteWin | Status::BlackWin) && c.mate_in != mate {
            c.mate_in = mate;
            g.put_core(pos, c)?;
            changed.push(pos);
        }
    }
    if !changed.is_empty() {
        climb(g, &changed, &changed, env)?;
    }
    Ok(changed.len() as u64)
}

/// One PENDING task, as the queue lists them for the sweep (task id order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingTask {
    pub task: u64,
    pub pos: PosId,
    pub source: ClosureSource,
}

/// One position the sweep closes: its prepared result, the attribution of
/// its first task, and every task on it (whose requesters v1 notifies).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepItem {
    pub pos: PosId,
    pub prepared: PreparedTb,
    pub source: ClosureSource,
    pub tasks: Vec<u64>,
}

/// `TB_SWEEP_LIMIT`.
pub const TB_SWEEP_LIMIT: usize = 200;
/// `TB_SWEEP_SECONDS` (the sweep's period; a queue `Tick` concern).
pub const TB_SWEEP_SECONDS: u64 = 30;

/// TB-5.1, the read half: the PENDING tasks of open positions in task id
/// order; the first `TB_SWEEP_LIMIT` distinct positions the server's tables
/// cover (all their tasks kept); each one validated
/// (`prepare_server_tb_closure`).  The writer then applies each item, in
/// order, with [`apply_prepared_tb`] under `ClosureSource` = `item.source`,
/// and notifies the requesters of `item.tasks`.
pub fn plan_tb_sweep(
    g: &dyn GraphRead,
    pending: &[PendingTask],
    tables: &ServerTables,
    events: &mut Vec<av2_prepare::Event>,
) -> Vec<SweepItem> {
    let mut order: Vec<PosId> = Vec::new();
    let mut by_pos: std::collections::HashMap<PosId, (ClosureSource, Vec<u64>)> = std::collections::HashMap::new();
    for t in pending {
        if t.pos.0 >= g.len() || !g.core(t.pos).is_open() {
            continue;
        }
        if let Some(e) = by_pos.get_mut(&t.pos) {
            e.1.push(t.task);
            continue;
        }
        if order.len() >= TB_SWEEP_LIMIT {
            continue;
        }
        let Some(fen) = g.fen(t.pos) else { continue };
        if !tables.covers(&fen) {
            continue;
        }
        order.push(t.pos);
        by_pos.insert(t.pos, (t.source, vec![t.task]));
    }
    let mut items = Vec::new();
    for pos in order {
        let fen = g.fen(pos).unwrap_or_default();
        if let Some(prepared) = tables.prepare_server_tb_closure(&fen, true, events) {
            let (source, tasks) = by_pos.remove(&pos).unwrap_or_default();
            items.push(SweepItem { pos, prepared, source, tasks });
        }
    }
    items
}
