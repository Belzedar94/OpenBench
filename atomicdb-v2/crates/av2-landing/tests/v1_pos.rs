//! EXP-1.2 (v1 #373, `test_expand_complete.py`) for the rule itself and the
//! request doors (`_request_children` / `_request_moves`: a click per move
//! with `complete_parent=False`, then `_complete_parent(pos)` once), ported
//! by rules-core.  The click and birth cases are in `v1_ported.rs`.

mod v1_common;

use av2_chess as chess;
use av2_expand::NewPosition;
use av2_landing::link::{self, LinkConfig, Moves};
use av2_model::record::F_REACHABLE;
use av2_model::{Closure, GraphRead, Move, PosId, Proof, Status};
use av2_store::mem::MemGraph;
use v1_common::*;

struct Fx {
    g: MemGraph,
    parent: PosId,
    legal: Vec<String>,
    moves: Moves,
    children: Vec<(String, Option<PosId>)>,
}

/// `_Fixture.setUp`: the start position, 1.e4 under it, and every reply's
/// position created (unlinked).
fn fixture() -> Fx {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    let after_e4 = after(&["e2e4"]);
    let parent = pos(&mut g, &after_e4);
    edge(&mut g, root, "e2e4", parent);
    let legal = chess::legal_moves(&after_e4).unwrap();
    let moves = link::prepare_moves(&after_e4).unwrap();
    let children = legal.iter().map(|u| (u.clone(), Some(pos(&mut g, &after_from(&after_e4, &[u]))))).collect();
    Fx { g, parent, legal, moves, children }
}

impl Fx {
    fn kid(&self, uci: &str) -> PosId {
        self.children.iter().find(|(u, _)| u == uci).and_then(|(_, c)| *c).unwrap()
    }
    /// `_link(ucis)`.
    fn link(&mut self, ucis: &[String]) {
        for u in ucis {
            let c = self.kid(u);
            edge(&mut self.g, self.parent, u, c);
        }
    }
    /// `_close_as_white_win(children)`.
    fn close_children(&mut self) {
        let kids: Vec<PosId> = self.children.iter().filter_map(|(_, c)| *c).collect();
        for c in kids {
            set_core(&mut self.g, c, |core| {
                core.set_status(Status::WhiteWin, Closure::Minimax, Proof::None);
                core.clock_slack = 100;
            });
        }
    }
    /// `POST api/request-children` (the part of `_request_children` that
    /// writes the graph): a click per move with `complete_parent=False`,
    /// each move whose child exists or that the cap allows, then
    /// `_complete_parent(pos)`; the climbs the doors return.
    fn request(&mut self, cap: Option<usize>) {
        let fen = self.g.fen(self.parent).unwrap();
        let mut bought = 0;
        for u in self.legal.clone() {
            let child_fen = after_from(&fen, &[&u]);
            let exists = lookup(&self.g, &child_fen).is_some();
            if !exists {
                if cap.is_some_and(|c| bought >= c) {
                    continue; // batch-cap
                }
                bought += 1;
            }
            let new = NewPosition::from_fen(&child_fen).unwrap();
            let child_moves = link::prepare_moves(&child_fen).unwrap();
            let out = link::materialise_child(
                &mut self.g,
                LinkConfig::default(),
                self.parent,
                Move::parse(&u).unwrap(),
                &new,
                &child_moves,
                None,
            )
            .unwrap();
            if !out.climb.is_empty() {
                run_climb(&mut self.g, &out.climb.cascade, &out.climb.backed);
            }
        }
        let out = link::complete_parent(&mut self.g, self.parent, &self.moves).unwrap();
        if !out.climb.is_empty() {
            run_climb(&mut self.g, &out.climb.cascade, &out.climb.backed);
        }
    }
}

// ------------------------------------------------------------ MarkExpandedIfCompleteTests

/// test_expand_complete.py::MarkExpandedIfCompleteTests::test_one_legal_move_without_an_edge_leaves_the_node_as_it_was
#[test]
fn one_legal_move_without_an_edge_leaves_the_node_as_it_was() {
    let mut f = fixture();
    let all_but_last = f.legal[..f.legal.len() - 1].to_vec();
    f.link(&all_but_last);
    assert_eq!(link::mark_expanded_if_complete(&mut f.g, f.parent, &f.moves).unwrap(), None);
    assert!(!f.g.core(f.parent).expanded());
}

/// test_expand_complete.py::MarkExpandedIfCompleteTests::test_an_edge_on_every_legal_move_marks_it_once
#[test]
fn an_edge_on_every_legal_move_marks_it_once() {
    let mut f = fixture();
    let all = f.legal.clone();
    f.link(&all);
    let positions = f.g.len();
    let mut before = Vec::new();
    f.g.children(f.parent, &mut before);
    assert!(link::mark_expanded_if_complete(&mut f.g, f.parent, &f.moves).unwrap().is_some());
    assert!(f.g.core(f.parent).expanded());
    // Nothing written but the mark.
    let mut now = Vec::new();
    f.g.children(f.parent, &mut now);
    assert_eq!((now.len(), f.g.len()), (before.len(), positions));
    assert_eq!(link::mark_expanded_if_complete(&mut f.g, f.parent, &f.moves).unwrap(), None);
}

