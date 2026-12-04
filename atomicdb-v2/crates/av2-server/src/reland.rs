//! One-off repair of results that were accepted and never landed.
//!
//! Until 4-Dec-2026 the worker submit door (`door.rs` `api_submit`) did not
//! log the `landing_accepted.v1` fact, so a stop between the submit's frame
//! (task COMPLETED, durable, acknowledged) and the landing's frame lost the
//! result: nothing re-landed it, the position kept no analysis, and the
//! queue's ladder (`av2_queue::Ladder`) counted the rung as bought and
//! searched, so the request door refused the same budget again.
//!
//! The repair re-lands such a result from the log, where it is still whole:
//! the submit's queue fact (`Fact::Queue`, `{"input": Submit, "deltas":
//! [Task COMPLETED]}`) rebuilds the claim exactly as the queue handed it
//! over (`av2_queue::protocol::claim_of`), and the production lander
//! prepares and lands it.  The ladder then agrees with the graph again.
//!
//! It is cheap by construction: the candidates come from the projection's
//! `task` table through its `(state, completed)` index, inside a completion
//! window the operator passes; each candidate costs one ext read in the
//! graph and one log segment read (the segment holding the task's last
//! frame, `task.seq`).  Nothing walks the graph or the whole log.
//!
//! `POST /admin/reland-lost?since_ms=A&until_ms=B` (loopback only) lists the
//! candidates (dry run, the default); `&apply=1` re-lands them.  docs/ops.md
//! "Re-landing lost results".

use crate::Service;
use crate::landing::{LandError, Lander};
use crate::pipeline::{Ms, PipelineInput, PipelineOutput};
use av2_model::{GraphRead, PosId};
use av2_projection::MetaReader;
use av2_store::Reader;
use std::path::Path;

/// The widest completion window one call may scan.
pub const MAX_WINDOW_MS: i64 = 7 * 86_400_000;
/// Results younger than this are left alone: their landing may still be in
/// the landers' channel.
pub const MIN_AGE_MS: i64 = 60_000;
/// Default and largest number of candidates per call.
pub const DEFAULT_LIMIT: usize = 500;
pub const MAX_LIMIT: usize = 5_000;

/// A COMPLETED task with nodes searched whose position has no landed analysis.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Lost {
    pub task: u64,
    pub pos: u64,
    pub key: String,
    /// Completion time (Unix ms, the queue's clock).
    pub completed: i64,
    /// The frame of the row's last change (the accepting submit's).
    pub seq: u64,
    pub budget: u64,
    pub nodes: u64,
    pub requested_by: String,
    pub delivered_by: String,
}

/// What one call scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub since_ms: i64,
    pub until_ms: i64,
    pub limit: usize,
}

impl Window {
    /// `since_ms=A&until_ms=B[&limit=N]`, checked against `now`: the window
    /// must be at most [`MAX_WINDOW_MS`] wide, and its end is pulled back to
    /// `now - MIN_AGE_MS`.
    pub fn from_query(q: &str, now: Ms) -> Result<Window, String> {
        let get = |k: &str| q.split('&').filter_map(|kv| kv.split_once('=')).find(|(n, _)| *n == k).map(|(_, v)| v);
        let int = |k: &str| -> Result<Option<i64>, String> {
            get(k).map(|v| v.parse::<i64>().map_err(|_| format!("{k}={v}: not an integer"))).transpose()
        };
        let since_ms = int("since_ms")?.ok_or("since_ms=UNIX_MS is required")?;
        let until_ms = int("until_ms")?.ok_or("until_ms=UNIX_MS is required")?;
        let limit = match int("limit")? {
            None => DEFAULT_LIMIT,
            Some(n) if n >= 1 => (n as usize).min(MAX_LIMIT),
            Some(n) => return Err(format!("limit={n}: at least 1")),
        };
        if until_ms < since_ms {
            return Err("until_ms is before since_ms".into());
        }
        if until_ms - since_ms > MAX_WINDOW_MS {
            return Err(format!("the window is wider than {} days: split it", MAX_WINDOW_MS / 86_400_000));
        }
        Ok(Window { since_ms, until_ms: until_ms.min(now - MIN_AGE_MS), limit })
    }
}

