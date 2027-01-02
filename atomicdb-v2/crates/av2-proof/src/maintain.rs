//! The writer-side owner of the proof tables (PN-4.2, PN-8, PN-4.6, PN-10.5).
//!
//! **How the writer uses it (PN-8 in v2).**  v1 refreshes proof numbers at
//! the end of every `backup_cascade` call with `seeds = cascade seeds +
//! changed keys`, either inline or replayed after the batch's commit in call
//! order (PN-8.1, PN-8.2), plus the landed position after `apply_job`
//! (PN-8.4).  Proof numbers read statuses and evals and never feed back into
//! them, so the v2 writer:
//!
//! 1. runs the batch's rules (cascade, ascent) on the overlay, collecting
//!    each cascade call's seed list in order (`calls`), plus one call per
//!    landing with its own position, exactly where v1 refreshes;
//! 2. commits the frame (proof numbers are not in it: D5);
//! 3. calls [`Proofs::after_batch`] with the committed view and `calls`.
//!
//! Because no other writer can change the graph between 2 and 3, replaying
//! the calls after commit gives the same numbers as refreshing inline (the
//! property v1 had to argue for in PR #240, here by construction).
//!
//! Readers share the state behind an `RwLock` (`SharedProofs`); a batch's
//! refresh holds the write lock for its duration (measured: see the bench).
//! A page or an API answer reads one number at a time ([`look_up`]) and never
//! keeps the lock while it reads its positions from the disk: the writer
//! would wait for it after every batch, and every other reader behind the
//! writer.

use crate::campaign::{Campaign, active_campaigns};
use crate::gate::GateLog;
use crate::graph::ProofGraph;
use crate::numbers::{self, LeafInput, PROOF_INFINITY};
use crate::refresh::{RefreshConfig, RefreshCtx, RefreshReport, refresh_campaign};
use crate::table::{IdSet, ProofTable, Row};
use av2_model::{PosId, Status};
use std::sync::{Arc, RwLock};

pub type SharedProofs = Arc<RwLock<Proofs>>;

/// One number of the shared state, with the lock held for that number only.
pub fn look_up<R>(proofs: Option<&SharedProofs>, f: impl FnOnce(&Proofs) -> Option<R>) -> Option<R> {
    f(&proofs?.read().unwrap_or_else(|e| e.into_inner()))
}

#[derive(Clone)]
pub struct Proofs {
    pub campaigns: Vec<Campaign>,
    tables: Vec<ProofTable>,
    pub cfg: RefreshConfig,
    pub gate_log: GateLog,
}

impl Proofs {
    pub fn new(campaigns: Vec<Campaign>, cfg: RefreshConfig) -> Proofs {
        let tables = campaigns.iter().map(|_| ProofTable::new()).collect();
        Proofs { campaigns, tables, cfg, gate_log: GateLog::new() }
    }

    fn index(&self, campaign_id: u32) -> Option<usize> {
        self.campaigns.iter().position(|c| c.id == campaign_id)
    }

    pub fn table(&self, campaign_id: u32) -> Option<&ProofTable> {
        self.index(campaign_id).map(|i| &self.tables[i])
    }
    pub fn table_mut(&mut self, campaign_id: u32) -> Option<&mut ProofTable> {
        self.index(campaign_id).map(move |i| &mut self.tables[i])
    }
    pub fn campaign(&self, campaign_id: u32) -> Option<&Campaign> {
        self.index(campaign_id).map(|i| &self.campaigns[i])
    }
    /// Replace a campaign's table (startup rebuild).
    pub fn set_table(&mut self, campaign_id: u32, t: ProofTable) {
        if let Some(i) = self.index(campaign_id) {
            self.tables[i] = t;
        }
    }

