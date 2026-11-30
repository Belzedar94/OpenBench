//! POS-5.1 `backfill_reachable`, v1's `atomicdb-backfill-reachable.timer`
//! (03:30 UTC): recompute `reachable` with a BFS from the start position in
//! batches, the mark itself being the visited set.  It starts by clearing
//! every mark (in batches, until a pass finds none), marks the root, then
//! level by level marks the children reached through **open** parents that
//! are not marked yet; those, and only those, are the next level.  A closed
//! node is marked but nothing is inherited through it.
//!
//! v1 stopped this timer on 5-Oct-2026 (owner's order: passes of 2-4 days).
//! Ported and wired, off by default (`--maint-reachable`).  When on it is due
//! at v1's 03:30, the minute the v2 backup starts: like every job here it
//! waits for the backup to finish before its first write.  Each batch is one
//! writer input; the result is `av2_expand::backfill_reachable`'s (tested).

use super::{Ctx, MaintInput, MaintOutput, chunks, read};
use av2_model::record::F_REACHABLE;
use av2_model::{GraphRead, PosId, Status};
use std::collections::BTreeSet;

#[derive(Clone, Debug)]
pub struct ReachableConfig {
    /// Ids per writer input (v1: 500 keys per query, the cap of an `IN`).
    pub batch: usize,
}

impl Default for ReachableConfig {
    fn default() -> Self {
        ReachableConfig { batch: 4_096 }
    }
}

const SCAN: u64 = super::SCAN_WINDOW;

/// Marked ids from `cursor`, up to `batch`, and where the scan stopped.
fn marked_from(g: &dyn GraphRead, cursor: u64, batch: usize) -> (Vec<PosId>, u64) {
    let n = g.len();
    let end = n.min(cursor.saturating_add(SCAN));
    let mut out = Vec::new();
    let mut i = cursor;
    while i < end && out.len() < batch {
        if g.core(PosId(i)).flag(F_REACHABLE) {
            out.push(PosId(i));
        }
        i += 1;
    }
    (out, i)
}

/// The children reached through the open parents among `parents`.
fn children_of(g: &dyn GraphRead, parents: &[PosId]) -> BTreeSet<PosId> {
    let mut out = BTreeSet::new();
    let mut buf = Vec::new();
    for &p in parents {
        if p.0 >= g.len() || g.core(p).status() != Status::Unknown {
            continue;
        }
        buf.clear();
        g.children(p, &mut buf);
        out.extend(buf.iter().map(|e| e.child));
    }
    out
}

fn mark(ctx: &Ctx, ids: &[PosId], batch: usize) -> Result<Vec<PosId>, String> {
    let mut fresh = Vec::new();
    for part in chunks(ids, batch) {
        match ctx.submit(MaintInput::MarkReachable { now: ctx.host.now_ms(), ids: part })? {
            MaintOutput::Marked(m) => fresh.extend(m),
            other => return Err(format!("unexpected output {other:?}")),
        }
    }
    ctx.metrics.written.inc(fresh.len() as u64);
    Ok(fresh)
}

pub fn run(cfg: &ReachableConfig, ctx: &Ctx) -> Result<String, String> {
    let root = read(ctx.host, |g| super::id_of(g, &av2_chess::root_key().to_hex()));
    let Some(root) = root else {
        return Ok(r#"{"root": null, "marked": 0, "cleared": 0}"#.into());
    };
    // Clear, until a whole pass finds nothing marked.
    let mut cleared = 0u64;
    loop {
        let mut found = 0u64;
        let mut cursor = 0u64;
        loop {
            if ctx.stopping() {
                return Err(format!("stopped while clearing ({cleared} cleared)"));
            }
            let (ids, next) = read(ctx.host, |g| marked_from(g, cursor, cfg.batch));
            let total = read(ctx.host, |g| g.len());
            ctx.metrics.checked.inc(next - cursor);
            cursor = next;
            if !ids.is_empty() {
                match ctx.submit(MaintInput::ClearReachable { now: ctx.host.now_ms(), ids })? {
                    MaintOutput::Cleared(c) => {
                        found += c;
                        ctx.metrics.written.inc(c);
                    }
                    other => return Err(format!("unexpected output {other:?}")),
                }
            }
            if cursor >= total {
                break;
            }
        }
        cleared += found;
        if found == 0 {
            break;
        }
    }
    // The walk.
    let mut marked = mark(ctx, &[root], cfg.batch)?.len() as u64;
    let mut frontier = vec![root];
    while !frontier.is_empty() {
        if ctx.stopping() {
            return Err(format!("stopped while marking ({marked} marked)"));
        }
        let mut kids: Vec<PosId> = Vec::new();
        for part in chunks(&frontier, cfg.batch) {
            kids.extend(read(ctx.host, |g| children_of(g, &part)));
        }
        kids.sort_unstable();
        kids.dedup();
        let mut fresh = mark(ctx, &kids, cfg.batch)?;
        marked += fresh.len() as u64;
        fresh.sort_unstable();
        frontier = fresh;
    }
    let left = super::scan(ctx.host, 0, u64::MAX, |g, id| (!g.core(id).flag(F_REACHABLE)).then_some(())).len();
    let root_hex = read(ctx.host, |g| super::hex_of(g, root));
    Ok(format!(r#"{{"cleared": {cleared}, "marked": {marked}, "root": "{root_hex}", "unreachable_rows_left": {left}}}"#))
}
