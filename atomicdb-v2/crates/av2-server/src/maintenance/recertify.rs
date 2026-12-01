//! CMD-2 `recertify_mates`, v1's crontab line at 03:10 UTC (under `flock`):
//! re-prove the `MATE_PV` closures with `proof = ENGINE` (and, with
//! `include_missing`, the unwitnessed ones) with the witness-length-tiered
//! budget, grade what it proves and revoke what it refutes.
//!
//! The expensive part runs here, on the job's thread, against a snapshot of
//! the row read from the store (`prove_forced_mate(fen, winner, len(hint) +
//! 2, budget, hint)`, no deadline); the verdict goes to the writer as a
//! [`MaintInput::Regrade`], which applies it only if the row is still the
//! snapshot (the command's compare-and-swap, `av2_closure::regrade`).
//!
//! Selection as v1: `(Length(won_line), key)` order, the positions the fleet
//! already has a live debt solve task for left out, a key skipped when its
//! `MATE_RECERTIFIED` history (the event log) already spent the budget.
//! Without an event log (no `--meta`) the history is this process's own.

use super::{Ctx, MaintInput, MaintOutput, hex_of, read};
use av2_closure::regrade::{
    MateRegrade, MateVerdict, RegradeKind, RegradeOutcome, Snapshot, already_certified_budget, budget_for_witness, recover_witness,
};
use av2_model::{Closure, GraphRead, PosId, Proof, Status};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

pub const RECERTIFIED_EVENT: &str = "MATE_RECERTIFIED";

/// `prove_forced_mate(fen, winner_white, max_plies, budget_positions, hint)`.
pub type Prover = Arc<dyn Fn(&str, bool, u32, u64, &[&str]) -> Result<MateVerdict, String> + Send + Sync>;

/// v1's prover (MPV-2.1), unlimited steps.
pub fn engine_prover() -> Prover {
    Arc::new(|fen, winner_white, max_plies, budget, hint| {
        use av2_chess::mate::{Steps, Verdict, prove_forced_mate};
        let p = prove_forced_mate(fen, winner_white, max_plies, budget, hint, false, &mut Steps::unlimited()).map_err(|e| e.to_string())?;
        Ok(match p.verdict {
            Verdict::Proven => MateVerdict::Proven,
            Verdict::NoMate => MateVerdict::NoMate,
            Verdict::Inconclusive => MateVerdict::Inconclusive,
        })
    })
}

/// The command's options (the cron line passes none).
#[derive(Clone, Debug, Default)]
pub struct RecertifyConfig {
    pub budget_positions: Option<u64>,
    pub limit: Option<u64>,
    pub include_missing: bool,
    pub revoke_unwitnessed: bool,
    pub force: bool,
    pub dry_run: bool,
}

pub struct Recertify {
    pub cfg: RecertifyConfig,
    prover: Prover,
    /// Budgets spent by this process, per key (the history when there is
    /// no event log; merged with the log's otherwise).
    spent: HashMap<String, i64>,
}

const COUNTS: [&str; 7] = ["ANDOR", "ENGINE", "REVOKED", "RECOVERED", "UNWITNESSED", "SKIPPED", "ERROR"];

struct Row {
    fen: String,
    hex: String,
    snapshot: Snapshot,
    analysis: Option<Value>,
}

fn row_of(g: &dyn GraphRead, pos: PosId) -> Row {
    let analysis = g.ext(pos).and_then(|e| g.blob(e.analysis)).and_then(|b| serde_json::from_slice(&b).ok());
    Row { fen: g.fen(pos).unwrap_or_default(), hex: hex_of(g, pos), snapshot: Snapshot::of(g, pos), analysis }
}

/// `_next_batch`'s selection, the whole of it: `MATE_PV`, proof `ENGINE`, a
/// witness, the fleet's debt left out, in `(Length(won_line), key)` order
/// (`av2_closure::regrade::regrade_candidates`, read in short windows).
pub fn engine_candidates(host: &dyn super::Host, fleet: &HashSet<u64>) -> Vec<PosId> {
    let mut v: Vec<(usize, String, PosId)> = super::scan(host, 0, u64::MAX, |g, id| {
        let c = g.core(id);
        if c.closure() != Closure::MatePv || c.proof() != Proof::Engine || fleet.contains(&id.0) {
            return None;
        }
        let w = av2_closure::won_line_text(g, id);
        (!w.is_empty()).then(|| (w.chars().count(), hex_of(g, id), id))
    });
    v.sort();
    v.into_iter().map(|t| t.2).collect()
}

/// `_unwitnessed`: `MATE_PV`, proof NULL, no witness, in key order.
pub fn unwitnessed_candidates(host: &dyn super::Host) -> Vec<PosId> {
    let mut v: Vec<(String, PosId)> = super::scan(host, 0, u64::MAX, |g, id| {
        let c = g.core(id);
        (c.closure() == Closure::MatePv && c.proof() == Proof::None && av2_closure::won_line_text(g, id).is_empty())
            .then(|| (hex_of(g, id), id))
    });
    v.sort();
    v.into_iter().map(|t| t.1).collect()
}

