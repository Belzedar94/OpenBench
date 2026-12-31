//! The graph as the rules see it.
//!
//! `GraphRead` is implemented by the committed store (lock-free readers) and
//! by the writer's overlay (committed state plus the batch being computed).
//! `GraphWrite` is implemented by the overlay only: every change the rules
//! make goes through it and ends up in one log frame.
//!
//! Contract (the store enforces it):
//! - ids are dense and assigned by `create` in call order;
//! - `put_core` overwrites everything but `ext` and `version`, which the store
//!   manages (`version` becomes the batch's sequence number);
//! - `set_children` replaces the out-edge list of a position; children that
//!   were not in the old list gain `parent` in their parent list (a parent is
//!   listed once per child even when two moves lead to the same child);
//! - edges are never deleted (v1 never deletes them either).

use crate::id::PosId;
use crate::key::Fingerprint;
use crate::mv::Move;
use crate::record::{Core, Ext};
use serde::{Deserialize, Serialize};

/// An out-edge: the move and the child it leads to (v1 `Edge`: `move_uci`,
/// `child_id`; the parent is the block's owner).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct Edge {
    pub child: PosId,
    pub mv: Move,
}

/// A claim stored on an edge (owner decision D4): the eval a search of the
/// edge's parent seeded on the reply `mv` (CLM-1), White's point of view.
/// Only graphs that store claims on edges have any
/// ([`GraphRead::claims_on_edges`]); in v1's mode the claim is the child's
/// own `eval_cp`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct Claim {
    pub mv: Move,
    pub eval_cp: i16,
}

/// Reference to an immutable blob (analysis JSON, witness line, long FEN).
/// 0 = none.  Opaque outside the store.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BlobRef(pub u64);

impl BlobRef {
    pub const NONE: BlobRef = BlobRef(0);
    pub fn is_none(self) -> bool {
        self.0 == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    /// `create` was asked for a fingerprint that already has this id.
    Duplicate(PosId),
    /// An id at or beyond the number of positions.
    NoSuchPosition(PosId),
    /// More out-edges than one block holds (65,535).
    TooManyEdges(usize),
    /// A store-level failure (I/O, capacity); the batch is abandoned.
    Store(String),
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GraphError::Duplicate(id) => write!(f, "position already exists as {id}"),
            GraphError::NoSuchPosition(id) => write!(f, "no position {id}"),
            GraphError::TooManyEdges(n) => write!(f, "{n} out-edges do not fit in one block"),
            GraphError::Store(s) => write!(f, "store: {s}"),
        }
    }
}
impl std::error::Error for GraphError {}

pub trait GraphRead {
    /// Number of positions (ids are `0..len`).
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn core(&self, id: PosId) -> Core;
    fn ext(&self, id: PosId) -> Option<Ext>;
    /// Appends the out-edges of `id` to `out`, in the order they were set.
    fn children(&self, id: PosId, out: &mut Vec<Edge>);
    /// Appends the parents of `id` to `out`, in the order they were added.
    fn parents(&self, id: PosId, out: &mut Vec<PosId>);
    fn lookup(&self, fp: &Fingerprint) -> Option<PosId>;
    /// Canonical FEN, if the position has one stored.
    fn fen(&self, id: PosId) -> Option<String>;
    fn blob(&self, r: BlobRef) -> Option<Vec<u8>>;
    /// The FEN as the column holds it; the default is an empty entry (not
    /// stored, or kept as text).
    fn packed(&self, id: PosId) -> crate::fen::PackedFen {
        self.fen(id).and_then(|f| crate::fen::PackedFen::pack(&f)).unwrap_or_default()
    }

    // ---- D4: claims on the edge (`docs/landing.md` section 5).

    /// The claim mode of this graph: `false` = v1 (a claim is the child's own
    /// `eval_cp`, CLM-1.1), `true` = D4 (a claim lives on the edge of the
    /// search that made it).  One flag for every reader and the writer: a
    /// store keeps it in its control block.
    fn claims_on_edges(&self) -> bool {
        false
    }
    /// Appends the claims stored on the out-edges of `parent` (D4), in the
    /// order they were first written.  Empty in v1's mode.
    fn claims(&self, _parent: PosId, _out: &mut Vec<Claim>) {}
    /// The claim on `(parent, mv)`, if one is stored (D4).
    fn claim(&self, parent: PosId, mv: Move) -> Option<i16> {
        if !self.claims_on_edges() {
            return None;
        }
        let mut v = Vec::new();
        self.claims(parent, &mut v);
        v.iter().find(|c| c.mv == mv).map(|c| c.eval_cp)
    }
    /// Whether `core` shows the evals by the plain minimax (`av2_store::shown`)
    /// and not the stored ones: what the pages say of a value differs.
    fn plain_evals(&self) -> bool {
        false
    }

    /// What a number of the old net counts as (`av2_store::old_net`).
    fn as_old(&self, eval_cp: i16) -> i16 {
        eval_cp
    }
    /// What a number in the lines of `id`'s own search counts as, for readers
    /// that take it from the text: `core` and `claims` have it done already
    /// (`av2_store::old_net`).
    fn of_search(&self, _id: PosId, eval_cp: i16) -> i16 {
        eval_cp
    }

    /// The child of `e` as a reader that came from `parent` must see it: its
    /// own record, with `eval_cp` replaced by the claim on `(parent, e.mv)`
    /// when claims live on edges, the edge holds one and the child has no
    /// search of its own (`nodes_invested == 0`).  In v1's mode this is
    /// exactly `core(e.child)`: the claim already is the child's `eval_cp`.
    ///
    /// Every reader that reads a child's `eval_cp` through an edge goes
    /// through here (the backed contribution, the repetition walks, the proof
    /// numbers' leaves, the queue arms that rank children, the pages).
    fn edge_core(&self, parent: PosId, e: &Edge) -> Core {
        let mut c = self.core(e.child);
        if self.claims_on_edges()
            && let Some(v) = self.claim(parent, e.mv)
            && self.ext(e.child).is_none_or(|x| x.nodes_invested == 0)
        {
            c.eval_cp = v;
        }
        c
    }
}

pub trait GraphWrite: GraphRead {
    fn create(&mut self, fp: Fingerprint, fen: Option<&str>, core: Core) -> Result<PosId, GraphError>;
    fn put_core(&mut self, id: PosId, core: Core) -> Result<(), GraphError>;
    fn put_ext(&mut self, id: PosId, ext: Ext) -> Result<(), GraphError>;
    fn set_children(&mut self, parent: PosId, edges: &[Edge]) -> Result<(), GraphError>;
    fn put_blob(&mut self, bytes: &[u8]) -> Result<BlobRef, GraphError>;

    /// Store (or replace) the claim on `(parent, mv)` (D4).  Claims are never
    /// deleted, like edges.  Graphs that do not store claims refuse.
    fn put_claim(&mut self, parent: PosId, mv: Move, eval_cp: i16) -> Result<(), GraphError> {
        let _ = (parent, mv, eval_cp);
        Err(GraphError::Store("this graph does not store claims on edges".into()))
    }
    /// Switch the claim mode (the one flag of [`GraphRead::claims_on_edges`]).
    fn set_claims_on_edges(&mut self, on: bool) -> Result<(), GraphError> {
        if on == self.claims_on_edges() {
            return Ok(());
        }
        Err(GraphError::Store("this graph does not store claims on edges".into()))
    }
}
