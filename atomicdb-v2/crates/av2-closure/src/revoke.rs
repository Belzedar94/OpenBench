//! Revocation (REV-1.1 to REV-1.4, REV-3.1): withdraw a closure whose
//! evidence failed, and everything that stood on it, to a fixed point.
//!
//! `revoke_closure(seed)` withdraws the seed's closure because the caller says
//! its evidence failed, then walks up first in first out: a `MINIMAX`
//! ancestor falls when `backup_status` over its children's raw statuses no
//! longer gives its status; any other ancestor falls only when its own
//! witness runs through the child just revoked (a chain link, REV-1.3).  Then
//! the tombstones of what reopened are lifted (REV-1.4, the queue's), the
//! cascade re-closes whatever still holds (`backup_cascade(revoked)`), and the
//! seed, if still open, gets the maximum-budget reanalysis (REV-3.1, the
//! queue's).
//!
//! **Ported as is (owner, 28-Nov):** the keep test reads raw child statuses
//! while the re-closing cascade applies the fresh-context rule, so a revoked
//! `MINIMAX` ancestor can stay open where the keep test would have kept it.
//!
//! Order (D3): parents are queued in the graph's parent-list order (v1:
//! database order of `Edge(child=pos)`), once per edge as v1 lists them (a
//! parent with two moves into the revoked child is queued twice, the copies
//! next to each other).  Revocation is monotone, so the set revoked does not
//! depend on the order; the order of `revoked` (the event's `chain`) and the
//! guard's count do.
//!
//! The two numbers of `CLOSURE_REVOKED` that live in the queue (`revived`,
//! the tombstones lifted; `requeued`, the reanalysis task id) are written as
//! `null` and `true`/`false` by the door; the writer, which applies the
//! intents, fills them in with [`settle_revocation_event`] (v1's payload).
//! Checked against v1's own `revoke_closure` on 121 random graphs
//! (`tests/v1diff_certs_graph.rs`).

use crate::{DbEvent, Intent, Out, Result, key_hex, obj, won_line_text};
use av2_model::record::{NO_MATE, NO_SLACK};
use av2_model::{Closure, Edge, GraphWrite, PosId, Proof, Status};
use av2_rules::cascade::{Env, backup_cascade};
use av2_rules::climb::ClimbEnv;
use av2_rules::conv::{closure_is_independent, stm_white};
use av2_rules::exact::backup_status;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};

/// `REVOKE_GUARD_LIMIT`.
pub const REVOKE_GUARD_LIMIT: u64 = 100_000;
/// `CLOSURE_REVOKED` lists at most this many keys (`chain`).
pub const CHAIN_KEYS: usize = 64;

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
/// witness's first move (compared as text, as v1 filters `move_uci`) leads
/// exactly to `child`.
pub fn witness_runs_through(g: &dyn av2_model::GraphRead, pos: PosId, child: Option<PosId>) -> bool {
    let core = g.core(pos);
    let line = won_line_text(g, pos);
    let Some(first) = line.split_whitespace().next() else { return false };
    let Some(child) = child else { return false };
    if core.closure() != Closure::MatePv || core.proof() == Proof::AndOr {
        return false;
    }
    let mut edges = Vec::new();
    g.children(pos, &mut edges);
    edges.iter().any(|e| e.child == child && e.mv.to_uci() == first)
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
    revoke_closure_guarded(g, env, out, seed, reason, requeue, mark_disputed, REVOKE_GUARD_LIMIT)
}

