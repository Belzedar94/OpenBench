//! CLM-4.1: pending claims of untrusted accounts (`PendingClaim`).
//!
//! An unproven line (verdict `INCONCLUSIVE` or `TB_LINE`) delivered by an
//! account the trust gate does not trust (REV-2.1) changes nothing in the
//! tree: it is kept here.  Claims are resolved `REFUTED` when an exhaustive
//! search finds no mate on exactly that line (MPV-2.7), and `CONFIRMED` /
//! `CONTRADICTED` when the position closes by any door (CAS-7.1).
//!
//! The book is writer state (it decides nothing in the graph).  The writer
//! feeds it the doors' `Intent::RecordPendingClaim` / `RefutePendingClaims`
//! ([`ClaimBook::apply_intent`]) and, from its `Effects::node_closed`, every
//! closure ([`ClaimBook::resolve`], CAS-7.1).  Every change is also queued as
//! a [`ClaimChange`] for the batch's frame ([`ClaimBook::take_changes`]);
//! `snapshot`/`restore` are serde of the struct.  Timestamps are the input's
//! `now` (v1: `created` auto-now and `resolved = timezone.now()`).

use av2_model::{PosId, Status};
use av2_rules::effects::Provenance;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Milliseconds since the epoch (the input's clock).
pub type Ms = i64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClaimKind {
    /// The line ends in mate.
    #[serde(rename = "MATE")]
    Mate,
    /// The line ends in a server tablebase win.
    #[serde(rename = "TB")]
    Tb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Winner {
    #[serde(rename = "WHITE")]
    White,
    #[serde(rename = "BLACK")]
    Black,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    #[serde(rename = "CONFIRMED")]
    Confirmed,
    #[serde(rename = "CONTRADICTED")]
    Contradicted,
    #[serde(rename = "REFUTED")]
    Refuted,
}

impl Resolution {
    pub fn v1(self) -> &'static str {
        match self {
            Resolution::Confirmed => "CONFIRMED",
            Resolution::Contradicted => "CONTRADICTED",
            Resolution::Refuted => "REFUTED",
        }
    }
}

/// One `PendingClaim` row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingClaim {
    pub id: u64,
    /// `position_key`: the position the line would close.
    pub position: PosId,
    /// `parent_key`: the position that was searched.
    pub parent: PosId,
    pub task: Option<u64>,
    pub account: String,
    pub engine_sha: String,
    pub kind: ClaimKind,
    pub winner: Winner,
    /// The line from `position` (`' '.join(pv_rest)`).
    pub pv: String,
    pub created: Ms,
    pub resolved: Option<Ms>,
    pub resolution: Option<Resolution>,
}

impl PendingClaim {
    pub fn is_open(&self) -> bool {
        self.resolved.is_none()
    }
}

/// A change to log with the batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClaimChange {
    Created(PendingClaim),
    Resolved { id: u64, resolved: Ms, resolution: Resolution },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimBook {
    pub claims: BTreeMap<u64, PendingClaim>,
    /// Open claims per position (index; rebuilt by `restore`).
    #[serde(skip)]
    open: BTreeMap<PosId, BTreeSet<u64>>,
    pub next_id: u64,
    #[serde(skip)]
    changes: Vec<ClaimChange>,
}

impl ClaimBook {
    pub fn new() -> ClaimBook {
        ClaimBook { next_id: 1, ..Default::default() }
    }

    /// Rebuild the index after deserialising a snapshot.
    pub fn restore(mut self) -> ClaimBook {
        self.open.clear();
        for c in self.claims.values() {
            if c.is_open() {
                self.open.entry(c.position).or_default().insert(c.id);
            }
        }
        self.next_id = self.next_id.max(self.claims.keys().next_back().map(|k| k + 1).unwrap_or(1));
        self
    }

    /// Put a claim in under its own id (a replay), index included.
    pub fn insert(&mut self, claim: PendingClaim) {
        let (id, position, open) = (claim.id, claim.position, claim.is_open());
        if let Some(old) = self.claims.insert(id, claim) {
            self.unindex(old.position, id);
        }
        if open {
            self.open.entry(position).or_default().insert(id);
        }
        self.next_id = self.next_id.max(id + 1);
    }

    fn unindex(&mut self, position: PosId, id: u64) {
        if let Some(s) = self.open.get_mut(&position) {
            s.remove(&id);
            if s.is_empty() {
                self.open.remove(&position);
            }
        }
    }

