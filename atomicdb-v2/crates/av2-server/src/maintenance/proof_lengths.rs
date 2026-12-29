//! The mate lengths of the positions that provari proofs closed while only
//! another proof could shorten them (until 29-Dec-2026).  Once, by hand:
//! `POST /admin/proof-lengths[?dry_run=1]`.  Every position is read, so not at
//! a busy hour.  The writer works each length out again and climbs.

use super::{Ctx, JobMetrics, MaintInput, MaintOutput};
use av2_model::{Core, GraphRead, PosId, Status};
use av2_rules::read::{by_provari, kids_by_move};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Positions of one write.
const BATCH: usize = 64;

#[derive(Default)]
pub struct ProofLengths {
    running: Arc<AtomicBool>,
}

/// Do the moves in the tree give `c` a shorter mate?  With whether it has all
/// its moves and does not say so yet (`EXP-1.2`): such a position is worth
/// marking also when its moves give nothing shorter now, or one of them has no
/// length, because this very pass may change that.
fn shorter(g: &dyn GraphRead, id: PosId, c: &Core) -> Option<(PosId, bool)> {
    let kids = kids_by_move(g, id, &mut Vec::new());
    let mates: Vec<Option<u16>> = kids.iter().map(|k| (k.core.status() == c.status()).then(|| k.core.mate()).flatten()).collect();
    let better = |m: Option<u16>| m.is_some_and(|m| c.mate().is_none_or(|had| m + 1 < had));
    if (c.status() == Status::BlackWin) == c.black_to_move() {
        return better(mates.into_iter().flatten().min()).then_some((id, false));
    }
    if c.expanded() {
        let longest = mates.into_iter().collect::<Option<Vec<u16>>>()?.into_iter().max();
        return better(longest).then_some((id, false));
    }
    let whole = !kids.is_empty() && av2_chess::legal_moves(&g.fen(id)?).is_ok_and(|l| l.len() == kids.len());
    whole.then_some((id, true))
}

impl ProofLengths {
    pub fn run(ctx: &Ctx, dry_run: bool) -> Result<Value, String> {
        // A read can be done twice: each position counts once.
        let (mut proofs, mut next) = (0u64, 0u64);
        let rows = super::scan(ctx.host, 0, u64::MAX, |g: &dyn GraphRead, id| {
            let c = g.core(id);
            if !by_provari(&c) {
                return None;
            }
            if id.0 >= next {
                proofs += 1;
                next = id.0 + 1;
            }
            shorter(g, id, &c)
        });
        let mut written = 0;
        for part in rows.chunks(BATCH).take(if dry_run { 0 } else { usize::MAX }) {
            if ctx.stopping() {
                return Err(format!("stopped after {written} of {}", rows.len()));
            }
            match ctx.submit(MaintInput::ProofLengths { now: ctx.host.now_ms(), rows: part.to_vec() })? {
                MaintOutput::Lengths(k) => written += k,
                other => return Err(format!("unexpected output {other:?}")),
            }
        }
        ctx.metrics.written.inc(written);
        ctx.metrics.checked.inc(proofs);
        let whole = rows.iter().filter(|r| r.1).count();
        Ok(json!({"dry_run": dry_run, "proofs": proofs, "to_shorten": rows.len(), "all_moves_there": whole, "written": written}))
    }
}

/// `POST /admin/proof-lengths[?dry_run=1]`; `?status=1`: the last run.
pub fn admin(
    job: &ProofLengths,
    host: &Arc<dyn super::Host>,
    stop: &Arc<AtomicBool>,
    metrics: &Arc<JobMetrics>,
    query: &str,
) -> Result<Value, (u16, String)> {
    super::table_lengths::once("proof_lengths", &job.running, Box::new(ProofLengths::run), host, stop, metrics, query)
}