/// [`revoke_closure`] with another guard limit (tests).
#[allow(clippy::too_many_arguments)]
pub fn revoke_closure_guarded(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    out: &mut Out,
    seed: PosId,
    reason: &str,
    requeue: bool,
    mark_disputed: bool,
    guard_limit: u64,
) -> Result<RevokeReport> {
    let mut revoked = Vec::new();
    let mut guard: u64 = 0;
    let mut pending: VecDeque<(PosId, Option<PosId>)> = VecDeque::new();
    pending.push_back((seed, None));
    let mut edges: Vec<Edge> = Vec::new();
    let mut parents = Vec::new();
    while !pending.is_empty() && guard < guard_limit {
        let (key, via) = pending.pop_front().unwrap();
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
            // v1 lists the parent once per edge into the child.
            edges.clear();
            g.children(p, &mut edges);
            let n = edges.iter().filter(|e| e.child == key).count().max(1);
            for _ in 0..n {
                pending.push_back((p, Some(key)));
            }
        }
    }
    if revoked.is_empty() {
        return Ok(RevokeReport::default());
    }
    // REV-1.4: v1 updates the revoked keys, then their children (one level);
    // the tombstones are the queue's (D5).
    let mut revive: Vec<PosId> = Vec::new();
    let mut seen: HashSet<PosId> = HashSet::new();
    for &r in &revoked {
        if seen.insert(r) {
            revive.push(r);
        }
    }
    for &r in &revoked {
        edges.clear();
        g.children(r, &mut edges);
        for e in &edges {
            if seen.insert(e.child) {
                revive.push(e.child);
            }
        }
    }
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
    let chain: Vec<Value> = revoked.iter().take(CHAIN_KEYS).map(|&k| Value::from(key_hex(g, k))).collect();
    out.events.push(DbEvent {
        kind: "CLOSURE_REVOKED",
        payload: obj(vec![
            ("key", json!(key_hex(g, seed))),
            ("reason", json!(if reason.is_empty() { "evidence-withdrawn" } else { reason })),
            ("chain", Value::Array(chain)),
            ("revoked", json!(revoked.len())),
            // The queue's numbers: see `settle_revocation_event`.
            ("revived", Value::Null),
            ("requeued", json!(requeued)),
            ("truncated", json!(revoked.len() > CHAIN_KEYS)),
        ]),
    });
    if guard >= guard_limit {
        out.event("REVOKE_GUARD", json!({"key": key_hex(g, seed), "iterations": guard, "remaining": pending.len()}));
    }
    Ok(RevokeReport { revoked, requeued })
}

/// The writer's half of `CLOSURE_REVOKED`: once it has applied the
/// revocation's intents (`Revive`: `revived` = how many of those positions
/// were tombstones; `DisputedReanalysis`: the task id it created or raised),
/// it writes v1's numbers into the last `CLOSURE_REVOKED` event of `out`.
pub fn settle_revocation_event(out: &mut Out, revived: u64, requeued_task: Option<u64>) {
    if let Some(e) = out.events.iter_mut().rev().find(|e| e.kind == "CLOSURE_REVOKED")
        && let Some(o) = e.payload.as_object_mut()
    {
        o.insert("revived".into(), json!(revived));
        o.insert("requeued".into(), json!(requeued_task));
    }
}

// ---------------------------------------------------------------- REV-3.1

/// `ingest.BUDGET_LADDER[-1]`.
pub const DISPUTED_BUDGET: u64 = 2_000_000_000;
/// `ingest.DEPTH_MULTIPV`.
pub const DEPTH_MULTIPV: u32 = 2;

/// What `_queue_disputed_reanalysis` does to the task model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reanalysis {
    /// The position's PENDING task with the highest generation: budget
    /// raised to at least 2,000,000,000, `multipv = 2` (never rate-limited,
    /// no floor or interior cap).
    Raise { task: u64, budget: u64, multipv: u32 },
    /// A new `AnalysisTask(generation, budget, multipv, source = AUTO)`.
    Create { generation: i32, budget: u64, multipv: u32 },
}

/// REV-3.1, the rule the queue applies for `Intent::DisputedReanalysis`:
/// `pending` is the position's PENDING task with the highest generation
/// (`(id, budget)`), `generations` every generation it has a task for.
pub fn plan_disputed_reanalysis(pending: Option<(u64, u64)>, visits: i32, generations: &std::collections::BTreeSet<i32>) -> Reanalysis {
    if let Some((task, budget)) = pending {
        return Reanalysis::Raise { task, budget: budget.max(DISPUTED_BUDGET), multipv: DEPTH_MULTIPV };
    }
    let mut generation = visits.max(0);
    while generations.contains(&generation) {
        generation += 1;
    }
    Reanalysis::Create { generation, budget: DISPUTED_BUDGET, multipv: DEPTH_MULTIPV }
}
