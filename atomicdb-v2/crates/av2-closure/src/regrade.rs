//! CMD-1..CMD-3: what the commands that rewrite proofs do to the tree, as
//! writer inputs (v2 has no management command writing the store; a
//! preparer or tool runs the expensive part and sends the verdict).
//!
//! - CMD-1 `verify_mates`: the tool proves each `MATE_PV` without a proof
//!   (`prove_forced_mate(fen, winner, len(hint) + 2, --budget-positions
//!   (200,000), hint)`, no deadline) in `(Length(won_line), key)` order and
//!   sends one [`MateRegrade`] per row with [`RegradeKind::VerifyMates`]; at
//!   the end of the pass the writer cascades from [`mate_proof_seeds`].
//! - CMD-2 `recertify_mates`: the same over `proof = ENGINE` rows with
//!   [`RegradeKind::Recertify`] (budget [`budget_for_witness`], skip by
//!   history [`already_certified_budget`] over the key's `MATE_RECERTIFIED`
//!   facts, witnesses recovered from the analysis with [`recover_witness`]);
//!   an unrecoverable row is withdrawn with
//!   `revoke_closure(reason = "mate-witness-unrecoverable")` when asked.
//! - CMD-3 `verify_certificate`: the tool replays a stored certificate
//!   (`av2_prepare::solve`); a failure is [`certificate_rejected`] (the
//!   task's `verified`/`reject_reason` are the queue's), `--close` is
//!   [`close_by_stored_certificate`].
//! - CMD-4 is the DTM port's, CMD-5 (`materialise_won_line`) is
//!   [`crate::chain`].
//!
//! The commands' compare-and-swap (`UPDATE ... WHERE` the row is still what
//! was proved) is a check against the snapshot the tool read; the FEN check
//! is implicit (a position id never changes FEN).  The writer applies each
//! input's intents before the next one (a reanalysis asked by one
//! revocation is absorbed by a later closure, as in v1).  Checked against
//! v1's own commands on 70 random graphs (`tests/v1diff_certs_graph.rs`).

use crate::revoke::{RevokeReport, revoke_closure};
use crate::{Out, Result, key_hex, obj, won_line_text};
use av2_model::{Closure, GraphRead, GraphWrite, PosId, Proof, Status};
use av2_prepare::solve::Report;
use av2_rules::cascade::{Env, backup_cascade};
use av2_rules::climb::{ClimbEnv, climb};
use serde_json::{Value, json};

/// `recertify_mates.RECERTIFY_SHORT_PLIES`.
pub const RECERTIFY_SHORT_PLIES: usize = 20;
/// `recertify_mates.RECERTIFY_SHORT_BUDGET`.
pub const RECERTIFY_SHORT_BUDGET: u64 = 2_000_000;
/// `recertify_mates.RECERTIFY_LONG_BUDGET`.
pub const RECERTIFY_LONG_BUDGET: u64 = 20_000_000;
/// `verify_mates --budget-positions` default.
pub const VERIFY_MATES_BUDGET: u64 = 200_000;

/// The verdict of `prove_forced_mate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MateVerdict {
    Proven,
    Inconclusive,
    NoMate,
}

impl MateVerdict {
    pub fn v1(self) -> &'static str {
        match self {
            MateVerdict::Proven => "PROVEN",
            MateVerdict::Inconclusive => "INCONCLUSIVE",
            MateVerdict::NoMate => "NO_MATE",
        }
    }
}

/// The row as the tool read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub closure: Closure,
    pub status: Status,
    pub proof: Proof,
    /// `won_line` (empty for NULL); `verify_mates` requires it unchanged.
    pub won_line: String,
}