/// No search landed on `pos`: no visit and no analysis (what a landing
/// always writes).  A position the graph does not have counts as landed
/// (nothing to land on).
pub fn not_landed(reader: &Reader, pos: u64) -> bool {
    reader.read(|v| {
        if pos >= v.len() {
            return false;
        }
        match v.ext(PosId(pos)) {
            None => true,
            Some(e) => e.visits == 0 && e.analysis.is_none(),
        }
    })
}

/// Most task rows one call reads from the projection.
pub const MAX_ROWS: usize = 200_000;

/// What [`find`] returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    pub lost: Vec<Lost>,
    /// COMPLETED rows with nodes read from the window.
    pub scanned: usize,
    /// Set when the call stopped early (`limit` candidates or [`MAX_ROWS`]
    /// rows): the completion time to pass as the next call's `since_ms`.
    pub resume_since_ms: Option<i64>,
}

/// The candidates of `w`, oldest completion first.
pub fn find(meta: &MetaReader, reader: &Reader, w: &Window) -> Result<Found, String> {
    if w.until_ms < w.since_ms {
        return Ok(Found::default());
    }
    type Row = (i64, Option<i64>, Option<String>, i64, i64, i64, i64, String, String);
    // `task_state_done (state, completed)`: an index range, not a scan.  The
    // rows that need no re-land are filtered after the read.
    let rows: Vec<Row> = meta
        .with(|c| {
            c.prepare_cached(
                "SELECT id, pos_id, key, completed, seq, budget_nodes, nodes_searched, requested_by, delivered_by
                 FROM task WHERE state = 'COMPLETED' AND completed >= ?1 AND completed <= ?2 AND nodes_searched > 0
                 ORDER BY completed, id LIMIT ?3",
            )?
            .query_map([w.since_ms, w.until_ms, MAX_ROWS as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
            })?
            .collect()
        })
        .map_err(|e| format!("meta.sqlite task: {e}"))?;
    let mut found = Found { resume_since_ms: (rows.len() >= MAX_ROWS).then(|| rows.last().map(|r| r.3)).flatten(), ..Found::default() };
    for (id, pos, key, completed, seq, budget, nodes, requested_by, delivered_by) in rows {
        found.scanned += 1;
        if found.lost.len() >= w.limit {
            found.resume_since_ms = Some(completed);
            break;
        }
        let pos = match pos {
            Some(p) if p >= 0 => Some(p as u64),
            _ => key.as_deref().and_then(|k| av2_model::Key::from_hex(k).ok()).and_then(|k| {
                let fp = k.fingerprint();
                reader.read(|v| v.lookup(&fp)).map(|p| p.0)
            }),
        };
        let Some(pos) = pos else { continue };
        if !not_landed(reader, pos) {
            continue;
        }
        found.lost.push(Lost {
            task: id as u64,
            pos,
            key: key.unwrap_or_default(),
            completed,
            seq: seq.max(0) as u64,
            budget: budget.max(0) as u64,
            nodes: nodes.max(0) as u64,
            requested_by,
            delivered_by,
        });
    }
    Ok(found)
}

