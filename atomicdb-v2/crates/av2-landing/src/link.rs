//! POS-3: linking a node born outside `expand` to the children that already
//! exist, the click door and the relink on view, as inputs of the log (spec
//! section 2.4 and determinism register 17: a page view that writes is an
//! input, not a read).
//!
//! Each door is prepared outside the writer (the movegen: legal moves and
//! child keys) and applied by the writer; what to climb afterwards is
//! returned as seed lists for `av2_rules::climb::climb`.  The throttle of
//! the relink (one per `RELINK_ON_VIEW_SECONDS` per node, a cache entry in
//! v1) stays with the page: it decides whether to send the input at all.

use av2_expand::NewPosition;
use av2_model::{Edge, GraphRead, GraphWrite, Key, Move, PosId};
use av2_rules::RulesError;
use std::collections::BTreeSet;

/// `ATOMICDB_LINK_CHILDREN_AT_CREATION` (default on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkConfig {
    pub link_children_at_creation: bool,
}

impl Default for LinkConfig {
    fn default() -> Self {
        LinkConfig { link_children_at_creation: true }
    }
}

/// The legal moves of a position with the keys of their children, in
/// movegen order (two moves may share a child).
pub type Moves = Vec<(Move, Key)>;

/// The movegen half of a link: every legal move of `fen` with its child key.
pub fn prepare_moves(fen: &str) -> Result<Moves, RulesError> {
    let children = av2_chess::expansion(fen).map_err(|e| RulesError::Rejected(e.to_string()))?;
    children.into_iter().map(|c| Ok((Move::parse(&c.uci).map_err(|e| RulesError::Rejected(e.to_string()))?, c.key))).collect()
}

/// What a link did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Linked {
    /// Edges written.
    pub edges: usize,
    /// Every existing child the moves reached (v1 revives a tombstone among
    /// them: the queue's `Revive` input, D5).
    pub reached: Vec<PosId>,
    /// v1's return value: the reached children that are closed, or, when the
    /// link completed the move list (EXP-1.2) and none is closed, every
    /// reached child.  Not empty: the caller climbs.
    pub closed: Vec<PosId>,
    /// EXP-1.2: the link completed the move list and marked the node expanded.
    pub marked: bool,
    /// Every move the link looked at had an existing child.
    pub all_found: bool,
}

/// EXP-1.2 `mark_expanded_if_complete(pos, legal)` (v1 #373, after the
/// spec; `rules-port-status.md`): an open, unexpanded node with at least one
/// legal move and an edge on every one of them becomes `expanded`, with
/// EXP-1.1's side effects on the children of those edges (revival: they are
/// returned for the queue's `Revive`; the reachability mark when the node is
/// reachable).  No edge is written, no position created.  Returns the
/// children when it marked.  A position a provari proof closed is marked too
/// (a proof has one of its replies, or some): the length of its mate is the
/// replies' once all are there.  Nothing else happens to those children.
pub fn mark_expanded_if_complete(g: &mut dyn GraphWrite, pos: PosId, legal: &Moves) -> Result<Option<Vec<PosId>>, RulesError> {
    let core = g.core(pos);
    let proved = av2_rules::read::by_provari(&core);
    if !(core.is_open() || proved) || core.expanded() || legal.is_empty() {
        return Ok(None);
    }
    let mut edges = Vec::new();
    g.children(pos, &mut edges);
    let mut kids = Vec::with_capacity(legal.len());
    for (mv, _) in legal {
        match edges.iter().find(|e| e.mv == *mv) {
            Some(e) => kids.push(e.child),
            None => return Ok(None),
        }
    }
    let mut c = core;
    c.set_flag(av2_model::record::F_EXPANDED, true);
    g.put_core(pos, c)?;
    if proved {
        return Ok(Some(Vec::new()));
    }
    kids.sort();
    kids.dedup();
    if core.flag(av2_model::record::F_REACHABLE) {
        for &k in &kids {
            let mut kc = g.core(k);
            if !kc.flag(av2_model::record::F_REACHABLE) {
                kc.set_flag(av2_model::record::F_REACHABLE, true);
                g.put_core(k, kc)?;
            }
        }
    }
    Ok(Some(kids))
}

