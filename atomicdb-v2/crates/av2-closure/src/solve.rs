//! Solver results, writer side (SOL-2.1 to SOL-2.5, SOL-3.4): what
//! `apply_solve_result` does to the tree once the certificate was verified
//! (or refused) by the preparers (`av2_prepare::solve`, survival: SOL-3).
//! The `SolveTask` row (state, outcome, telemetry, the duplicate check) is
//! the queue's; this module writes the positions and the events.
//!
//! The caller runs it with `ClimbEnv::attribution.source = SOLVE`
//! (`closure_attribution(CLOSURE_SOURCE_SOLVE)`): the closures of the
//! certificate and of the climb after it are the solver's.

use crate::revoke::revoke_closure;
use crate::{Out, Result, emit_closure, key_hex, obj, proof_json};
use av2_model::record::NO_SLACK;
use av2_model::{Closure, GraphWrite, PosId, Proof, Status};
use av2_prepare::solve::Report;
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::conv::closure_is_independent;
use serde_json::{Value, json};

/// What the preparers established about the submission.
#[derive(Clone, Debug, PartialEq)]
pub enum Verification {
    /// A `PROVED` whose SOLVE certificate replayed (SOL-1).
    Proof(Report),
    /// A `DISPROVED_WHITE_WIN` whose survival certificate verified (SOL-3):
    /// its report as v1 builds it (`root_tau`, `entry_clock`, `states`,
    /// `edges`, `reachable`, `positions`, `verifier`).
    Survival(Value),
    /// A `PROVED` or `DISPROVED_WHITE_WIN` that did not verify, or came
    /// without a certificate: v1's reason string.
    Rejected(String),
    /// `DISPROVED` or `UNKNOWN`: nothing to verify.
    None,
}

/// One solver result.
#[derive(Clone, Debug, PartialEq)]
pub struct SolveResult<'a> {
    pub task: u64,
    pub pos: PosId,
    /// The task's goal (`WHITE_WIN` or `BLACK_WIN`).
    pub goal: Status,
    /// `PROVED`, `DISPROVED`, `DISPROVED_WHITE_WIN` or `UNKNOWN`.
    pub outcome: &'a str,
    pub verification: Verification,
    /// `user.is_staff or username in ATOMICDB_TB_TRUSTED` (SOL-2.6).
    pub trusted_submitter: bool,
    pub machine: &'a str,
    pub certificate_bytes: usize,
    pub budget_stage: Value,
    /// The solver's own `elapsed_seconds`, clamped to [0, 86400].
    pub solver_seconds: f64,
    /// How long verification took (telemetry only; v1 measures it with the
    /// wall clock, so it is an input here).
    pub verify_seconds: f64,
}

/// v1's summary (without `dup`, which the queue answers).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SolveSummary {
    pub rejected: Option<String>,
    pub verified: bool,
    pub closed: bool,
    pub upgraded: bool,
    pub disputed: bool,
    pub certificate_nodes: u64,
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