/// The claim `task`'s accepting submit handed over, rebuilt from the log:
/// the queue fact whose input is that task's `Submit` and whose deltas make
/// it COMPLETED.  It is looked for in the segment that holds frame `seq`
/// (the row's last change) and in the one before, at or before `seq`.
/// `None` when it is not there.
pub fn stored_claim(store_dir: &Path, seq: u64, task: u64) -> Result<Option<av2_queue::Claim>, String> {
    use av2_queue::{Delta, Input, TState};
    let mut segs: Vec<(u64, u8, std::path::PathBuf)> = Vec::new();
    for (rank, d) in [(0u8, store_dir.join("log")), (1u8, store_dir.join("archive"))] {
        if !d.is_dir() {
            continue;
        }
        let v = av2_store::log::scan(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        segs.extend(v.into_iter().map(|s| (s.first, rank, s.path)));
    }
    // One entry per first frame (the live copy if both exist), oldest first.
    segs.sort();
    segs.dedup_by_key(|s| s.0);
    let Some(at) = segs.iter().rposition(|s| s.0 <= seq) else { return Ok(None) };
    for (_, _, path) in segs[at.saturating_sub(1)..=at].iter().rev() {
        let r = match av2_store::log::read_segment(path) {
            Ok(r) => r,
            // Moved to the archive by a checkpoint meanwhile: the archive's
            // copy is in the list too.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        for &(off, len) in r.frames.iter().rev() {
            let Some(fr) = av2_store::log::parse_body(&r.data[off..off + len]) else {
                return Err(format!("bad frame body in {}", path.display()));
            };
            if fr.seq > seq {
                continue;
            }
            let facts = av2_facts::decode_all(fr.facts).map_err(|e| format!("facts of frame {}: {e}", fr.seq))?;
            for f in &facts {
                let Some(Ok((Input::Submit(req), deltas))) = av2_queue::fact::decode(f) else { continue };
                if req.task != task {
                    continue;
                }
                let row = deltas.iter().find_map(|d| match d {
                    Delta::Task { task: t } if t.id == task && t.state == TState::Completed => Some(t),
                    _ => None,
                });
                if let Some(t) = row {
                    return Ok(Some(av2_queue::protocol::claim_of(t, &req)));
                }
            }
        }
    }
    Ok(None)
}

/// `POST /admin/reland-lost`: the candidates of the window and, with
/// `apply=1`, their re-landing through `lander` at `now`.
pub fn admin(
    svc: &Service<PipelineInput, PipelineOutput>,
    lander: &Lander,
    meta: &MetaReader,
    store_dir: &Path,
    query: &str,
    now: Ms,
) -> Result<serde_json::Value, (u16, String)> {
    let w = Window::from_query(query, now).map_err(|e| (400, e))?;
    let apply = query.split('&').any(|kv| kv == "apply=1");
    let found = find(meta, &svc.reader(), &w).map_err(|e| (500, e))?;
    let mut rows = Vec::with_capacity(found.lost.len());
    let (mut relanded, mut failed, mut missing) = (0u64, 0u64, 0u64);
    for l in &found.lost {
        let claim = stored_claim(store_dir, l.seq, l.task);
        let outcome = match (&claim, apply) {
            (Err(e), _) => {
                missing += 1;
                format!("log error: {e}")
            }
            (Ok(None), _) => {
                missing += 1;
                "no stored result at or before its frame".to_string()
            }
            (Ok(Some(_)), false) => "would re-land".to_string(),
            (Ok(Some(c)), true) => match lander.land_or_fail(svc, c, now) {
                Ok(_) => {
                    relanded += 1;
                    "re-landed".to_string()
                }
                Err(LandError::Failed(e)) => {
                    failed += 1;
                    format!("failed (logged LANDING_FAILED): {e}")
                }
                Err(e @ LandError::Pending(_)) => {
                    failed += 1;
                    format!("not landed: {e}")
                }
            },
        };
        let mut v = serde_json::to_value(l).unwrap_or_default();
        v["outcome"] = outcome.into();
        rows.push(v);
    }
    Ok(serde_json::json!({
        "dry_run": !apply,
        "since_ms": w.since_ms,
        "until_ms": w.until_ms,
        "limit": w.limit,
        "scanned": found.scanned,
        "resume_since_ms": found.resume_since_ms,
        "found": found.lost.len(),
        "relanded": relanded,
        "failed": failed,
        "missing_result": missing,
        "tasks": rows,
    }))
}