    /// The open claims on a position, by id.
    pub fn open_on(&self, position: PosId) -> Vec<&PendingClaim> {
        self.open.get(&position).map(|s| s.iter().map(|id| &self.claims[id]).collect()).unwrap_or_default()
    }

    /// The changes since the last call, in order.
    pub fn take_changes(&mut self) -> Vec<ClaimChange> {
        std::mem::take(&mut self.changes)
    }

    /// `_record_pending_claim(position, parent, winner_white, pv_rest,
    /// tb_line)` under the closure provenance of the landing: one open claim
    /// per position, account and line.  `None` when it already exists.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        position: PosId,
        parent: PosId,
        winner_white: bool,
        pv_rest: &[&str],
        tb_line: bool,
        provenance: Option<&Provenance>,
        now: Ms,
    ) -> Option<u64> {
        let account = provenance.map(|p| p.account.clone()).unwrap_or_default();
        let line = pv_rest.join(" ");
        if self.open_on(position).iter().any(|c| c.account == account && c.pv == line) {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        let claim = PendingClaim {
            id,
            position,
            parent,
            task: provenance.and_then(|p| p.task),
            account,
            engine_sha: provenance.map(|p| p.engine_sha.clone()).unwrap_or_default(),
            kind: if tb_line { ClaimKind::Tb } else { ClaimKind::Mate },
            winner: if winner_white { Winner::White } else { Winner::Black },
            pv: line,
            created: now,
            resolved: None,
            resolution: None,
        };
        self.open.entry(position).or_default().insert(id);
        self.changes.push(ClaimChange::Created(claim.clone()));
        self.claims.insert(id, claim);
        Some(id)
    }

    fn close(&mut self, id: u64, resolution: Resolution, now: Ms) {
        let c = self.claims.get_mut(&id).expect("indexed claim");
        c.resolved = Some(now);
        c.resolution = Some(resolution);
        let pos = c.position;
        self.unindex(pos, id);
        self.changes.push(ClaimChange::Resolved { id, resolved: now, resolution });
    }

    /// `_refute_pending_claims(position, pv_rest)`: an exhaustive search found
    /// no mate on exactly this line.  Returns how many were resolved.
    pub fn refute(&mut self, position: PosId, pv_rest: &[&str], now: Ms) -> u64 {
        let line = pv_rest.join(" ");
        let ids: Vec<u64> = self.open_on(position).iter().filter(|c| c.pv == line).map(|c| c.id).collect();
        for &id in &ids {
            self.close(id, Resolution::Refuted, now);
        }
        ids.len() as u64
    }

    /// A door's claim intent, under the landing's closure provenance (v1
    /// reads `current_closure_provenance()`).  Other intents are ignored.
    /// Returns how many claims were created or resolved.
    pub fn apply_intent(&mut self, intent: &crate::Intent, provenance: Option<&Provenance>, now: Ms) -> u64 {
        match intent {
            crate::Intent::RecordPendingClaim { child, parent, winner_white, pv, tb_line } => {
                let rest: Vec<&str> = pv.iter().map(String::as_str).collect();
                self.record(*child, *parent, *winner_white, &rest, *tb_line, provenance, now).is_some() as u64
            }
            crate::Intent::RefutePendingClaims { child, pv } => {
                let rest: Vec<&str> = pv.iter().map(String::as_str).collect();
                self.refute(*child, &rest, now)
            }
            _ => 0,
        }
    }

    /// `_resolve_pending_claims(pos)`: the position closed with `status`.
    /// `CONFIRMED` when the claim's winner is the status's winner, else
    /// `CONTRADICTED` (a draw contradicts every claim).
    pub fn resolve(&mut self, position: PosId, status: Status, now: Ms) -> u64 {
        let winner = match status {
            Status::WhiteWin => Some(Winner::White),
            Status::BlackWin => Some(Winner::Black),
            _ => None,
        };
        let ids: Vec<(u64, Winner)> = self.open_on(position).iter().map(|c| (c.id, c.winner)).collect();
        for &(id, w) in &ids {
            let r = if Some(w) == winner { Resolution::Confirmed } else { Resolution::Contradicted };
            self.close(id, r, now);
        }
        ids.len() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prov(account: &str) -> Provenance {
        Provenance::clean(Some(7), account, "sha1")
    }

    #[test]
    fn the_same_delivery_twice_is_one_claim() {
        // test_closure_trust.py::CooperativeMateTests::test_the_same_delivery_twice_is_one_claim
        let mut b = ClaimBook::new();
        let p = prov("stranger");
        assert_eq!(b.record(PosId(1), PosId(0), true, &["f3g5", "a6a5"], false, Some(&p), 10), Some(1));
        assert_eq!(b.record(PosId(1), PosId(0), true, &["f3g5", "a6a5"], false, Some(&p), 11), None);
        assert_eq!(b.claims.len(), 1);
        // another account's identical line is its own claim
        assert_eq!(b.record(PosId(1), PosId(0), true, &["f3g5", "a6a5"], false, Some(&prov("other")), 12), Some(2));
        let c = &b.claims[&1];
        assert_eq!(
            (c.task, c.account.as_str(), c.engine_sha.as_str(), c.kind, c.winner),
            (Some(7), "stranger", "sha1", ClaimKind::Mate, Winner::White)
        );
        assert_eq!(c.pv, "f3g5 a6a5");
    }

    #[test]
    fn resolution_on_close_and_refutation() {
        // test_closure_trust.py::CooperativeMateTests::test_a_pending_claim_resolves_when_the_position_closes,
        // ::test_a_contradicted_claim_says_so, ProvenClosuresTests::test_a_refuted_line_resolves_its_claim
        let mut b = ClaimBook::new();
        b.record(PosId(1), PosId(0), true, &["a"], false, Some(&prov("x")), 1);
        b.record(PosId(1), PosId(0), false, &["b"], true, Some(&prov("x")), 1);
        b.record(PosId(2), PosId(0), true, &["c"], false, Some(&prov("x")), 1);
        assert_eq!(b.resolve(PosId(1), Status::WhiteWin, 5), 2);
        assert_eq!(b.claims[&1].resolution, Some(Resolution::Confirmed));
        assert_eq!(b.claims[&2].resolution, Some(Resolution::Contradicted));
        assert_eq!(b.claims[&2].resolved, Some(5));
        assert_eq!(b.refute(PosId(2), &["d"], 6), 0);
        assert_eq!(b.refute(PosId(2), &["c"], 6), 1);
        assert_eq!(b.claims[&3].resolution, Some(Resolution::Refuted));
        assert!(b.open_on(PosId(1)).is_empty() && b.open_on(PosId(2)).is_empty());
        let mut d = ClaimBook::new();
        d.record(PosId(1), PosId(0), true, &["a"], false, None, 1);
        assert_eq!(d.claims[&1].account, "");
        assert_eq!(d.resolve(PosId(1), Status::Draw, 2), 1);
        assert_eq!(d.claims[&1].resolution, Some(Resolution::Contradicted));
        assert_eq!(b.take_changes().len(), 6);
    }

    /// A replay puts claims in one at a time: the index is what `restore`
    /// would build from scratch.
    #[test]
    fn an_inserted_claim_is_indexed() {
        let mut from = ClaimBook::new();
        from.record(PosId(1), PosId(0), true, &["a"], false, None, 1);
        from.record(PosId(1), PosId(0), true, &["b"], false, None, 1);
        from.record(PosId(3), PosId(0), true, &["a"], false, None, 1);
        from.resolve(PosId(3), Status::Draw, 2);
        let mut b = ClaimBook::new();
        for c in from.claims.values() {
            b.insert(c.clone());
            assert_eq!(b, b.clone().restore());
        }
        assert_eq!((b.open_on(PosId(1)).len(), b.open_on(PosId(3)).len(), b.next_id), (2, 0, 4));
        // The same id again, on another position: the old place is forgotten.
        b.insert(PendingClaim { position: PosId(9), ..from.claims[&1].clone() });
        assert_eq!(b, b.clone().restore());
        assert_eq!((b.open_on(PosId(1)).len(), b.open_on(PosId(9)).len()), (1, 1));
    }

    #[test]
    fn snapshot_round_trip() {
        let mut b = ClaimBook::new();
        b.record(PosId(1), PosId(0), true, &["a"], false, None, 1);
        b.record(PosId(3), PosId(0), true, &["a"], false, None, 1);
        b.resolve(PosId(3), Status::Draw, 2);
        let s = serde_json::to_string(&b).unwrap();
        let r: ClaimBook = serde_json::from_str::<ClaimBook>(&s).unwrap().restore();
        assert_eq!(r.open_on(PosId(1)).len(), 1);
        assert!(r.open_on(PosId(3)).is_empty());
        assert_eq!(r.next_id, 3);
    }
}