impl Snapshot {
    pub fn of(g: &dyn GraphRead, pos: PosId) -> Snapshot {
        let c = g.core(pos);
        Snapshot { closure: c.closure(), status: c.status(), proof: c.proof(), won_line: won_line_text(g, pos) }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegradeKind {
    /// CMD-1 (the snapshot's proof is NULL).
    VerifyMates,
    /// CMD-2 (the snapshot's proof is `ENGINE`, or NULL for a recovered
    /// witness, which is written with `mate_in = len`).
    Recertify { budget: u64, recovered: Option<Vec<String>> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MateRegrade {
    pub pos: PosId,
    pub snapshot: Snapshot,
    pub verdict: MateVerdict,
    /// `len(hint) + 2`.
    pub max_plies: u64,
    pub kind: RegradeKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegradeOutcome {
    /// The row changed since the proof (`SKIPPED`).
    Skipped,
    /// The proof column was written.
    Graded(Proof),
    /// Refuted: the closure was withdrawn.
    Revoked(RevokeReport),
}

fn matches(g: &dyn GraphRead, pos: PosId, s: &Snapshot, check_line: bool) -> bool {
    let c = g.core(pos);
    c.closure() == s.closure && c.status() == s.status && c.proof() == s.proof && (!check_line || won_line_text(g, pos) == s.won_line)
}

fn closure_json(c: Closure) -> Value {
    if c == Closure::None { Value::Null } else { json!(c.v1()) }
}

/// One verdict of CMD-1 or CMD-2, applied as the command does.
pub fn apply_mate_regrade(g: &mut dyn GraphWrite, env: &mut ClimbEnv, out: &mut Out, r: &MateRegrade) -> Result<RegradeOutcome> {
    let s = &r.snapshot;
    let key = key_hex(g, r.pos);
    match &r.kind {
        RegradeKind::VerifyMates => {
            if s.proof != Proof::None || !matches(g, r.pos, s, true) {
                return Ok(RegradeOutcome::Skipped);
            }
            let proof = match r.verdict {
                MateVerdict::Proven => Proof::AndOr,
                MateVerdict::Inconclusive => Proof::Engine,
                MateVerdict::NoMate => Proof::Disputed,
            };
            let mut c = g.core(r.pos);
            c.set_status(c.status(), c.closure(), proof);
            g.put_core(r.pos, c)?;
            if proof != Proof::Disputed {
                return Ok(RegradeOutcome::Graded(proof));
            }
            out.event(
                "MATE_PROOF_DISPUTED",
                obj(vec![
                    ("key", json!(key)),
                    ("status", json!(s.status.v1())),
                    ("closure", closure_json(s.closure)),
                    ("max_plies", json!(r.max_plies)),
                ]),
            );
            let rep = revoke_closure(g, env, out, r.pos, "mate-witness-refuted", true, true)?;
            Ok(RegradeOutcome::Revoked(rep))
        }
        RegradeKind::Recertify { budget, recovered } => {
            if !matches(g, r.pos, s, false) {
                return Ok(RegradeOutcome::Skipped);
            }
            let recertified = |out: &mut Out| {
                out.event("MATE_RECERTIFIED", obj(vec![("key", json!(key)), ("budget", json!(budget)), ("verdict", json!(r.verdict.v1()))]))
            };
            if r.verdict == MateVerdict::NoMate {
                out.event(
                    "MATE_PROOF_DISPUTED",
                    obj(vec![
                        ("key", json!(key)),
                        ("status", json!(s.status.v1())),
                        ("closure", closure_json(s.closure)),
                        ("max_plies", json!(r.max_plies)),
                        ("budget", json!(budget)),
                        ("source", json!("recertify_mates")),
                    ]),
                );
                let rep = revoke_closure(g, env, out, r.pos, "mate-witness-refuted", true, true)?;
                recertified(out);
                return Ok(RegradeOutcome::Revoked(rep));
            }
            let proof = if r.verdict == MateVerdict::Proven { Proof::AndOr } else { Proof::Engine };
            let mut c = g.core(r.pos);
            c.set_status(c.status(), c.closure(), proof);
            if let Some(line) = recovered {
                c.mate_in = av2_rules::conv::store_mate(Some(line.len() as i64));
                crate::set_won_line(g, r.pos, Some(&line.join(" ")))?;
            }
            g.put_core(r.pos, c)?;
            recertified(out);
            if proof == Proof::AndOr {
                let mut e = Env { cfg: env.cfg, effects: &mut *env.effects, zeroing: &mut *env.zeroing, attribution: env.attribution };
                backup_cascade(g, &[r.pos], &mut e)?;
            }
            Ok(RegradeOutcome::Graded(proof))
        }
    }
}

/// The final phase of `verify_mates`: every `MATE_PV` with proof `ANDOR`,
/// `ENGINE` or `DISPUTED`, in id order (v1: an unordered query), as cascade
/// seeds.
pub fn mate_proof_seeds(g: &dyn GraphRead) -> Vec<PosId> {
    (0..g.len())
        .map(PosId)
        .filter(|&id| {
            let c = g.core(id);
            c.closure() == Closure::MatePv && matches!(c.proof(), Proof::AndOr | Proof::Engine | Proof::Disputed)
        })
        .collect()
}

/// The rows a pass works on, in the command's order: `MATE_PV` with the
/// given proof and a non-empty witness, by `(Length(won_line), key)`.
pub fn regrade_candidates(g: &dyn GraphRead, proof: Proof) -> Vec<PosId> {
    let mut v: Vec<(usize, String, PosId)> = (0..g.len())
        .map(PosId)
        .filter_map(|id| {
            let c = g.core(id);
            if c.closure() != Closure::MatePv || c.proof() != proof {
                return None;
            }
            let w = won_line_text(g, id);
            (!w.is_empty()).then(|| (w.chars().count(), key_hex(g, id), id))
        })
        .collect();
    v.sort();
    v.into_iter().map(|t| t.2).collect()
}

/// `budget_for_witness(plies, override)`.
pub fn budget_for_witness(witness_plies: usize, override_budget: Option<u64>) -> u64 {
    if let Some(b) = override_budget {
        return b;
    }
    if witness_plies <= RECERTIFY_SHORT_PLIES { RECERTIFY_SHORT_BUDGET } else { RECERTIFY_LONG_BUDGET }
}

/// `_already_certified_budget(key)`: the largest `budget` of the key's
/// `MATE_RECERTIFIED` payloads (`int(payload.get('budget') or 0)`, unreadable
/// ones skipped).
pub fn already_certified_budget<'a>(payloads: impl IntoIterator<Item = &'a Value>) -> i64 {
    let mut spent = 0i64;
    for p in payloads {
        let v = match p.get("budget") {
            None | Some(Value::Null) => Some(0),
            Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Some(Value::Bool(x)) => Some(*x as i64),
            Some(Value::String(s)) if s.is_empty() => Some(0),
            Some(Value::String(s)) => av2_prepare::py::int(s).map(|v| v.clamp(i64::MIN as i128, i64::MAX as i128) as i64),
            _ => None,
        };
        if let Some(v) = v {
            spent = spent.max(v);
        }
    }
    spent
}

/// `recover_witness(fen, status, last_analysis)`: the shortest mate line of
/// the closure's sign in the position's own analysis that `verify_mate_pv`
/// still accepts (`verify(pv, winner_white)` is MPV-1.1, e.g.
/// `av2_chess::mate::verify_mate_pv` with an unlimited budget; an error
/// counts as a refusal).
pub fn recover_witness(status: Status, last_analysis: &Value, mut verify: impl FnMut(&[String], bool) -> bool) -> Option<Vec<String>> {
    let lines = last_analysis.as_array()?;
    let winner_white = status == Status::WhiteWin;
    let mut candidates: Vec<Vec<String>> = Vec::new();
    for line in lines {
        let Some(obj) = line.as_object() else { continue };
        let mate = match obj.get("mate") {
            None | Some(Value::Null) => continue,
            Some(m) => m,
        };
        let Some(pv) = obj.get("pv").and_then(|p| p.as_array()) else { continue };
        if pv.is_empty() {
            continue;
        }
        // A non-number `mate` raises TypeError in v1 (`mate > 0`, not
        // caught); the worker only writes ints.  Skipped here.
        let positive = match mate {
            Value::Number(n) => n.as_f64().map(|f| f > 0.0),
            Value::Bool(b) => Some(*b),
            _ => None,
        };
        let Some(positive) = positive else { continue };
        if positive != winner_white {
            continue;
        }
        let moves: Option<Vec<String>> = pv.iter().map(|m| m.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect();
        let Some(moves) = moves else { continue };
        candidates.push(moves);
    }
    candidates.sort_by_key(|c| c.len());
    candidates.into_iter().find(|pv| verify(pv, winner_white))
}

/// CMD-3: a stored certificate that no longer verifies (`SOLVE_REJECTED`
/// with `source = verify_certificate`; the task's `verified = False` and
/// `reject_reason` are the queue's).
pub fn certificate_rejected(g: &dyn GraphRead, out: &mut Out, task: u64, pos: PosId, reason: &str) {
    let short: String = reason.chars().take(500).collect();
    out.event(
        "SOLVE_REJECTED",
        obj(vec![
            ("task", json!(task)),
            ("key", json!(key_hex(g, pos))),
            ("reason", json!(short)),
            ("source", json!("verify_certificate")),
        ]),
    );
}

/// CMD-3 `--close`: a still-open position closes by its stored certificate
/// (SOL-2.2), then `backup_cascade` and `backup_backed_evals` from it.
pub fn close_by_stored_certificate(
    g: &mut dyn GraphWrite,
    env: &mut ClimbEnv,
    task: u64,
    pos: PosId,
    goal: Status,
    rep: &Report,
) -> Result<bool> {
    if !g.core(pos).is_open() {
        return Ok(false);
    }
    let closed = crate::solve::close_by_certificate(g, env, task, pos, goal, rep)?;
    if closed {
        climb(g, &[pos], &[pos], env)?;
    }
    Ok(closed)
}
