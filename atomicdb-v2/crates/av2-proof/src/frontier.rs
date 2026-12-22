//! The proof frontier and its statistics (PN-10.1 to PN-10.4).
//!
//! v1 pages `ProofNode` by `(pn, position_id)` and joins `Position` in
//! chunks (PR #296) only to get the same rows as one JOIN; in memory the
//! JOIN is a filter.  Only explicit rows can be frontier (an implicit row is
//! `(0, INF)` or `(INF, 0)`, never finite on both sides).

use crate::graph::ProofGraph;
use crate::numbers::{Goal, PROOF_INFINITY};
use crate::table::{ProofTable, Row};
use av2_model::{PosId, Status};

/// `PROOF_FRONTIER_SCAN`.
pub const PROOF_FRONTIER_SCAN: usize = 20_000;

/// One frontier row: v1 returns `(position_id, fen, pn, dn)`; here the id and
/// the side to move (the only thing callers read of the FEN).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontierRow {
    pub id: PosId,
    pub black_to_move: bool,
    pub pn: u64,
    pub dn: u64,
}

/// PN-10.1 `frontier_rows`: rows with an open position and both numbers
/// finite, by `(pn, key)`, first `limit`.
pub fn frontier_rows<G: ProofGraph + ?Sized>(g: &G, t: &ProofTable, limit: usize) -> Vec<FrontierRow> {
    let mut v: Vec<(u64, u128, FrontierRow)> = Vec::new();
    for (id, r) in t.explicit() {
        if r.pn < PROOF_INFINITY && r.dn < PROOF_INFINITY {
            let n = g.node(id);
            if n.status == Status::Unknown {
                v.push((r.pn, g.order_key(id), FrontierRow { id, black_to_move: n.black_to_move, pn: r.pn, dn: r.dn }));
            }
        }
    }
    let by = |a: &(u64, u128, FrontierRow), b: &(u64, u128, FrontierRow)| (a.0, a.1, a.2.id.0).cmp(&(b.0, b.1, b.2.id.0));
    if v.len() > limit {
        if limit == 0 {
            return Vec::new();
        }
        v.select_nth_unstable_by(limit - 1, by);
        v.truncate(limit);
    }
    v.sort_unstable_by(by);
    v.into_iter().map(|x| x.2).collect()
}