    /// PN-4.2 `refresh_proof_numbers` over every active campaign, in id order.
    pub fn refresh<G: ProofGraph + ?Sized>(&mut self, g: &G, seeds: &[PosId], seq: u64, now: f64) -> RefreshReport {
        let n = g.positions();
        let mut seen = IdSet::default();
        let seeds: Vec<PosId> = seeds.iter().copied().filter(|s| s.0 < n && seen.insert(s.0)).collect();
        let mut total = RefreshReport::default();
        if seeds.is_empty() {
            return total;
        }
        let order: Vec<usize> = {
            let act = active_campaigns(&self.campaigns);
            act.iter().map(|c| self.index(c.id).unwrap()).collect()
        };
        for i in order {
            let mut ctx = RefreshCtx { seq, now, gate_log: &mut self.gate_log };
            let r = refresh_campaign(g, &mut self.tables[i], &self.campaigns[i], &seeds, &self.cfg, &mut ctx);
            total.absorb(r);
        }
        total
    }

    /// PN-8.1/8.2/8.4: replay the batch's refresh calls in order.
    pub fn after_batch<G: ProofGraph + ?Sized>(&mut self, g: &G, calls: &[Vec<PosId>], seq: u64, now: f64) -> RefreshReport {
        let mut total = RefreshReport::default();
        for call in calls {
            total.absorb(self.refresh(g, call, seq, now));
        }
        total
    }

    /// Display only: refresh the entropy of the positions whose entropy
    /// inputs a batch changed without asking for a numbers refresh (backed
    /// values, analyses, claims: the writer records them), every active
    /// campaign, after [`Proofs::after_batch`].  Writes nothing but `h`.
    pub fn touch_entropy<G: ProofGraph + ?Sized>(&mut self, g: &G, touched: &[PosId]) -> u64 {
        if touched.is_empty() {
            return 0;
        }
        let mut seen = IdSet::default();
        let touched: Vec<PosId> = touched.iter().copied().filter(|t| seen.insert(t.0)).collect();
        let (visits, nodes) = (self.cfg.max_revisits.saturating_add(1), self.cfg.max_nodes);
        let order: Vec<usize> = active_campaigns(&self.campaigns).iter().map(|c| self.index(c.id).unwrap()).collect();
        let mut done = 0;
        for i in order {
            let goal = self.campaigns[i].goal;
            done += crate::refresh::touch_entropy(g, goal, &mut self.tables[i], &touched, visits, nodes);
        }
        done
    }