/// SOL-2.1 `apply_solve_result`, the tree half.
pub fn apply_solve_result(g: &mut dyn GraphWrite, env: &mut ClimbEnv, out: &mut Out, r: &SolveResult) -> Result<SolveSummary> {
    let key = key_hex(g, r.pos);
    let mut s = SolveSummary::default();
    if let Verification::Rejected(reason) = &r.verification {
        let short: String = reason.chars().take(500).collect();
        out.event("SOLVE_REJECTED", json!({"task": r.task, "key": key, "reason": short, "machine": r.machine}));
        s.rejected = Some(reason.chars().take(200).collect());
        return Ok(s);
    }
    match &r.verification {
        Verification::Survival(rep) => {
            // SOL-3.4: never a closure.
            s.verified = true;
            out.event(
                "SURVIVE_VERIFIED",
                obj(vec![
                    ("task", json!(r.task)),
                    ("key", json!(key)),
                    ("seconds", json!(round4(r.verify_seconds))),
                    ("verifier", rep.get("verifier").cloned().unwrap_or_else(|| json!("reference"))),
                    ("tau", rep.get("root_tau").cloned().unwrap_or(Value::Null)),
                    ("entry_clock", rep.get("entry_clock").cloned().unwrap_or(Value::Null)),
                    ("states", rep.get("states").cloned().unwrap_or(Value::Null)),
                    ("edges", rep.get("edges").cloned().unwrap_or(Value::Null)),
                    ("reachable", rep.get("reachable").cloned().unwrap_or(Value::Null)),
                    ("positions", rep.get("positions").cloned().unwrap_or(json!(0))),
                    ("bytes", json!(r.certificate_bytes)),
                    ("stage", r.budget_stage.clone()),
                    ("solver_seconds", json!(r.solver_seconds)),
                ]),
            );
        }
        Verification::Proof(rep) => {
            s.verified = true;
            s.certificate_nodes = rep.nodes;
            out.event(
                "SOLVE_VERIFIED",
                json!({"task": r.task, "key": key, "seconds": round4(r.verify_seconds), "nodes": rep.nodes,
                       "depth": rep.depth, "bytes": r.certificate_bytes, "solver_seconds": r.solver_seconds}),
            );
            if g.core(r.pos).is_open() {
                s.closed = close_by_certificate(g, env, r, rep)?;
            } else {
                s.upgraded = upgrade_by_certificate(g, out, r, rep)?;
            }
        }
        _ if r.outcome == "DISPROVED" => {
            s.disputed = dispute_from_solver(g, env, out, r)?;
        }
        _ => {}
    }
    if s.verified || s.disputed {
        // SOL-2.5.
        climb(g, &[r.pos], &[r.pos], env)?;
    }
    Ok(s)
}

/// SOL-2.2 `_close_by_certificate`.
fn close_by_certificate(g: &mut dyn GraphWrite, env: &mut ClimbEnv, r: &SolveResult, rep: &Report) -> Result<bool> {
    let mut c = g.core(r.pos);
    if !c.is_open() {
        return Ok(false);
    }
    c.set_status(r.goal, Closure::Solve, Proof::AndOr);
    c.clock_slack = rep.clock_slack;
    g.put_core(r.pos, c)?;
    emit_closure(
        g,
        env,
        r.pos,
        vec![
            ("certificate_nodes".into(), json!(rep.nodes)),
            ("depth".into(), json!(rep.depth)),
            ("clock_slack".into(), json!(rep.clock_slack)),
            ("task".into(), json!(r.task)),
        ],
    );
    Ok(true)
}

/// SOL-2.3 `_upgrade_by_certificate`: the closure exists; only its proof
/// grade rises (and the slack takes the better of the two).
fn upgrade_by_certificate(g: &mut dyn GraphWrite, out: &mut Out, r: &SolveResult, rep: &Report) -> Result<bool> {
    let mut c = g.core(r.pos);
    if c.status() != r.goal || c.status() == Status::Unknown || c.proof() == Proof::AndOr {
        return Ok(false);
    }
    c.set_status(c.status(), c.closure(), Proof::AndOr);
    let stored = if c.clock_slack == NO_SLACK { 0 } else { c.clock_slack };
    c.clock_slack = stored.max(rep.clock_slack);
    g.put_core(r.pos, c)?;
    out.event(
        "PROOF_UPGRADED",
        json!({"key": key_hex(g, r.pos), "status": c.status().v1(), "closure": closure_json(c.closure()),
               "certificate_nodes": rep.nodes, "clock_slack": c.clock_slack, "task": r.task}),
    );
    Ok(true)
}

fn closure_json(c: Closure) -> Value {
    if c == Closure::None { Value::Null } else { json!(c.v1()) }
}

/// SOL-2.4 `_dispute_from_solver`.
fn dispute_from_solver(g: &mut dyn GraphWrite, env: &mut ClimbEnv, out: &mut Out, r: &SolveResult) -> Result<bool> {
    let c = g.core(r.pos);
    if c.status() != r.goal || c.status() == Status::Unknown {
        return Ok(false);
    }
    if closure_is_independent(&c) {
        return Ok(false);
    }
    out.event(
        "SOLVE_DISPUTE_SIGNAL",
        json!({"key": key_hex(g, r.pos), "status": c.status().v1(), "closure": closure_json(c.closure()),
               "proof": proof_json(c.proof()), "task": r.task, "trusted": r.trusted_submitter, "machine": r.machine}),
    );
    if !r.trusted_submitter {
        return Ok(false);
    }
    revoke_closure(g, env, out, r.pos, "solver-disproved-the-goal", true, true)?;
    Ok(true)
}