impl Recertify {
    pub fn new(cfg: RecertifyConfig, prover: Prover) -> Recertify {
        Recertify { cfg, prover, spent: HashMap::new() }
    }

    fn already(&self, ctx: &Ctx, hex: &str) -> Result<i64, String> {
        let mut spent = self.spent.get(hex).copied().unwrap_or(0);
        if let Some(log) = ctx.host.log() {
            let payloads = log.payloads_for_key(RECERTIFIED_EVENT, hex)?;
            spent = spent.max(already_certified_budget(payloads.iter()));
        }
        Ok(spent)
    }

    /// Prove, then hand the verdict to the writer.  `None` when the row was
    /// skipped (changed meanwhile) or the prover failed.
    #[allow(clippy::too_many_arguments)]
    fn prove_and_persist(
        &mut self,
        ctx: &Ctx,
        pos: PosId,
        row: &Row,
        hint: &[String],
        budget: u64,
        recovered: bool,
        counts: &mut BTreeMap<&'static str, u64>,
    ) -> Result<(Option<MateVerdict>, usize), String> {
        let winner_white = row.snapshot.status == Status::WhiteWin;
        let refs: Vec<&str> = hint.iter().map(String::as_str).collect();
        let max_plies = hint.len() as u64 + 2;
        let verdict = match (self.prover)(&row.fen, winner_white, max_plies as u32, budget, &refs) {
            Ok(v) => v,
            Err(e) => {
                *counts.entry("ERROR").or_default() += 1;
                eprintln!("av2-server: recertify_mates: ERROR {}: {e}", row.hex);
                return Ok((None, 0));
            }
        };
        if self.cfg.dry_run {
            let k = match verdict {
                MateVerdict::Proven => "ANDOR",
                MateVerdict::Inconclusive => "ENGINE",
                MateVerdict::NoMate => "REVOKED",
            };
            *counts.entry(k).or_default() += 1;
            return Ok((Some(verdict), 0));
        }
        let regrade = MateRegrade {
            pos,
            snapshot: row.snapshot.clone(),
            verdict,
            max_plies,
            kind: RegradeKind::Recertify { budget, recovered: recovered.then(|| hint.to_vec()) },
        };
        let out = ctx.submit(MaintInput::Regrade { now: ctx.host.now_ms(), regrade: Box::new(regrade) })?;
        let MaintOutput::Regraded(o) = out else { return Err(format!("unexpected output {out:?}")) };
        let mut nodes = 0;
        match o {
            RegradeOutcome::Skipped => {
                *counts.entry("SKIPPED").or_default() += 1;
                return Ok((None, 0));
            }
            RegradeOutcome::Graded(Proof::AndOr) => *counts.entry("ANDOR").or_default() += 1,
            RegradeOutcome::Graded(_) => *counts.entry("ENGINE").or_default() += 1,
            RegradeOutcome::Revoked(rep) => {
                *counts.entry("REVOKED").or_default() += 1;
                nodes = rep.revoked.len();
            }
        }
        ctx.metrics.written.inc(1);
        let s = self.spent.entry(row.hex.clone()).or_default();
        *s = (*s).max(budget as i64);
        Ok((Some(verdict), nodes))
    }