/// POS-3.1 `link_existing_children(pos, moves)`: an edge from `pos` for
/// every move whose child already exists (unless `(pos, move)` has one),
/// nothing created; a closed or expanded `pos` is left alone.
pub fn link_existing_children(g: &mut dyn GraphWrite, cfg: LinkConfig, pos: PosId, moves: &Moves) -> Result<Linked, RulesError> {
    let core = g.core(pos);
    if !cfg.link_children_at_creation || core.expanded() || !core.is_open() || moves.is_empty() {
        return Ok(Linked::default());
    }
    let mut edges = Vec::new();
    g.children(pos, &mut edges);
    let had = edges.len();
    let mut reached: Vec<PosId> = Vec::new();
    let mut all_found = true;
    for (mv, key) in moves {
        let Some(child) = av2_expand::find(g, key).map_err(|e| RulesError::Rejected(e.to_string()))? else {
            all_found = false;
            continue;
        };
        if !reached.contains(&child) {
            reached.push(child);
        }
        if !edges.iter().any(|e| e.mv == *mv) {
            edges.push(Edge { child, mv: *mv });
        }
    }
    if edges.len() > had {
        g.set_children(pos, &edges)?;
    }
    // v1 returns them from a dict keyed by child key; the order only seeds
    // a climb.  Sorted by id here (D3).
    reached.sort();
    let closed: Vec<PosId> = reached.iter().copied().filter(|&c| !g.core(c).is_open()).collect();
    Ok(Linked { edges: edges.len() - had, reached, closed, marked: false, all_found })
}

/// EXP-1.2 after a link: when every move the link looked at was found, mark
/// the node against its whole legal list `legal`; a mark makes v1's return
/// value non-empty (every reached child when none is closed) and adds the
/// children of all the node's edges to the revival list.
fn complete_after_link(g: &mut dyn GraphWrite, pos: PosId, legal: &Moves, l: &mut Linked) -> Result<(), RulesError> {
    if !l.all_found || l.reached.is_empty() {
        return Ok(());
    }
    if let Some(kids) = mark_expanded_if_complete(g, pos, legal)? {
        l.marked = true;
        if l.closed.is_empty() {
            l.closed = l.reached.clone();
        }
        for k in kids {
            if !l.reached.contains(&k) {
                l.reached.push(k);
            }
        }
    }
    Ok(())
}

/// A climb to run after a door: `backup_cascade(cascade)` then
/// `backup_backed_evals(backed)` (`settle_linked_children`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Climb {
    pub cascade: Vec<PosId>,
    pub backed: Vec<PosId>,
}

impl Climb {
    pub fn is_empty(&self) -> bool {
        self.cascade.is_empty() && self.backed.is_empty()
    }
}

/// `settle_linked_children(pos, parent_keys)`: the cascade from `pos`, the
/// ascent from `pos` and the given parents.
pub fn settle(pos: PosId, parents: &[PosId]) -> Climb {
    let mut backed = vec![pos];
    backed.extend_from_slice(parents);
    Climb { cascade: vec![pos], backed }
}

/// The outcome of a door.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoorOutcome {
    /// The node the door is about (created or found).
    pub pos: Option<PosId>,
    pub created: bool,
    pub linked: Linked,
    pub climb: Climb,
}

/// `get_or_create_position_linked(fen, campaign)` (the FEN jump, the opening
/// jump, the public request API, the PV walk): the position, created if
/// missing and then linked to its existing children; the caller climbs with
/// `settle` when a linked child is closed.
pub fn create_linked(
    g: &mut dyn GraphWrite,
    cfg: LinkConfig,
    p: &NewPosition,
    campaign: Option<u32>,
    moves: &Moves,
) -> Result<DoorOutcome, RulesError> {
    let (id, created) = av2_expand::get_or_create_position(g, p, campaign).map_err(|e| RulesError::Rejected(e.to_string()))?;
    let mut linked = if created { link_existing_children(g, cfg, id, moves)? } else { Linked::default() };
    if created {
        // EXP-1.2: a node born with an edge on every legal move is complete.
        complete_after_link(g, id, moves, &mut linked)?;
    }
    Ok(DoorOutcome { pos: Some(id), created, linked, climb: Climb::default() })
}

