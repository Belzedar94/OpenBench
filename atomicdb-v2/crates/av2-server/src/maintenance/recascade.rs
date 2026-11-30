//! BKD-12.3 `recascade_backed --chunk 2000`, v1's nightly
//! `atomicdb-recascade.timer` (04:30 UTC): passes over every position with
//! edges, `chunk` seeds per ascent, until a pass changes nothing or
//! `max_passes` (8) run out; `max_changes` aborts a pass that changes more
//! (0 = no valve, the timer's setting).
//!
//! v1 stopped this timer on 5-Oct-2026 (owner's order: at 75M positions a
//! pass no longer fitted in a night); the sweep's rotation took its place.
//! Ported and wired, off by default (`--maint-recascade` turns it on).
//! Seeds go in id order (v1: key order, D3).  The ascents are v1's: not
//! `open_only`, generation 0.

use super::{Ctx, MaintInput, MaintOutput, read};
use av2_model::{GraphRead, PosId, Status};

#[derive(Clone, Debug)]
pub struct RecascadeConfig {
    pub chunk: usize,
    pub max_passes: u32,
    pub max_changes: u64,
    /// `--open-only`: seeds only positions still UNKNOWN (the timer: off).
    pub open_only: bool,
}

impl Default for RecascadeConfig {
    fn default() -> Self {
        RecascadeConfig { chunk: 2_000, max_passes: 8, max_changes: 0, open_only: false }
    }
}

/// Ids read per look at the store while collecting a chunk.
const SCAN: u64 = super::SCAN_WINDOW;

/// The next chunk of seeds from `cursor`: positions with edges (and open,
/// with `open_only`), and where the scan stopped.
pub fn next_chunk(g: &dyn GraphRead, cursor: u64, chunk: usize, open_only: bool) -> (Vec<PosId>, u64) {
    let n = g.len();
    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut i = cursor;
    let end = n.min(cursor.saturating_add(SCAN));
    while i < end && out.len() < chunk {
        let id = PosId(i);
        i += 1;
        if open_only && g.core(id).status() != Status::Unknown {
            continue;
        }
        buf.clear();
        g.children(id, &mut buf);
        if !buf.is_empty() {
            out.push(id);
        }
    }
    (out, i)
}

pub fn run(cfg: &RecascadeConfig, ctx: &Ctx) -> Result<String, String> {
    let mut lines = Vec::new();
    for pass in 1..=cfg.max_passes {
        let mut changed = 0u64;
        let mut cursor = 0u64;
        loop {
            if ctx.stopping() {
                return Err(format!("stopped in pass {pass} at id {cursor} ({changed} rows changed)"));
            }
            let (seeds, next) = read(ctx.host, |g| next_chunk(g, cursor, cfg.chunk, cfg.open_only));
            let total = read(ctx.host, |g| g.len());
            ctx.metrics.checked.inc(next - cursor);
            cursor = next;
            if !seeds.is_empty() {
                let now = ctx.host.now_ms();
                match ctx.submit(MaintInput::Ascent { now, seeds, open_only: false, generation: 0 })? {
                    MaintOutput::Ascent { changed: c, .. } => {
                        changed += c;
                        ctx.metrics.written.inc(c);
                    }
                    other => return Err(format!("unexpected output {other:?}")),
                }
            }
            if cursor >= total {
                break;
            }
        }
        lines.push(format!("pass {pass}: {changed} rows changed"));
        if cfg.max_changes > 0 && changed > cfg.max_changes {
            lines.push(format!("valve: {changed} > {}, aborted", cfg.max_changes));
            return Ok(lines.join("; "));
        }
        if changed == 0 {
            lines.push(format!("fixed point in pass {pass}"));
            return Ok(lines.join("; "));
        }
    }
    lines.push(format!("pass cap ({}) without a fixed point", cfg.max_passes));
    Ok(lines.join("; "))
}
