//! What the views read: the graph, plus the two facts that live outside it.

use av2_model::{Core, Ext, GraphRead, PosId, key::Key};

/// The read side of the store, as the views need it.
///
/// The graph (`av2-store`'s reader, or any [`GraphRead`]) holds the
/// positions; the deepest search of a position comes from the queue's
/// COMPLETED tasks and the opening names from the catalog, so a caller that
/// has them plugs them in here.
pub trait ViewSource {
    fn graph(&self) -> &dyn GraphRead;

    /// `ingest.searched_budgets` for one position: the budget of the deepest
    /// COMPLETED task with nodes, `None` when no search has reached it.
    fn searched_budget(&self, _id: PosId) -> Option<u64> {
        None
    }

    /// `views._line_readings_many(..., credit=True)` for one position:
    /// `(opening name, who named it)` when its canonical line crosses a named
    /// position, `None` when it does not or is not walkable.
    ///
    /// The default walks the canonical line (`lineage::line_to_root`, 96
    /// plies) and names it from [`ViewSource::opening_names`]; `None`
    /// without names.
    fn opening(&self, id: PosId) -> Option<(String, Option<String>)> {
        let names = self.opening_names()?;
        let line = crate::lineage::line_to_root(self.graph(), id, crate::lineage::LINEAGE_SEARCH_MAX_PLIES)?;
        Some(crate::openings::opening_and_credit_for_keys(names, &line.line_keys()))
    }

    /// The opening catalogue and the community names (`openings`,
    /// `community_names`), when the caller has them.
    fn opening_names(&self) -> Option<&dyn crate::openings::OpeningNames> {
        None
    }

    /// `views._proof_numbers_for`: `(pn, dn)` of the active campaign's
    /// `ProofNode`, `None` when the campaign has no row for it (never 1/1).
    fn proof_numbers(&self, _id: PosId) -> Option<(u64, u64)> {
        None
    }

    /// Display-only proof entropy in bits of the same campaign
    /// (`av2_proof::entropy`): `None` without one, `+inf` where no proof is
    /// expected.  Shown as "est. proof"; it changes nothing else.
    fn proof_entropy(&self, _id: PosId) -> Option<f64> {
        None
    }

    /// The same estimate for the move row `parent -> child` (by `mv`) of
    /// `parent`'s table: what `parent`'s own estimate is computed from, so a
    /// reply nobody has valued yet is estimated from `parent`'s eval.  The
    /// default reads the child's own estimate.
    fn move_entropy(&self, _parent: PosId, _mv: av2_model::Move, child: PosId) -> Option<f64> {
        self.proof_entropy(child)
    }

    /// Display-only estimate for a move row [`ViewSource::move_entropy`]
    /// leaves at `None` (an unexplored child with a positive eval for the
    /// campaign's side): the leaf rule on the move's own eval.  Never
    /// combined into the parent; shown as an estimate (`entropy_estimate`).
    /// The default has none.
    fn move_entropy_estimate(&self, _parent: PosId, _mv: av2_model::Move, _child: PosId) -> Option<f64> {
        None
    }

    /// What a move row shows: `(bits, estimate)`.  The row's own entropy
    /// when it has one (`estimate = false`), else the display-only estimate
    /// (`estimate = true`), else `(None, false)`.
    fn shown_move_entropy(&self, parent: PosId, mv: av2_model::Move, child: PosId) -> (Option<f64>, bool) {
        match self.move_entropy(parent, mv, child) {
            Some(h) => (Some(h), false),
            None => match self.move_entropy_estimate(parent, mv, child) {
                Some(h) => (Some(h), true),
                None => (None, false),
            },
        }
    }

    /// Whether `api/query` carries `entropy_bits` at all: true for a source
    /// backed by the proof tables (the server always is).  A source without
    /// them (the v1 golden replays) answers byte for byte as v1 did.
    fn serves_entropy(&self) -> bool {
        false
    }

    /// `views._pending_children` for one position: the states of its work in
    /// flight (PENDING task = queued, LEASED = running, COMPLETED whose ingest
    /// job is not applied yet = writing).
    fn pending(&self, _id: PosId) -> PendingSet {
        PendingSet::default()
    }

    /// `views._open_claims` for one open position: the unresolved
    /// `PendingClaim` kind, a mate claim winning over a tablebase one.
    fn open_claim(&self, _id: PosId) -> Option<ClaimKind> {
        None
    }
}

/// A state of work in flight on a row (`views.PENDING_ORDER`: the one
/// closest to changing the number first).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pending {
    Writing,
    Running,
    Queued,
}

impl Pending {
    /// v1's state name (`pending_state`).
    pub fn v1(self) -> &'static str {
        match self {
            Pending::Writing => "writing",
            Pending::Running => "running",
            Pending::Queued => "queued",
        }
    }
}

/// The set of [`Pending`] states of one position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingSet {
    pub writing: bool,
    pub running: bool,
    pub queued: bool,
}

impl PendingSet {
    /// `next(s for s in PENDING_ORDER if s in states)`.
    pub fn first(self) -> Option<Pending> {
        if self.writing {
            Some(Pending::Writing)
        } else if self.running {
            Some(Pending::Running)
        } else if self.queued {
            Some(Pending::Queued)
        } else {
            None
        }
    }

    /// `in_flight`: queued or running (what the header's summary counts).
    pub fn in_flight(self) -> bool {
        self.queued || self.running
    }
}

/// `PendingClaim.Kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClaimKind {
    Mate,
    Tb,
}

/// A bare graph: a source without searches or openings.
pub struct Bare<'a>(pub &'a dyn GraphRead);

impl ViewSource for Bare<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.0
    }
}

/// One position as the views read it (v1's `Position` row).
#[derive(Clone, Debug)]
pub struct Pos {
    pub id: PosId,
    pub core: Core,
    pub ext: Ext,
    pub fen: String,
    pub key: String,
}

impl Pos {
    pub fn load(g: &dyn GraphRead, id: PosId) -> Pos {
        let fen = g.fen(id).unwrap_or_default();
        let key = Key::of_canonical_fen(&fen).to_hex();
        Pos { id, core: g.core(id), ext: g.ext(id).unwrap_or_default(), fen, key }
    }

    /// The child of `e` as its parent `parent`'s page shows it: with claims on
    /// edges (D4) its `eval_cp` is the claim on that edge when the child has
    /// no search of its own (`GraphRead::edge_core`).
    pub fn load_edge(g: &dyn GraphRead, parent: PosId, e: &av2_model::Edge) -> Pos {
        let mut p = Pos::load(g, e.child);
        p.core = g.edge_core(parent, e);
        p
    }

    /// `pos.fen.split()[1] == 'w'` (the record's side-to-move flag, which
    /// the store keeps in step with the FEN).
    pub fn white_to_move(&self) -> bool {
        !self.core.black_to_move()
    }

    /// `ingest.best_known_eval`, White's side.
    pub fn best_known_eval(&self) -> Option<i32> {
        av2_rules::conv::best_known_eval(&self.core)
    }

    pub fn eval(&self) -> Option<i32> {
        self.core.eval().map(i32::from)
    }

    pub fn backed(&self) -> Option<i32> {
        self.core.backed().map(i32::from)
    }
}

/// A White-side value from the side to move of `white`.
#[inline]
pub fn to_mover(v: i32, white: bool) -> i32 {
    if white { v } else { -v }
}