    /// Display only, a one-off for a live table: recompute the stored
    /// entropy of up to `count` rows with ids from `from` (in id order) of
    /// every active campaign, and carry the changes up (same caps as the
    /// writer's passes, plus the chunk).  Writes nothing but `h`, creates no
    /// row.  Returns the id to continue from (`None`: the end of the table)
    /// and the nodes recomputed.  Called in chunks so the writer, which
    /// takes the same lock, is held only for one chunk at a time.
    pub fn recompute_entropy<G: ProofGraph + ?Sized>(&mut self, g: &G, from: u64, count: u64) -> (Option<u64>, u64) {
        let count = count.max(1);
        let (visits, nodes) = (self.cfg.max_revisits.saturating_add(1), self.cfg.max_nodes.saturating_add(count));
        let order: Vec<usize> = active_campaigns(&self.campaigns).iter().map(|c| self.index(c.id).unwrap()).collect();
        let mut next: Option<u64> = None;
        let mut done = 0;
        for i in order {
            let goal = self.campaigns[i].goal;
            let take = usize::try_from(count).unwrap_or(usize::MAX);
            let mut ids: Vec<PosId> = self.tables[i].ids().filter(|id| id.0 >= from).take(take.saturating_add(1)).collect();
            let more = ids.len() > take;
            if more {
                let n = ids.pop().map(|id| id.0);
                next = match (next, n) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            done += crate::refresh::recompute_entropy(g, goal, &mut self.tables[i], &ids, visits, nodes);
        }
        (next, done)
    }

    /// PN-4.6 `root_numbers`: the root's row, else its leaf numbers (never logs).
    pub fn root_numbers<G: ProofGraph + ?Sized>(&self, g: &G, campaign_id: u32) -> Option<(u64, u64)> {
        let i = self.index(campaign_id)?;
        let c = &self.campaigns[i];
        if let Some(r) = self.tables[i].get(c.root) {
            return Some(r.numbers());
        }
        let node = g.node(c.root);
        let annoyance = self.cfg.gate.full(|| g.gate_row(c.root));
        let leaf = LeafInput { black_to_move: node.black_to_move, status: node.status, eval_cp: node.eval_cp };
        Some(numbers::leaf_numbers(leaf, c.goal, None, annoyance, false).0)
    }

    /// PN-4.6 `headline_numbers`: root numbers of the first active campaign.
    pub fn headline_numbers<G: ProofGraph + ?Sized>(&self, g: &G) -> (Option<u64>, Option<u64>) {
        match crate::campaign::headline_campaign(&self.campaigns) {
            None => (None, None),
            Some(c) => match self.root_numbers(g, c.id) {
                Some((p, d)) => (Some(p), Some(d)),
                None => (None, None),
            },
        }
    }

    /// PN-4.6 `views._proof_numbers_for`: numbers of the first active
    /// campaign; `None` (absent, not `(1, 1)`) where there is no row.
    pub fn numbers_for(&self, ids: &[PosId]) -> Vec<Option<(u64, u64)>> {
        let t = crate::campaign::headline_campaign(&self.campaigns).and_then(|c| self.table(c.id));
        ids.iter().map(|&id| t.and_then(|t| t.get(id)).map(|r| r.numbers())).collect()
    }

    /// Proof entropy in bits ([`crate::entropy`]) of the first active
    /// campaign, the campaign `numbers_for` serves, as the position's own
    /// page and `api/query` block show it ([`crate::refresh::own_entropy`]).
    /// A position with no value of its own takes the value its parents' rows
    /// give it ([`crate::refresh::parent_row_estimate`]), so a row and the
    /// position after the move agree (jean, 3-Dec).  `None` without an
    /// active campaign or for a position with no value at all; `+inf` where
    /// no proof is expected.
    pub fn entropy_for<G: ProofGraph + ?Sized>(&self, g: &G, id: PosId) -> Option<f64> {
        self.entropy_with_source(g, id).map(|(h, _)| h)
    }

    /// [`Proofs::entropy_for`] with whether the value is an estimate from a
    /// value (the position's own leaf, or its parents' row estimate) rather
    /// than combined from its moves: the display flag `entropy_estimate`
    /// (only ever `true` on a finite value).
    pub fn entropy_with_source<G: ProofGraph + ?Sized>(&self, g: &G, id: PosId) -> Option<(f64, bool)> {
        let c = crate::campaign::headline_campaign(&self.campaigns)?;
        if id.0 >= g.positions() {
            return None;
        }
        let t = self.table(c.id);
        let rows = |x| t.and_then(|t| t.get(x));
        match crate::refresh::own_entropy(g, c.goal, id, &rows) {
            Some(h) => Some((h, h.is_finite() && crate::refresh::is_leaf_estimate(g, c.goal, id, &rows))),
            None => crate::refresh::parent_row_estimate(g, c.goal, id).map(|h| (h, h.is_finite())),
        }
    }

    /// The entropy of the move row `parent -> e.child` on `parent`'s page
    /// and in its `api/query` moves: exactly what `parent`'s own entropy
    /// is combined from ([`crate::refresh::row_value`]).  The child's own
    /// value; for a child with none, the attacker's estimate from the move's
    /// value or the defender's fallback; `None` for an attacker's move with
    /// no value at all (left out of the min).
    pub fn row_entropy<G: ProofGraph + ?Sized>(&self, g: &G, parent: PosId, e: &av2_model::Edge) -> Option<f64> {
        self.row_entropy_with_source(g, parent, e).map(|(h, _)| h)
    }

    /// [`Proofs::row_entropy`] with the display flag `entropy_estimate`:
    /// `true` when the row's (finite) value is an estimate from a value (the
    /// move's or the child's own, or the defender's fallback) rather than
    /// combined from the child's moves.
    pub fn row_entropy_with_source<G: ProofGraph + ?Sized>(&self, g: &G, parent: PosId, e: &av2_model::Edge) -> Option<(f64, bool)> {
        let c = crate::campaign::headline_campaign(&self.campaigns)?;
        if parent.0 >= g.positions() || e.child.0 >= g.positions() {
            return None;
        }
        let t = self.table(c.id);
        let rows = |x| t.and_then(|t| t.get(x));
        let or_node = c.goal.is_or_node(g.node(parent).black_to_move);
        let h = crate::refresh::shown_row_value(g, c.goal, or_node, parent, e, &|| g.reply_fallback_cp(parent), &rows)?;
        if !h.is_finite() {
            return Some((h, false));
        }
        // Valued by the child itself: an estimate when the child's value is.
        let own = crate::refresh::own_entropy(g, c.goal, e.child, &rows);
        let estimate = match own {
            Some(_) => crate::refresh::is_leaf_estimate(g, c.goal, e.child, &rows),
            None => true,
        };
        Some((h, estimate))
    }
    /// PN-10.5 `recascade_proof`: refresh saturated open rows until a pass
    /// writes nothing.  Returns the census before, after, and the passes.
    pub fn recascade<G: ProofGraph + ?Sized>(
        &mut self,
        g: &G,
        keys: Option<&[PosId]>,
        chunk: usize,
        max_passes: u32,
        seq: u64,
    ) -> RecascadeReport {
        let before = self.census(g);
        let mut rep = RecascadeReport { before, ..Default::default() };
        for pass in 1..=max_passes {
            let seeds: Vec<PosId> = match keys {
                Some(k) => k.to_vec(),
                None => self.saturated_open_ids(g),
            };
            if seeds.is_empty() {
                rep.end = RecascadeEnd::NothingSaturated(pass);
                break;
            }
            let mut written = 0;
            for part in seeds.chunks(chunk.max(1)) {
                written += self.refresh(g, part, seq, 0.0).written;
            }
            rep.passes.push((seeds.len(), written, self.census(g)));
            if written == 0 {
                rep.end = RecascadeEnd::Fixpoint(pass);
                break;
            }
            if pass == max_passes {
                rep.end = RecascadeEnd::PassCap(max_passes);
            }
        }
        rep.after = self.census(g);
        rep
    }

    /// `(impossible, dn, pn)` over every campaign (PN-10.3 with campaign=None).
    pub fn census<G: ProofGraph + ?Sized>(&self, g: &G) -> (u64, u64, u64) {
        let mut out = (0, 0, 0);
        for t in &self.tables {
            out.0 += crate::frontier::saturated_open_count(g, t, crate::frontier::Saturation::Impossible);
            out.1 += crate::frontier::saturated_open_count(g, t, crate::frontier::Saturation::Dn);
            out.2 += crate::frontier::saturated_open_count(g, t, crate::frontier::Saturation::Pn);
        }
        out
    }

    /// Distinct ids of open rows with `pn >= INF or dn >= INF`, any campaign,
    /// in id order (v1's query has no order; id order is D3's choice).
    pub fn saturated_open_ids<G: ProofGraph + ?Sized>(&self, g: &G) -> Vec<PosId> {
        let mut v: Vec<u64> = Vec::new();
        for t in &self.tables {
            for (id, r) in t.explicit() {
                if (r.pn >= PROOF_INFINITY || r.dn >= PROOF_INFINITY) && g.node(id).status == Status::Unknown {
                    v.push(id.0);
                }
            }
            // Implicit rows are (0, INF) or (INF, 0): saturated when open.
            for id in t.ids() {
                if let Some(r) = t.get(id)
                    && (r == Row::PROVED || r == Row::REFUTED)
                    && g.node(id).status == Status::Unknown
                {
                    v.push(id.0);
                }
            }
        }
        v.sort_unstable();
        v.dedup();
        v.into_iter().map(PosId).collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RecascadeEnd {
    #[default]
    None,
    NothingSaturated(u32),
    Fixpoint(u32),
    PassCap(u32),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecascadeReport {
    pub before: (u64, u64, u64),
    pub after: (u64, u64, u64),
    /// `(seeds, rows written, census after)` per pass.
    pub passes: Vec<(usize, u64, (u64, u64, u64))>,
    pub end: RecascadeEnd,
}
