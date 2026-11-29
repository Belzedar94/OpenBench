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
//! The claim book (CLM-4.1) is rebuilt the same way from its change facts
//! ([`replay_claim_book`]).

use crate::pipeline::{LANDING_ACCEPTED_FACT, LANDING_FAILED_FACT, Ms, PENDING_CLAIM_FACT};
use av2_closure::claims::{ClaimBook, ClaimChange};
use av2_facts::Fact;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
/// archive then the live log (a frame present in both is read once).
pub fn for_each_fact_frame(dir: &Path, after: u64, mut f: impl FnMut(u64, &[Fact])) -> Result<(), String> {
    let mut last = after;
    for d in [dir.join("archive"), dir.join("log")] {
        if !d.exists() {
            continue;
        }
        av2_store::log::for_each_frame(&d, |_, fr| {
            if fr.seq > last {
                last = fr.seq;
                let facts = av2_facts::decode_all(fr.facts)
                    .map_err(|e| av2_store::StoreError::Corrupt(format!("facts of frame {}: {e}", fr.seq)))?;
                f(fr.seq, &facts);
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Replay the claim book's change facts onto `book` (a snapshot or a new
/// book): created claims are inserted, resolutions applied, the index rebuilt.
pub fn replay_claim_book<'a>(book: ClaimBook, facts: impl IntoIterator<Item = &'a Fact>) -> ClaimBook {
    let mut book = book;
    for f in facts {
        let Some(v) = opaque(f, PENDING_CLAIM_FACT) else { continue };
        match serde_json::from_value::<ClaimChange>(v) {
            Ok(ClaimChange::Created(c)) => {
                book.next_id = book.next_id.max(c.id + 1);
                book.claims.insert(c.id, c);
            }
            Ok(ClaimChange::Resolved { id, resolved, resolution }) => {
                if let Some(c) = book.claims.get_mut(&id) {
                    c.resolved = Some(resolved);
                    c.resolution = Some(resolution);
                }
            }
            Err(_) => {}
        }
    }
    book.restore()
}

/// A trust change as its fact.
pub fn trust_json(c: &av2_closure::trust::TrustChange) -> Value {
    use av2_closure::trust::TrustChange::*;
    match c {
        Add { username } => json!({"op": "add", "username": username}),
        Remove { username } => json!({"op": "remove", "username": username}),
        Gate { enabled } => json!({"op": "gate", "enabled": enabled}),
        TbTrusted { usernames } => json!({"op": "tb_trusted", "usernames": usernames}),
        Staff { username, staff } => json!({"op": "staff", "username": username, "staff": staff}),
    }
}

/// The trust change of a `trust_change.v1` fact.
pub fn trust_of(v: &Value) -> Option<av2_closure::trust::TrustChange> {
    use av2_closure::trust::TrustChange::*;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Some(match v.get("op")?.as_str()? {
        "add" => Add { username: s("username")? },
        "remove" => Remove { username: s("username")? },
        "gate" => Gate { enabled: v.get("enabled")?.as_bool()? },
        "tb_trusted" => {
            TbTrusted { usernames: v.get("usernames")?.as_array()?.iter().filter_map(|x| x.as_str().map(str::to_string)).collect() }
        }
        "staff" => Staff { username: s("username")?, staff: v.get("staff")?.as_bool()? },
        _ => return None,
    })
}
