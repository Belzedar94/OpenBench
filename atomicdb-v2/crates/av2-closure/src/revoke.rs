//! Revocation (REV-1.1 to REV-1.4, REV-3.1): withdraw a closure whose
//! evidence failed, and everything that stood on it, to a fixed point.

use crate::{DbEvent, Intent, Out, Result, key_hex, obj, won_line_text};
use av2_model::record::{NO_MATE, NO_SLACK};
use av2_model::{Closure, Edge, GraphWrite, Move, PosId, Proof, Status};
use av2_rules::cascade::{Env, backup_cascade};
use av2_rules::climb::ClimbEnv;
use av2_rules::conv::{closure_is_independent, stm_white};
use av2_rules::exact::backup_status;
use serde_json::{Value, json};
use std::collections::VecDeque;

/// `REVOKE_GUARD_LIMIT`.
pub const REVOKE_GUARD_LIMIT: u64 = 100_000;

/// What a revocation did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RevokeReport {
    /// In revocation order: the seed first, then its ancestors.
    pub revoked: Vec<PosId>,
    /// The seed was left open and its deep reanalysis was asked for
    /// (v1 returns the task id; the queue owns tasks in v2).
    pub requeued: bool,
}

/// REV-1.3 `_witness_runs_through`: a non-ANDOR `MATE_PV` link whose
/// witness's first move leads exactly to `child`.
pub fn witness_runs_through(g: &dyn av2_model::GraphRead, pos: PosId, child: Option<PosId>) -> bool {
    let core = g.core(pos);
    let line = won_line_text(g, pos);
    let Some(first) = line.split_whitespace().next() else { return false };
    let Some(child) = child else { return false };
    if core.closure() != Closure::MatePv || core.proof() == Proof::AndOr {
        return false;
    }
    let Ok(m) = Move::parse(first) else { return false };
    let mut edges = Vec::new();
    g.children(pos, &mut edges);
    edges.iter().any(|e| e.mv == m && e.child == child)
}

/// REV-1.2 `_clear_closure`: back to UNKNOWN; heuristic knowledge
/// (`eval_cp`, `backed_*`, `visits`, `best_move`) survives.  With
/// `mark_disputed` the proof becomes DISPUTED and the refuted witness stays.
pub fn clear_closure(g: &mut dyn GraphWrite, pos: PosId, mark_disputed: bool) -> Result<()> {
    let mut c = g.core(pos);
    c.set_status(Status::Unknown, Closure::None, if mark_disputed { Proof::Disputed } else { Proof::None });
    c.mate_in = NO_MATE;
    c.clock_slack = NO_SLACK;
    g.put_core(pos, c)?;
    if !mark_disputed {
        crate::set_won_line(g, pos, None)?;
    }
    Ok(())
}

/// REV-1.1 `revoke_closure(seed, reason, requeue, mark_disputed)`.
pub fn revoke_closure(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    seed: PosId,
    reason: &str,
    requeue: bool,
    mark_disputed: bool,
) -> Result<RevokeReport> {
    let mut revoked = Vec::new();
    let mut guard: u64 = 0;
    let mut pending: VecDeque<(PosId, Option<PosId>)> = VecDeque::new();
    pending.push_back((seed, None));
    let mut edges: Vec<Edge> = Vec::new();
    let mut parents = Vec::new();
    while guard < REVOKE_GUARD_LIMIT {
        let Some((key, via)) = pending.pop_front() else { break };
        guard += 1;
        if key.0 >= g.len() {
            continue;
        }
        let core = g.core(key);
        if core.status() == Status::Unknown {
            continue;
        }
        if key != seed {
            if core.closure() == Closure::Minimax {
                edges.clear();
                g.children(key, &mut edges);
                let statuses: Vec<Status> = edges.iter().map(|e| g.core(e.child).status()).collect();
                if backup_status(stm_white(&core), core.expanded(), &statuses) == core.status() {
                    continue;
                }
            } else if !witness_runs_through(g, key, via) {
                continue;
            }
        } else if closure_is_independent(&core) && core.closure() == Closure::Terminal {
            return Ok(RevokeReport::default());
        }
        clear_closure(g, key, mark_disputed && key == seed)?;
        revoked.push(key);
        parents.clear();
        g.parents(key, &mut parents);
        for &p in &parents {
            pending.push_back((p, Some(key)));
        }
    }
    if revoked.is_empty() {
        return Ok(RevokeReport::default());
    }
    // REV-1.4: the tombstones of the revoked positions and of their children
    // are the queue's (D5).
    let mut revive = revoked.clone();
    for &r in &revoked {
        edges.clear();
        g.children(r, &mut edges);
        revive.extend(edges.iter().map(|e| e.child));
    }
    revive.sort();
    revive.dedup();
    out.intents.push(Intent::Revive { positions: revive });
    {
        let mut e = Env { cfg: env.cfg, effects: &mut *env.effects, zeroing: &mut *env.zeroing, attribution: env.attribution };
        backup_cascade(g, &revoked, &mut e)?;
    }
    let mut requeued = false;
    if requeue && g.core(seed).status() == Status::Unknown {
        out.intents.push(Intent::DisputedReanalysis { pos: seed });
        requeued = true;
    }
    let chain: Vec<Value> = revoked.iter().take(64).map(|&k| Value::from(key_hex(g, k))).collect();
    out.events.push(DbEvent {
        kind: "CLOSURE_REVOKED",
        payload: obj(vec![
            ("key", json!(key_hex(g, seed))),
            ("reason", json!(if reason.is_empty() { "evidence-withdrawn" } else { reason })),
            ("chain", Value::Array(chain)),
            ("revoked", json!(revoked.len())),
            // v1: the number of tombstones lifted, and the requeued task id.
            // In v2 both live in the queue: `revived` is null, `requeued` a
            // boolean (see docs/stage-a.md).
            ("revived", Value::Null),
            ("requeued", json!(requeued)),
            ("truncated", json!(revoked.len() > 64)),
        ]),
    });
    if guard >= REVOKE_GUARD_LIMIT {
        out.event("REVOKE_GUARD", json!({"key": key_hex(g, seed), "iterations": guard, "remaining": pending.len()}));
    }
    Ok(RevokeReport { revoked, requeued })
}
