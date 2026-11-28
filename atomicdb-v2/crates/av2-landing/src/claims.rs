//! Claims: the evals a pass seeds on the replies it names (CLM-1, CLM-2).
//!
//! [`ClaimMode::Child`] is v1 exactly: the claim is the child's own
//! `eval_cp`, written when the child has none, or replacing an earlier claim
//! when the pass arbitrates and the child has no search of its own and no
//! weighted backed value (`_seed_child_eval`).  It is what the golden cases
//! replay against.
//!
//! [`ClaimMode::Edge`] is owner decision D4 (claims stored on the edge of
//! the search that made them, not on the child): see `docs/landing.md`,
//! "D4".  The storage is not in the graph format yet; the mode refuses to
//! run until it is.

use av2_model::{GraphWrite, Move, PosId};
use av2_rules::RulesError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClaimMode {
    /// v1: the claim is the child's `eval_cp` (CLM-1.1).
    #[default]
    Child,
    /// D4: the claim is stored on the edge (parent, move).
    Edge,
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
    _parent: PosId,
    _mv: Move,
    child: PosId,
    ev: i16,
    seed_arbitrates: bool,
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
                // v1 rewrites the same value (and `updated`); nothing to store.
                return Ok(ClaimOutcome::Unchanged);
            }
            c.eval_cp = ev;
            g.put_core(child, c)?;
            Ok(ClaimOutcome::Reseeded)
        }
        ClaimMode::Edge => Err(RulesError::NotImplemented("D4 claims on the edge (storage not in the graph format yet)")),
    }
}
