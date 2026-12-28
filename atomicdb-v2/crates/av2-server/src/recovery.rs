//! Restart safety of the landing pipeline.
//!
//! v1 keeps a submitted search as an `IngestJob` row, written in the same
//! transaction that claims the task, and its processor retries every row not
//! DONE.  In v2 the queue accepts the submit in one frame
//! (`SubmitOut::Accepted`, with a [`LANDING_ACCEPTED_FACT`] fact carrying the
//! claim) and the landing commits in a later one (`SEARCH_LANDED`).  A process
//! that stops between the two loses the claim unless the log gives it back:
//! [`PendingLandings`] is "accepted and not landed", rebuilt from the facts
//! (accepted adds, `SEARCH_LANDED` or [`LANDING_FAILED_FACT`] removes), and
//! [`Lander::recover`](crate::landing::Lander::recover) re-prepares and lands
//! each one after a restart.
//!
//! The set is small (claims live for milliseconds), so it is kept whole:
//! [`PendingLandings::snapshot`] next to a checkpoint plus the facts after it
//! rebuild it, as the queue does; without a snapshot the whole log (archive
//! and live segments) is read.
//!
//! The claim book (CLM-4.1) is rebuilt from the projection's claim ops and
//! the closures' `NODE_CLOSED` events
//! ([`replay_claim_book`]).

use crate::pipeline::{LANDING_ACCEPTED_FACT, LANDING_FAILED_FACT, Ms};
use av2_closure::claims::ClaimBook;
use av2_facts::Fact;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// One accepted claim waiting for its landing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub claim: av2_queue::Claim,
    /// The time the submit was accepted (the queue's clock).
    pub accepted: Ms,
}

/// The claims the queue accepted that have not landed (nor failed).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PendingLandings {
    /// The last frame observed.
    pub seq: u64,
    /// By task id.
    pub pending: BTreeMap<u64, Pending>,
}

fn opaque(f: &Fact, kind: &str) -> Option<Value> {
    match f {
        Fact::Opaque(o) if o.kind == kind => serde_json::from_str(&o.data.0).ok(),
        _ => None,
    }
}

impl PendingLandings {
    /// Apply the facts of frame `seq` (frames at or before `self.seq` are
    /// skipped: replay over a snapshot is idempotent).
    pub fn observe(&mut self, seq: u64, facts: &[Fact]) {
        if seq <= self.seq {
            return;
        }
        self.seq = seq;
        for f in facts {
            if let Some(v) = opaque(f, LANDING_ACCEPTED_FACT) {
                let claim = v.get("claim").cloned().and_then(|c| serde_json::from_value::<av2_queue::Claim>(c).ok());
                if let Some(claim) = claim {
                    let accepted = v.get("now").and_then(Value::as_i64).unwrap_or(0);
                    self.pending.insert(claim.task, Pending { claim, accepted });
                }
            } else if let Some(v) = opaque(f, "SEARCH_LANDED").or_else(|| opaque(f, LANDING_FAILED_FACT))
                && let Some(t) = v.get("task").and_then(Value::as_u64)
            {
                self.pending.remove(&t);
            }
        }
    }

    /// Rebuild from a store directory: `from` (a snapshot, or empty) plus
    /// every frame after it in `archive/` and `log/`.
    pub fn rebuild(dir: &Path, from: Option<PendingLandings>) -> Result<PendingLandings, String> {
        let mut p = from.unwrap_or_default();
        for_each_fact_frame(dir, p.seq, |seq, facts| p.observe(seq, facts))?;
        Ok(p)
    }

    pub fn snapshot(&self) -> String {
        serde_json::to_string(self).expect("pending landings serialise")
    }

    pub fn restore(s: &str) -> Result<PendingLandings, String> {
        serde_json::from_str(s).map_err(|e| e.to_string())
    }

    /// The claims to re-land, in task order.
    pub fn claims(&self) -> Vec<av2_queue::Claim> {
        self.pending.values().map(|p| p.claim.clone()).collect()
    }
}

/// Every frame with a sequence number above `after`, oldest first, from the
/// archive and the live log (a frame present in both is read once).
///
/// Safe while the writer runs (the snapshot thread calls it every few
/// minutes): a checkpoint moves a segment from `log/` to `archive/` at any
/// moment.  Reading `archive/` and then `log/` could miss a segment moved
/// between the two reads, silently, because the `seq > last` filter then
/// skipped its frames; a snapshot written from that state lacked them, and a
/// restart from it lost every queue change of those frames (30-Nov/1-Dec:
/// COMPLETED tasks back to LEASED/PENDING, searched twice).  Now both
/// directories are listed together, frames must follow each other (`seq` is
/// `last + 1`), and a segment that vanished or a gap means "list again from
/// `last`" (a few times; a gap that stays is reported and passed).
pub fn for_each_fact_frame(dir: &Path, after: u64, f: impl FnMut(u64, &[Fact])) -> Result<(), String> {
    for_each_fact_frame_hooked(dir, after, |_| {}, f)
}

/// [`for_each_fact_frame`] with a hook called before each segment is read
/// (tests move segments there, as a checkpoint would).
pub fn for_each_fact_frame_hooked(
    dir: &Path,
    after: u64,
    before_read: impl FnMut(&Path),
    mut f: impl FnMut(u64, &[Fact]),
) -> Result<(), String> {
    for_each_raw_frame_hooked(dir, after, before_read, |seq, raw| {
        let facts = av2_facts::decode_all(raw).map_err(|e| format!("facts of frame {seq}: {e}"))?;
        f(seq, &facts);
        Ok(())
    })
}

