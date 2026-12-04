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
//! **What "never landed" means.**  Every landing logs a `SEARCH_LANDED` fact
//! with its task (`pipeline.rs` `search`), also when it writes nothing but
//! `time_invested`: a result for a position that closed while the worker
//! searched it (EXP-2.7, v1's `already-closed`), a refused tablebase result.
//! A claim that cannot land logs `LANDING_FAILED` instead.  A task is a
//! candidate only when the log has neither for it after its submit.  The
//! graph cannot tell: "no visit and no analysis" is also what a skipped
//! landing leaves (1-4 Dec 2026: about 4,600 such USER results on positions
//! a sibling's mate line had closed meanwhile, and only 31 truly lost ones,
//! three of them on positions other searches had visited), and re-landing a
//! landed result adds its `time_invested` (and, on an open position, its
//! visit, nodes and pass) a second time.  So the repair is idempotent by
//! construction: a re-landing logs its own `SEARCH_LANDED`, and the next
//! call skips the task.  Calls are serialised.
//!
//! The candidates come from the projection's `task` table through its
//! `(state, completed)` index, inside a completion window the operator
//! passes.  The landing records come from one forward read of the log, from
//! the segment before the one holding the oldest candidate's frame
//! (`task.seq`) to the end (an archived segment is read once; only the
//! envelopes of opaque facts that name a landing are parsed).  Each candidate
//! then costs one log segment read (its claim).  Nothing walks the graph.
//!
//! `POST /admin/reland-lost?since_ms=A&until_ms=B` (loopback only) lists the
//! candidates (dry run, the default); `&apply=1` re-lands them.  docs/ops.md
//! "Re-landing lost results".

use crate::Service;
use crate::landing::{LandError, Lander};
use crate::pipeline::{LANDING_FAILED_FACT, Ms, PipelineInput, PipelineOutput};
use av2_model::{GraphRead, PosId};
use av2_projection::MetaReader;
use av2_store::Reader;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The widest completion window one call may scan.
pub const MAX_WINDOW_MS: i64 = 7 * 86_400_000;
/// Results younger than this are left alone: their landing may still be in
/// the landers' channel.
pub const MIN_AGE_MS: i64 = 60_000;
/// Default and largest number of candidates per call.
pub const DEFAULT_LIMIT: usize = 500;
pub const MAX_LIMIT: usize = 5_000;

/// One call at a time: two concurrent calls would both re-land a task
/// before either's `SEARCH_LANDED` is in the log.
static ONE_CALL: Mutex<()> = Mutex::new(());

/// A COMPLETED task with nodes searched whose landing the log never recorded.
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
    /// The position as the graph has it now (for the operator: other
    /// searches may have visited it; it does not decide anything).
    pub visits: i32,
    pub analysis: bool,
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

/// How the log settled a task's landing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    /// A `SEARCH_LANDED` fact (the landing ran, whatever it wrote).
    Landed,
    /// A `LANDING_FAILED` fact (deterministic: a retry gives the same answer).
    Failed,
}

