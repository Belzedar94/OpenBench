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
    fn opening(&self, _id: PosId) -> Option<(String, Option<String>)> {
        None
    }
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