/// [`for_each_fact_frame`] without decoding: `f` gets each frame's facts
/// section as logged (`av2_facts::envelopes` walks it), for scans that look
/// at a few kinds of fact over many frames.
pub fn for_each_raw_frame(dir: &Path, after: u64, f: impl FnMut(u64, &[u8]) -> Result<(), String>) -> Result<(), String> {
    for_each_raw_frame_hooked(dir, after, |_| {}, f)
}

/// [`for_each_raw_frame`] with the hook of [`for_each_fact_frame_hooked`].
pub fn for_each_raw_frame_hooked(
    dir: &Path,
    after: u64,
    mut before_read: impl FnMut(&Path),
    mut f: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    const RETRIES: u32 = 8;
    let mut last = after;
    let mut tries = 0u32;
    loop {
        let mut segs: Vec<(u64, u8, std::path::PathBuf)> = Vec::new();
        for (rank, d) in [(0u8, dir.join("log")), (1u8, dir.join("archive"))] {
            if !d.exists() {
                continue;
            }
            match av2_store::log::scan(&d) {
                Ok(v) => segs.extend(v.into_iter().map(|s| (s.first, rank, s.path))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", d.display())),
            }
        }
        // One entry per first sequence number (the live copy if both exist).
        segs.sort();
        segs.dedup_by_key(|s| s.0);
        let strict = tries < RETRIES;
        let mut again = false;
        'segs: for (i, (_, _, path)) in segs.iter().enumerate() {
            // A segment whose successor starts at or before `last + 1` holds
            // nothing new.
            if segs.get(i + 1).is_some_and(|n| n.0 <= last + 1) {
                continue;
            }
            before_read(path);
            let r = match av2_store::log::read_segment(path) {
                Ok(r) => r,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && strict => {
                    again = true;
                    break 'segs;
                }
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            for &(at, len) in &r.frames {
                let Some(fr) = av2_store::log::parse_body(&r.data[at..at + len]) else {
                    return Err(format!("bad frame body in {}", path.display()));
                };
                if fr.seq <= last {
                    continue;
                }
                if last != 0 && fr.seq != last + 1 {
                    if strict {
                        again = true;
                        break 'segs;
                    }
                    eprintln!("recovery: frames {} to {} are in neither log/ nor archive/", last + 1, fr.seq - 1);
                }
                f(fr.seq, fr.facts)?;
                last = fr.seq;
            }
        }
        if !again {
            return Ok(());
        }
        tries += 1;
    }
}
/// Rebuild the claim book (CLM-4.1) from the log: the projection's own
/// `claim_stored` / `claim_refuted` ops the writer logs, and the closures'
/// `NODE_CLOSED` events (`CONFIRMED` / `CONTRADICTED`, CAS-7.1).  `lookup`
/// maps a position key to its id.  Resolution times of closures are 0 (the
/// event does not carry the frame's clock; the projection keeps the real
/// one).
pub fn replay_claim_book<'a>(
    book: ClaimBook,
    facts: impl IntoIterator<Item = &'a Fact>,
    lookup: impl Fn(&str) -> Option<av2_model::PosId>,
) -> ClaimBook {
    let mut book = book.restore();
    replay_claims(&mut book, facts, lookup);
    book
}

/// [`replay_claim_book`] onto a book whose index is built.  The cost is that
/// of the facts, not of the book: a restart calls it once per frame, and
/// indexing the whole book each time took 9 ms a frame (28-Dec-2026).
pub fn replay_claims<'a>(
    book: &mut ClaimBook,
    facts: impl IntoIterator<Item = &'a Fact>,
    lookup: impl Fn(&str) -> Option<av2_model::PosId>,
) {
    use av2_closure::claims::{ClaimKind, PendingClaim, Winner};
    use av2_facts::meta::{Meta, MetaOp};
    for f in facts {
        match f {
            Fact::Meta(raw) => match Meta::parse(raw).map(|m| (m.at, m.op)) {
                Ok((at, MetaOp::ClaimStored { id, position_key, parent_key, task, account, engine_sha, kind, winner, pv })) => {
                    let (Some(position), Some(parent)) = (lookup(&position_key), lookup(&parent_key)) else { continue };
                    let id = id.unwrap_or(book.next_id);
                    book.insert(PendingClaim {
                        id,
                        position,
                        parent,
                        task,
                        account,
                        engine_sha,
                        kind: if kind == "TB" { ClaimKind::Tb } else { ClaimKind::Mate },
                        winner: if winner == "BLACK" { Winner::Black } else { Winner::White },
                        pv,
                        created: at,
                        resolved: None,
                        resolution: None,
                    });
                }
                Ok((at, MetaOp::ClaimRefuted { position_key, pv, .. })) => {
                    if let Some(pos) = lookup(&position_key) {
                        let rest: Vec<&str> = pv.split_whitespace().collect();
                        book.refute(pos, &rest, at);
                    }
                }
                _ => {}
            },
            Fact::Opaque(o) if o.kind == "NODE_CLOSED" => {
                let Ok(v) = serde_json::from_str::<Value>(&o.data.0) else { continue };
                let (Some(pos), Some(status)) = (
                    v.get("key").and_then(Value::as_str).and_then(&lookup),
                    v.get("status").and_then(Value::as_str).and_then(av2_model::Status::from_v1),
                ) else {
                    continue;
                };
                book.resolve(pos, status, 0);
            }
            _ => {}
        }
    }
    book.take_changes();
}