/// The store's log segments, archive and live (the live copy when both
/// exist), as `(first frame, path)`, oldest first.
fn segments(store_dir: &Path) -> Result<Vec<(u64, PathBuf)>, String> {
    let mut segs: Vec<(u64, u8, PathBuf)> = Vec::new();
    for (rank, d) in [(0u8, store_dir.join("log")), (1u8, store_dir.join("archive"))] {
        if !d.is_dir() {
            continue;
        }
        let v = av2_store::log::scan(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        segs.extend(v.into_iter().map(|s| (s.first, rank, s.path)));
    }
    segs.sort();
    segs.dedup_by_key(|s| s.0);
    Ok(segs.into_iter().map(|(first, _, path)| (first, path)).collect())
}

/// The frame after which a scan for the landings of a task whose row last
/// changed at frame `seq` must start: just before the segment that precedes
/// the one holding `seq`.  [`stored_claim`] looks for the submit in those
/// two segments, and a landing always follows its submit, so a scan from
/// here sees every landing of a claim [`stored_claim`] can find.
pub fn scan_floor(store_dir: &Path, seq: u64) -> Result<u64, String> {
    let segs = segments(store_dir)?;
    let Some(at) = segs.iter().rposition(|s| s.0 <= seq) else { return Ok(0) };
    Ok(segs[at.saturating_sub(1)].0.saturating_sub(1))
}

/// The task a landing record names: `SEARCH_LANDED` / `LANDING_FAILED` as
/// the pipeline logs them (`Fact::Opaque`, `{"kind": K, "data": {"task":
/// N, ...}}`).  Not the typed `Fact::SearchLanded` (kind 4): despite its
/// name it is the submit's payload, logged by the door with the COMPLETED
/// row (`door.rs`, v1's `IngestJob`), before anything landed.
fn landing_record(kind: u16, payload: &[u8]) -> Option<(u64, Settled)> {
    const LANDED: &[u8] = br#"{"kind":"SEARCH_LANDED""#;
    if kind != av2_facts::kind::OPAQUE {
        return None;
    }
    let failed = format!(r#"{{"kind":"{LANDING_FAILED_FACT}""#);
    let settled = if payload.starts_with(LANDED) {
        Settled::Landed
    } else if payload.starts_with(failed.as_bytes()) {
        Settled::Failed
    } else {
        return None;
    };
    let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
    v.get("data").and_then(|d| d.get("task")).and_then(serde_json::Value::as_u64).map(|t| (t, settled))
}

/// The landing records of `tasks` in the frames after `after`, and the
/// number of frames read.  A task both landed and failed counts as landed.
pub fn landing_records(store_dir: &Path, after: u64, tasks: &HashSet<u64>) -> Result<(HashMap<u64, Settled>, u64), String> {
    let mut found: HashMap<u64, Settled> = HashMap::new();
    let mut frames = 0u64;
    if tasks.is_empty() {
        return Ok((found, frames));
    }
    crate::recovery::for_each_raw_frame(store_dir, after, |seq, raw| {
        frames += 1;
        for e in av2_facts::envelopes(raw) {
            let (kind, _, _, payload) = e.map_err(|e| format!("facts of frame {seq}: {e}"))?;
            if let Some((task, settled)) = landing_record(kind, payload)
                && tasks.contains(&task)
            {
                let s = found.entry(task).or_insert(settled);
                if settled == Settled::Landed {
                    *s = Settled::Landed;
                }
            }
        }
        Ok(())
    })?;
    Ok((found, frames))
}

/// Most task rows one call reads from the projection.
pub const MAX_ROWS: usize = 200_000;

/// What [`find`] returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    pub lost: Vec<Lost>,
    /// COMPLETED rows with nodes read from the window.
    pub scanned: usize,
    /// Rows of the window the log shows landed (`SEARCH_LANDED`), and
    /// failed (`LANDING_FAILED`): never re-landed.
    pub landed: usize,
    pub failed: usize,
    /// The log scan: frames after `scan_after` were read, `frames` of them.
    pub scan_after: u64,
    pub frames: u64,
    /// Set when the call stopped early (`limit` candidates or [`MAX_ROWS`]
    /// rows): the completion time to pass as the next call's `since_ms`.
    pub resume_since_ms: Option<i64>,
}

/// The candidates of `w`, oldest completion first: COMPLETED rows with nodes
/// whose landing the log in `store_dir` never recorded.
pub fn find(meta: &MetaReader, reader: &Reader, store_dir: &Path, w: &Window) -> Result<Found, String> {
    if w.until_ms < w.since_ms {
        return Ok(Found::default());
    }
    type Row = (i64, Option<i64>, Option<String>, i64, i64, i64, i64, String, String);
    // `task_state_done (state, completed)`: an index range, not a scan.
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
    let Some(oldest) = rows.iter().map(|r| r.4.max(0) as u64).min() else { return Ok(found) };
    found.scan_after = scan_floor(store_dir, oldest)?;
    let ids: HashSet<u64> = rows.iter().map(|r| r.0 as u64).collect();
    let (records, frames) = landing_records(store_dir, found.scan_after, &ids)?;
    found.frames = frames;
    for (id, pos, key, completed, seq, budget, nodes, requested_by, delivered_by) in rows {
        found.scanned += 1;
        match records.get(&(id as u64)) {
            Some(Settled::Landed) => {
                found.landed += 1;
                continue;
            }
            Some(Settled::Failed) => {
                found.failed += 1;
                continue;
            }
            None => {}
        }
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
        // A position the graph does not have: nothing to land on.
        let Some(pos) = pos else { continue };
        let Some((visits, analysis)) = reader.read(|v| {
            (pos < v.len()).then(|| v.ext(PosId(pos)).map(|e| (e.visits, !e.analysis.is_none())).unwrap_or((0, false)))
        }) else {
            continue;
        };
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
            visits,
            analysis,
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
    Ok(stored_claim_at(store_dir, seq, task)?.map(|(_, c)| c))
}

/// [`stored_claim`] with the frame of the submit.
pub fn stored_claim_at(store_dir: &Path, seq: u64, task: u64) -> Result<Option<(u64, av2_queue::Claim)>, String> {
    use av2_queue::{Delta, Input, TState};
    let segs = segments(store_dir)?;
    let Some(at) = segs.iter().rposition(|s| s.0 <= seq) else { return Ok(None) };
    for (_, path) in segs[at.saturating_sub(1)..=at].iter().rev() {
        let r = match av2_store::log::read_segment(path) {
            Ok(r) => r,
            // Moved to the archive by a checkpoint meanwhile.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let first = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.split('.').next()).unwrap_or("");
                let archived = store_dir.join("archive").join(format!("{first}.seg.zst"));
                av2_store::log::read_segment(&archived).map_err(|e| format!("{}: {e}", archived.display()))?
            }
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
                    return Ok(Some((fr.seq, av2_queue::protocol::claim_of(t, &req))));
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
    let _one = ONE_CALL.lock().unwrap_or_else(|e| e.into_inner());
    let found = find(meta, &svc.reader(), store_dir, &w).map_err(|e| (500, e))?;
    let mut rows = Vec::with_capacity(found.lost.len());
    let (mut relanded, mut failed, mut missing) = (0u64, 0u64, 0u64);
    for l in &found.lost {
        let claim = stored_claim_at(store_dir, l.seq, l.task);
        let outcome = match (&claim, apply) {
            (Err(e), _) => {
                missing += 1;
                format!("log error: {e}")
            }
            (Ok(None), _) => {
                missing += 1;
                "no stored result at or before its frame".to_string()
            }
            // Cannot happen (the scan starts before both segments
            // `stored_claim` reads), checked all the same: a submit older
            // than the scan could have a landing the scan did not see.
            (Ok(Some((at, _))), _) if *at <= found.scan_after => {
                missing += 1;
                format!("submit at frame {at}, before the landing scan (after {}): not re-landed", found.scan_after)
            }
            (Ok(Some(_)), false) => "would re-land".to_string(),
            (Ok(Some((_, c))), true) => match lander.land_or_fail(svc, c, now) {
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
        "already_landed": found.landed,
        "landing_failed": found.failed,
        "log_after": found.scan_after,
        "log_frames": found.frames,
        "resume_since_ms": found.resume_since_ms,
        "found": found.lost.len(),
        "relanded": relanded,
        "failed": failed,
        "missing_result": missing,
        "tasks": rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landing_records_are_read_from_the_logged_shapes() {
        let opaque = |kind: &str, data: serde_json::Value| {
            av2_facts::Fact::Opaque(av2_facts::Opaque { kind: kind.into(), data: av2_facts::RawJson(data.to_string()) })
        };
        let facts = [
            opaque("SEARCH_LANDED", serde_json::json!({"position": "ab", "task": 7, "lines": [], "elapsed": 1.5})),
            opaque(LANDING_FAILED_FACT, serde_json::json!({"task": 8, "position": "cd", "error": "x"})),
            opaque("SEARCH_LANDED", serde_json::json!({"position": "ef", "task": null})),
            opaque("NODE_CLOSED", serde_json::json!({"task": 9})),
            opaque(crate::pipeline::LANDING_ACCEPTED_FACT, serde_json::json!({"claim": {"task": 10}, "now": 0})),
            // The door's submit record: accepted, not landed.
            av2_facts::Fact::SearchLanded(av2_facts::SearchLanded { task: 11, position: "gh".into(), ..Default::default() }),
        ];
        let raw = av2_facts::encode_all(&facts);
        let got: Vec<_> = av2_facts::envelopes(&raw).map(|e| e.unwrap()).filter_map(|(k, _, _, p)| landing_record(k, p)).collect();
        assert_eq!(got, vec![(7, Settled::Landed), (8, Settled::Failed)]);
    }
}