/// PN-10.2 `frontier_and_rows`: the frontier restricted to AND nodes.
pub fn frontier_and_rows<G: ProofGraph + ?Sized>(g: &G, t: &ProofTable, goal: Goal, limit: usize) -> Vec<FrontierRow> {
    frontier_rows(g, t, limit).into_iter().filter(|r| !goal.is_or_node(r.black_to_move)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saturation {
    /// `pn >= INF or dn >= INF` (v1 `column=None`).
    Any,
    Dn,
    Pn,
    /// `dn >= INF and 0 < pn < INF`: the state sound recurrences cannot produce.
    Impossible,
}

fn saturated(r: &Row, s: Saturation) -> bool {
    match s {
        Saturation::Any => r.pn >= PROOF_INFINITY || r.dn >= PROOF_INFINITY,
        Saturation::Dn => r.dn >= PROOF_INFINITY,
        Saturation::Pn => r.pn >= PROOF_INFINITY,
        Saturation::Impossible => r.dn >= PROOF_INFINITY && r.pn > 0 && r.pn < PROOF_INFINITY,
    }
}

/// PN-10.3 `saturated_open_count` for one campaign's table.
pub fn saturated_open_count<G: ProofGraph + ?Sized>(g: &G, t: &ProofTable, s: Saturation) -> u64 {
    let mut n = 0;
    for id in t.ids() {
        if let Some(r) = t.get(id)
            && saturated(&r, s)
            && g.node(id).status == Status::Unknown
        {
            n += 1;
        }
    }
    n
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DnStats {
    pub and_nodes: u64,
    pub dn_median: u64,
    pub thin: u64,
    pub saturated: u64,
}

/// PN-10.2 `frontier_dn_stats`: [`dn_candidates`] then one [`DnScan`] over
/// all of them.
pub fn frontier_dn_stats<G: ProofGraph + ?Sized>(g: &G, t: &ProofTable, goal: Goal, floor: u64, limit: usize) -> DnStats {
    let c = dn_candidates(t);
    let mut s = DnScan::new(limit);
    s.add_finite(g, &c.finite);
    s.add_impossible(g, &c.impossible);
    s.finish(goal, floor)
}

/// The part of a table `frontier_dn_stats` reads, without the graph: a
/// copy taken in one pass over the explicit rows (memory only), so that a
/// caller can drop the proofs' lock before the graph half, which on a
/// large mmapped store is a long run of cold page faults (every open row's
/// node, and the order key of every frontier row).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DnCandidates {
    /// Explicit rows with both numbers finite: `(id, pn, dn)`.
    pub finite: Vec<(PosId, u64, u64)>,
    /// Explicit rows in the [`Saturation::Impossible`] state.  An implicit
    /// row is `(0, INF)` or `(INF, 0)`, never in it.
    pub impossible: Vec<PosId>,
}

impl DnCandidates {
    /// Order the rows by `(pn, id)`, so that a [`DnScan`] fed in this order
    /// can stop at [`DnScan::worst_kept`], and reads the graph forwards within
    /// one `pn`.  Memory only; the table's own order is a hash map's.
    pub fn sort(&mut self) {
        self.finite.sort_unstable_by_key(|&(id, pn, _)| (pn, id.0));
        self.impossible.sort_unstable();
    }
}

/// The table half of [`frontier_dn_stats`].
pub fn dn_candidates(t: &ProofTable) -> DnCandidates {
    let mut c = DnCandidates::default();
    for (id, r) in t.explicit() {
        if r.pn < PROOF_INFINITY && r.dn < PROOF_INFINITY {
            c.finite.push((id, r.pn, r.dn));
        } else if saturated(r, Saturation::Impossible) {
            c.impossible.push(id);
        }
    }
    c
}

/// The graph half of [`frontier_dn_stats`], fed in any number of pieces
/// (each may be read from its own graph snapshot) and merged with
/// [`DnScan::merge`].  It keeps the best `limit` open frontier rows by
/// `(pn, key, id)`, a total order, so the pieces give the rows one pass
/// would.
#[derive(Clone, Debug, Default)]
pub struct DnScan {
    rows: Vec<(u64, u128, FrontierRow)>,
    saturated: u64,
    limit: usize,
}

fn by_pn_key(a: &(u64, u128, FrontierRow), b: &(u64, u128, FrontierRow)) -> std::cmp::Ordering {
    (a.0, a.1, a.2.id.0).cmp(&(b.0, b.1, b.2.id.0))
}

impl DnScan {
    pub fn new(limit: usize) -> DnScan {
        DnScan { rows: Vec::new(), saturated: 0, limit }
    }

    /// Ids the graph does not have (yet) are skipped.
    pub fn add_finite<G: ProofGraph + ?Sized>(&mut self, g: &G, finite: &[(PosId, u64, u64)]) {
        let n = g.positions();
        for &(id, pn, dn) in finite {
            if id.0 >= n {
                continue;
            }
            let node = g.node(id);
            if node.status == Status::Unknown {
                self.rows.push((pn, g.order_key(id), FrontierRow { id, black_to_move: node.black_to_move, pn, dn }));
            }
        }
        self.trim();
    }

    pub fn add_impossible<G: ProofGraph + ?Sized>(&mut self, g: &G, ids: &[PosId]) {
        let n = g.positions();
        self.saturated += ids.iter().filter(|id| id.0 < n && g.node(**id).status == Status::Unknown).count() as u64;
    }

    pub fn merge(&mut self, o: DnScan) {
        self.rows.extend(o.rows);
        self.saturated += o.saturated;
        self.trim();
    }

    /// The highest `pn` among the best `limit` rows, once there are that
    /// many: no row above it can be in the result (one equal to it still can,
    /// by its key).
    pub fn worst_kept(&mut self) -> Option<u64> {
        self.keep_best();
        if self.rows.len() < self.limit { None } else { Some(self.rows.iter().map(|r| r.0).max().unwrap_or(0)) }
    }

    /// Bound the memory: only the best `limit` rows can be in the result.
    fn trim(&mut self) {
        if self.rows.len() > self.limit.saturating_mul(2).max(1024) {
            self.keep_best();
        }
    }

    fn keep_best(&mut self) {
        if self.rows.len() > self.limit {
            if self.limit == 0 {
                self.rows.clear();
                return;
            }
            self.rows.select_nth_unstable_by(self.limit - 1, by_pn_key);
            self.rows.truncate(self.limit);
        }
    }

    pub fn finish(mut self, goal: Goal, floor: u64) -> DnStats {
        let saturated = self.saturated;
        self.keep_best();
        let mut dns: Vec<u64> = self.rows.iter().filter(|r| !goal.is_or_node(r.2.black_to_move)).map(|r| r.2.dn).collect();
        if dns.is_empty() {
            return DnStats { and_nodes: 0, dn_median: 0, thin: 0, saturated };
        }
        dns.sort_unstable();
        let m = dns.len() / 2;
        let median = if dns.len() % 2 == 1 { dns[m] } else { (dns[m - 1] + dns[m]) / 2 };
        DnStats { and_nodes: dns.len() as u64, dn_median: median, thin: dns.iter().filter(|&&d| d <= floor).count() as u64, saturated }
    }
}

/// PN-10.4 `most_proving_frontier`: open rows by `(pn, key)`, no finiteness filter.
pub fn most_proving_frontier<G: ProofGraph + ?Sized>(g: &G, t: &ProofTable, limit: usize) -> Vec<(PosId, Row)> {
    let mut v: Vec<(u64, u128, PosId, Row)> = t
        .ids()
        .filter(|&id| g.node(id).status == Status::Unknown)
        .filter_map(|id| t.get(id).map(|r| (r.pn, g.order_key(id), id, r)))
        .collect();
    v.sort_unstable_by_key(|x| (x.0, x.1, x.2.0));
    v.truncate(limit);
    v.into_iter().map(|x| (x.2, x.3)).collect()
}

/// PN-10.4 `open_and_obligations`: open rows whose position has the defender
/// to move, oldest first (v1 orders by `ProofNode.updated`, the creation time;
/// here the creation sequence number, ties by key).
pub fn open_and_obligations<G: ProofGraph + ?Sized>(g: &G, t: &ProofTable, goal: Goal, limit: usize) -> Vec<(PosId, Row)> {
    let mut v: Vec<(u64, u128, PosId, Row)> = t
        .ids()
        .filter(|&id| {
            let n = g.node(id);
            n.status == Status::Unknown && !goal.is_or_node(n.black_to_move)
        })
        .filter_map(|id| t.get(id).map(|r| (r.born, g.order_key(id), id, r)))
        .collect();
    v.sort_unstable_by_key(|x| (x.0, x.1, x.2.0));
    v.truncate(limit);
    v.into_iter().map(|x| (x.2, x.3)).collect()
}