    pub fn run(&mut self, ctx: &Ctx) -> Result<String, String> {
        let mut counts: BTreeMap<&'static str, u64> = COUNTS.iter().map(|k| (*k, 0)).collect();
        let (mut revoked_nodes, mut processed) = (0usize, 0u64);
        let limit = self.cfg.limit;
        let room = |processed: u64| limit.is_none_or(|l| processed < l);
        // `_fleet_owned`: the debt the fleet is already certifying.
        let fleet: HashSet<u64> = match ctx.submit(MaintInput::FleetOwned { now: ctx.host.now_ms() })? {
            MaintOutput::Fleet(v) => v.into_iter().collect(),
            other => return Err(format!("unexpected output {other:?}")),
        };
        let candidates = engine_candidates(ctx.host, &fleet);
        ctx.metrics.checked.inc(candidates.len() as u64);
        let mut cursor = (None::<usize>, String::new());
        let total = candidates.len();
        eprintln!("av2-server: recertify_mates: {total} ENGINE witnesses to look at ({} left to the fleet)", fleet.len());
        for (i, pos) in candidates.into_iter().enumerate() {
            // A run takes hours: say where it is (the summary comes at the end).
            if i > 0 && i % 20_000 == 0 {
                let c: Vec<String> = COUNTS.iter().map(|k| format!("{k}={}", counts[k])).collect();
                eprintln!("av2-server: recertify_mates: {i}/{total} looked at, {}", c.join(" "));
            }
            if !room(processed) {
                break;
            }
            if ctx.stopping() {
                return Err(format!("stopped after {processed} positions"));
            }
            let row = read(ctx.host, |g| row_of(g, pos));
            // The batch query of v1 re-reads the rows: one that left the
            // selection since the scan is not processed.
            let s = &row.snapshot;
            let hint: Vec<String> = s.won_line.split_whitespace().map(str::to_string).collect();
            if s.closure != Closure::MatePv || s.proof != Proof::Engine || s.won_line.is_empty() {
                continue;
            }
            cursor = (Some(s.won_line.chars().count()), row.hex.clone());
            if !matches!(s.status, Status::WhiteWin | Status::BlackWin) {
                *counts.entry("ERROR").or_default() += 1;
                eprintln!("av2-server: recertify_mates: ERROR {}: MATE_PV has status {:?}", row.hex, s.status.v1());
                continue;
            }
            let budget = budget_for_witness(hint.len(), self.cfg.budget_positions);
            if !self.cfg.force && self.already(ctx, &row.hex)? >= budget as i64 {
                *counts.entry("SKIPPED").or_default() += 1;
                continue;
            }
            let (verdict, nodes) = self.prove_and_persist(ctx, pos, &row, &hint, budget, false, &mut counts)?;
            revoked_nodes += nodes;
            if verdict.is_some() {
                processed += 1;
            }
        }
        if self.cfg.include_missing || self.cfg.revoke_unwitnessed {
            let rows = unwitnessed_candidates(ctx.host);
            for pos in rows {
                if !room(processed) {
                    break;
                }
                if ctx.stopping() {
                    return Err(format!("stopped after {processed} positions"));
                }
                let row = read(ctx.host, |g| row_of(g, pos));
                processed += 1;
                let fen = row.fen.clone();
                let recovered = row.analysis.as_ref().and_then(|a| {
                    recover_witness(row.snapshot.status, a, |pv, ww| {
                        let refs: Vec<&str> = pv.iter().map(String::as_str).collect();
                        av2_chess::mate::verify_mate_pv(&fen, &refs, ww, &mut av2_chess::mate::Steps::unlimited()).unwrap_or(false)
                    })
                });
                let Some(line) = recovered else {
                    *counts.entry("UNWITNESSED").or_default() += 1;
                    eprintln!("av2-server: recertify_mates: UNWITNESSED {}: no recoverable mate PV", row.hex);
                    if !self.cfg.revoke_unwitnessed || self.cfg.dry_run {
                        continue;
                    }
                    let input = MaintInput::RevokeUnwitnessed { now: ctx.host.now_ms(), pos, snapshot: row.snapshot.clone() };
                    if let MaintOutput::Revoked(Some(n)) = ctx.submit(input)? {
                        *counts.entry("REVOKED").or_default() += 1;
                        revoked_nodes += n;
                        ctx.metrics.written.inc(1);
                    }
                    continue;
                };
                *counts.entry("RECOVERED").or_default() += 1;
                let budget = budget_for_witness(line.len(), self.cfg.budget_positions);
                if !self.cfg.force && self.already(ctx, &row.hex)? >= budget as i64 {
                    *counts.entry("SKIPPED").or_default() += 1;
                    continue;
                }
                let mut row = row;
                row.snapshot.proof = Proof::None;
                row.snapshot.won_line = String::new();
                let (_, nodes) = self.prove_and_persist(ctx, pos, &row, &line, budget, true, &mut counts)?;
                revoked_nodes += nodes;
            }
        }
        let mut totals: BTreeMap<&str, u64> = [("ANDOR", 0), ("ENGINE", 0), ("DISPUTED", 0), ("UNCLASSIFIED", 0)].into_iter().collect();
        let proofs = super::scan(ctx.host, 0, u64::MAX, |g, id| {
            let c = g.core(id);
            (c.closure() == Closure::MatePv).then(|| c.proof())
        });
        for p in proofs {
            let k = match p {
                Proof::AndOr => "ANDOR",
                Proof::Engine => "ENGINE",
                Proof::Disputed => "DISPUTED",
                _ => "UNCLASSIFIED",
            };
            *totals.get_mut(k).unwrap() += 1;
        }
        let run: Vec<String> = COUNTS.iter().map(|k| format!("{k}={}", counts[k])).collect();
        let tot: Vec<String> = totals.iter().map(|(k, v)| format!("{k}={v}")).collect();
        Ok(format!(
            "recertify_mates run: {} revoked_nodes={revoked_nodes}; totals: {}; cursor: witness_len={} key={}",
            run.join(" "),
            tot.join(" "),
            cursor.0.map(|l| l.to_string()).unwrap_or_else(|| "None".into()),
            if cursor.1.is_empty() { "-".to_string() } else { cursor.1 }
        ))
    }
}
