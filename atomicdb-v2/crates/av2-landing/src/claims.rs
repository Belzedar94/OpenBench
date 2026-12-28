//! Claims: the evals a pass seeds on the replies it names (CLM-1, CLM-2).
//!
//! [`ClaimMode::Child`] is v1 exactly: the claim is the child's own
//! `eval_cp`, written when the child has none, or replacing an earlier claim
//! when the pass arbitrates and the child has no search of its own and no
//! weighted backed value (`_seed_child_eval`).  It is what the golden cases
//! replay against.
//!
//! [`ClaimMode::Edge`] is owner decision D4 (claims stored on the edge of
//! the search that made them, not on the child): `GraphWrite::put_claim`,
//! read back by every reader through `GraphRead::edge_core`.  See
//! `docs/landing.md` section 5 for every behavioural difference.
//!
//! The mode is the graph's (`GraphRead::claims_on_edges`, kept in the
//! store's control block): [`ClaimMode::of`] reads it, so the writer and the
//! readers cannot disagree.

use av2_model::record::F_NEW_NET;
use av2_model::{GraphRead, GraphWrite, Move, PosId};
use av2_rules::RulesError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClaimMode {
    /// v1: the claim is the child's `eval_cp` (CLM-1.1).
    #[default]
    Child,
    /// D4: the claim is stored on the edge (parent, move).
    Edge,
}

impl ClaimMode {
    /// The mode of a graph (its one flag, `GraphRead::claims_on_edges`).
    pub fn of(g: &dyn GraphRead) -> ClaimMode {
        if g.claims_on_edges() { ClaimMode::Edge } else { ClaimMode::Child }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// Written, with a value different from the child's previous `eval_cp`:
    /// the child joins `reseeded` (CLM-3.1).
    Reseeded,
    /// Written with the value it already had.
    Unchanged,
    /// Not written (the child is closed, searched, backed, or already
    /// claimed and the pass does not arbitrate).
    Refused,
}

/// CLM-1.1 `_seed_child_eval(child, ev, refresh=seed_arbitrates)` with the
/// caller's pre-check (`ingest_analysis` lines 1084-1092).  In v1 the
/// pre-check reads the row loaded with the edge and the conditional UPDATE
/// re-checks in the database; with one writer both read the same record.
pub fn seed_claim(
    g: &mut dyn GraphWrite,
    mode: ClaimMode,
    parent: PosId,
    mv: Move,
    child: PosId,
    ev: i16,
    seed_arbitrates: bool,
    new_net: bool,
) -> Result<ClaimOutcome, RulesError> {
    match mode {
        ClaimMode::Child => {
            let mut c = g.core(child);
            if !c.is_open() {
                return Ok(ClaimOutcome::Refused);
            }
            let ext = g.ext(child).unwrap_or_default();
            let unsearched = ext.nodes_invested == 0 && ext.backed_nodes == 0;
            if !(c.eval().is_none() || (seed_arbitrates && unsearched)) {
                return Ok(ClaimOutcome::Refused);
            }
            if c.eval() == Some(ev) {
                // v1 rewrites the same value (and `updated`); nothing to store
                // but who gave it.
                if c.flag(F_NEW_NET) != new_net {
                    c.set_eval(ev, new_net);
                    g.put_core(child, c)?;
                }
                return Ok(ClaimOutcome::Unchanged);
            }
            c.set_eval(ev, new_net);
            g.put_core(child, c)?;
            Ok(ClaimOutcome::Reseeded)
        }
        ClaimMode::Edge => {
            // D4 (docs/landing.md section 5): the claim is the edge's.  A
            // closed child or one with a search of its own is never read
            // through the edge (`edge_core`), so nothing is stored for it.
            // CLM-2 decides per edge: a claim is written when the edge has
            // none, refreshed only by an arbitrating pass.
            let c = g.core(child);
            if !c.is_open() || g.ext(child).is_some_and(|x| x.nodes_invested > 0) {
                return Ok(ClaimOutcome::Refused);
            }
            match g.claim(parent, mv) {
                Some(old) if !seed_arbitrates => {
                    let _ = old;
                    Ok(ClaimOutcome::Refused)
                }
                Some(old) if old == ev => Ok(ClaimOutcome::Unchanged),
                _ => {
                    g.put_claim(parent, mv, ev)?;
                    Ok(ClaimOutcome::Reseeded)
                }
            }
        }
    }
}