/// `views._materialise_child(pos, uci)`: the click on a move (`goto`, a
/// request of a move from the move table).  The child is made with the
/// parent's campaign and linked at birth, the edge from the parent written
/// unless `(parent, move)` has one; a link to a closed child settles the
/// child with the parent, else a closed child climbs from the parent.
pub fn materialise_child(
    g: &mut dyn GraphWrite,
    cfg: LinkConfig,
    parent: PosId,
    mv: Move,
    child: &NewPosition,
    child_moves: &Moves,
    parent_moves: Option<&Moves>,
) -> Result<DoorOutcome, RulesError> {
    let campaign = g.ext(parent).map(|e| e.campaign).filter(|&c| c != 0);
    let mut out = create_linked(g, cfg, child, campaign, child_moves)?;
    let id = out.pos.expect("create_linked returns the position");
    let mut edges = Vec::new();
    g.children(parent, &mut edges);
    let made = !edges.iter().any(|e| e.mv == mv);
    if made {
        edges.push(Edge { child: id, mv });
        g.set_children(parent, &edges)?;
    }
    // EXP-1.2: the click that wrote the parent's last missing edge completes
    // it (`complete_parent=True`, the default; `None` is v1's `False`).
    let mut parent_marked = false;
    if made
        && let Some(legal) = parent_moves
        && let Some(kids) = mark_expanded_if_complete(g, parent, legal)?
    {
        parent_marked = true;
        for k in kids {
            if !out.linked.reached.contains(&k) {
                out.linked.reached.push(k);
            }
        }
    }
    if !out.linked.closed.is_empty() {
        out.climb = settle(id, &[parent]);
    } else if !g.core(id).is_open() || parent_marked {
        out.climb = Climb { cascade: vec![parent], backed: vec![parent] };
    }
    if !out.linked.reached.contains(&id) {
        out.linked.reached.push(id); // a new route to the child: revival
    }
    Ok(out)
}

/// `views._relink_on_view(pos, legal_ucis)`: link the legal moves that have
/// no edge yet (`moves` with the child keys the page has at hand), and
/// settle with every parent of `pos` (distinct, parent-list order) when a
/// linked child is closed.
pub fn relink_on_view(g: &mut dyn GraphWrite, cfg: LinkConfig, pos: PosId, moves: &Moves) -> Result<DoorOutcome, RulesError> {
    let core = g.core(pos);
    if core.expanded() || !core.is_open() || moves.is_empty() || !cfg.link_children_at_creation {
        return Ok(DoorOutcome { pos: Some(pos), ..DoorOutcome::default() });
    }
    let mut edges = Vec::new();
    g.children(pos, &mut edges);
    let linked: BTreeSet<Move> = edges.iter().map(|e| e.mv).collect();
    let missing: Moves = moves.iter().filter(|(mv, _)| !linked.contains(mv)).copied().collect();
    let mut l = if missing.is_empty() { Linked::default() } else { link_existing_children(g, cfg, pos, &missing)? };
    if missing.is_empty() {
        // EXP-1.2: every legal move already has its edge.
        if let Some(kids) = mark_expanded_if_complete(g, pos, moves)? {
            l.marked = true;
            l.closed = kids.clone();
            l.reached = kids;
        }
    } else {
        complete_after_link(g, pos, moves, &mut l)?;
    }
    let mut out = DoorOutcome { pos: Some(pos), created: false, linked: l, climb: Climb::default() };
    if !out.linked.closed.is_empty() {
        let mut parents = Vec::new();
        g.parents(pos, &mut parents);
        let mut seen = BTreeSet::new();
        parents.retain(|p| seen.insert(*p));
        out.climb = settle(pos, &parents);
    }
    Ok(out)
}

/// `views._complete_parent(pos)` (EXP-1.2): the request doors
/// (`_request_children`, `_request_moves`) materialise each requested move
/// with `complete_parent=False` and then call this once after the loop,
/// also when no edge was written (a node already complete before the request
/// is caught): mark, then `settle_linked_children(pos)`.  `legal` is the
/// node's whole legal list.  A node left unmarked climbs nothing.
pub fn complete_parent(g: &mut dyn GraphWrite, pos: PosId, legal: &Moves) -> Result<DoorOutcome, RulesError> {
    let mut out = DoorOutcome { pos: Some(pos), ..DoorOutcome::default() };
    if let Some(kids) = mark_expanded_if_complete(g, pos, legal)? {
        out.linked.marked = true;
        out.linked.reached = kids;
        out.climb = settle(pos, &[]);
    }
    Ok(out)
}

/// The keys of children as `GraphRead` sees them (tests).
pub fn child_ids(g: &dyn GraphRead, pos: PosId) -> Vec<PosId> {
    let mut v = Vec::new();
    g.children(pos, &mut v);
    v.into_iter().map(|e| e.child).collect()
}