/// test_expand_complete.py::MarkExpandedIfCompleteTests::test_a_closed_node_is_left_alone
/// (and `test_a_stale_row_does_not_mark_a_node_closed_meanwhile`: the single
/// writer always reads the row as it is now)
#[test]
fn a_closed_node_is_left_alone() {
    for status in [Status::Draw, Status::WhiteWin] {
        let mut f = fixture();
        let all = f.legal.clone();
        f.link(&all);
        set_core(&mut f.g, f.parent, |c| c.set_status(status, Closure::Minimax, Proof::None));
        assert_eq!(link::mark_expanded_if_complete(&mut f.g, f.parent, &f.moves).unwrap(), None);
        assert!(!f.g.core(f.parent).expanded());
    }
}

/// v2 only: a provari proof closes a position with some of its replies.  When
/// all of them are there it is marked, for the length of its mate; its
/// children are not revived.
#[test]
fn a_position_a_proof_closed_is_marked_too() {
    let mut f = fixture();
    let all = f.legal.clone();
    f.link(&all[1..]);
    set_core(&mut f.g, f.parent, |c| c.set_status(Status::WhiteWin, Closure::Solve, Proof::Provari));
    assert_eq!(link::mark_expanded_if_complete(&mut f.g, f.parent, &f.moves).unwrap(), None);
    f.link(&all[..1]);
    assert_eq!(link::mark_expanded_if_complete(&mut f.g, f.parent, &f.moves).unwrap(), Some(vec![]));
    assert!(f.g.core(f.parent).expanded());
}

/// test_expand_complete.py::MarkExpandedIfCompleteTests::test_the_side_effects_of_expand_on_the_children
/// (the revival of a dead child is the queue's `Revive` with the returned
/// children, D5)
#[test]
fn the_side_effects_of_expand_on_the_children() {
    let mut f = fixture();
    let all = f.legal.clone();
    f.link(&all);
    let (dead, unmarked) = (f.kid("e7e5"), f.kid("d7d5"));
    set_core(&mut f.g, unmarked, |c| c.set_flag(F_REACHABLE, false));
    set_core(&mut f.g, f.parent, |c| c.set_flag(F_REACHABLE, true));
    let kids = link::mark_expanded_if_complete(&mut f.g, f.parent, &f.moves).unwrap().unwrap();
    assert!(kids.contains(&dead), "returned for the queue's revival");
    assert!(f.g.core(unmarked).flag(F_REACHABLE));
}

// ------------------------------------------------------------ RequestChildrenCompletesTests

/// test_expand_complete.py::RequestChildrenCompletesTests::test_every_reply_closed_closes_the_parent_without_its_search
#[test]
fn every_reply_closed_closes_the_parent_without_its_search() {
    let mut f = fixture();
    f.close_children();
    f.request(None);
    let p = f.g.core(f.parent);
    assert!(p.expanded());
    assert_eq!((p.status(), p.closure()), (Status::WhiteWin, Closure::Minimax));
}

/// test_expand_complete.py::RequestChildrenCompletesTests::test_already_linked_replies_complete_the_parent_too
#[test]
fn already_linked_replies_complete_the_parent_too() {
    let mut f = fixture();
    let all = f.legal.clone();
    f.link(&all);
    f.close_children();
    f.request(None);
    assert_eq!(f.g.core(f.parent).status(), Status::WhiteWin);
}

/// test_expand_complete.py::RequestChildrenCompletesTests::test_one_reply_without_an_edge_keeps_the_parent_open
/// (`CHILDREN_REQUEST_CAP = 0`: the reply whose position does not exist is
/// not bought)
#[test]
fn one_reply_without_an_edge_keeps_the_parent_open() {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    let after_e4 = after(&["e2e4"]);
    let parent = pos(&mut g, &after_e4);
    edge(&mut g, root, "e2e4", parent);
    let legal = chess::legal_moves(&after_e4).unwrap();
    let missing = legal.last().unwrap().clone();
    let children =
        legal.iter().map(|u| (u.clone(), if *u == missing { None } else { Some(pos(&mut g, &after_from(&after_e4, &[u]))) })).collect();
    let mut f = Fx { g, parent, legal, moves: link::prepare_moves(&after_e4).unwrap(), children };
    f.close_children();
    f.request(Some(0));
    assert!(try_child(&f.g, f.parent, &missing).is_none());
    let p = f.g.core(f.parent);
    assert!(!p.expanded());
    assert_eq!(p.status(), Status::Unknown);
}

/// test_expand_complete.py::RequestChildrenCompletesTests::test_an_open_reply_completes_the_list_but_closes_nothing
#[test]
fn an_open_reply_completes_the_list_but_closes_nothing() {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    let after_e4 = after(&["e2e4"]);
    let parent = pos(&mut g, &after_e4);
    edge(&mut g, root, "e2e4", parent);
    let legal = chess::legal_moves(&after_e4).unwrap();
    let missing = legal.last().unwrap().clone();
    let children =
        legal.iter().map(|u| (u.clone(), if *u == missing { None } else { Some(pos(&mut g, &after_from(&after_e4, &[u]))) })).collect();
    let mut f = Fx { g, parent, legal, moves: link::prepare_moves(&after_e4).unwrap(), children };
    f.close_children();
    f.request(None);
    let p = f.g.core(f.parent);
    assert!(p.expanded());
    assert_eq!(p.status(), Status::Unknown);
}
