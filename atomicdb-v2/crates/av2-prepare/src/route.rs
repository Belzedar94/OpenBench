//! TB-2.5: how `apply_job` routes a delivered search before the landing
//! transaction (rules-spec section 2.1 steps 1 to 3).

use crate::Event;
use crate::mate::{Prepared, prepare_mate_proofs};
use crate::tb::{PreparedTb, ServerTables, Submitter};
use av2_chess::Result;
use serde_json::Value;

/// What the landing does with a delivered search.
#[derive(Clone, Debug, PartialEq)]
pub enum Routed {
    /// The payload carried a worker table result (`tb_wdl`): its validation
    /// (TB-2.2).  `None`: rejected; the job ends `tb_rejected` and **none of
    /// the search's lines are ingested** (no eval, no seeds, no mate
    /// closures), no engine time is credited.  `Some`: TB-2.4 closes it.
    WorkerTb(Option<PreparedTb>),
    /// The server's own tables cover the position (TB-2.3): TB-2.4 closes
    /// it and the search's lines are ignored.
    ServerTb(PreparedTb),
    /// An ordinary landing: the lines on the stored scale (SB-6) and their
    /// mate proofs (MPV-2.4).
    Lines { lines: Vec<Value>, prepared: Prepared },
}

/// `apply_job`'s preparation: `fen` and `open` are the position's stored
/// canonical FEN and status; `tb_wdl`/`tb_dtz` the payload's fields (absent
/// = `None`); `steps` the mate-proof budget (`ONLINE_MATE_PROOF_STEPS`).
#[allow(clippy::too_many_arguments)]
pub fn route_landing(
    fen: &str,
    open: bool,
    tb_wdl: Option<&Value>,
    tb_dtz: Option<&Value>,
    submitter: Option<&Submitter>,
    lines: &[Value],
    tables: Option<&ServerTables>,
    steps: Option<u64>,
    events: &mut Vec<Event>,
) -> Result<Routed> {
    if let Some(wdl) = tb_wdl.filter(|w| !w.is_null()) {
        let prepared = tables.and_then(|t| t.prepare_tb_closure(fen, open, wdl, submitter, tb_dtz, events));
        return Ok(Routed::WorkerTb(prepared));
    }
    if let Some(t) = tables
        && let Some(p) = t.prepare_server_tb_closure(fen, open, events)
    {
        return Ok(Routed::ServerTb(p));
    }
    let stm_white = fen.split_whitespace().nth(1) == Some("w");
    let normalised = av2_rules::bands::normalize_lines(&Value::Array(lines.to_vec()), stm_white);
    let lines = normalised.as_array().cloned().unwrap_or_default();
    let mut prepared = prepare_mate_proofs(fen, &lines, av2_chess::mate::PROOF_BUDGET_POSITIONS, steps, tables)?;
    events.append(&mut prepared.events);
    Ok(Routed::Lines { lines, prepared })
}
