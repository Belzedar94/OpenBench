//! Mate lines and the bounded exhaustive proof (rules MPV-1.1, MPV-1.2,
//! MPV-2.1, MPV-2.2), `atomicdb/logic.py` line by line, with one change the
//! owner decided (D1): the wall-clock `deadline` of v1 becomes a [`Steps`]
//! budget that counts work, so the same input always gives the same answer.
//!
//! A *step* is one position entered by the proof (v1's `visited`, counted
//! on entry, root included) or one ply walked by [`verify_mate_pv`] /
//! [`walk_pv`].  Where v1 asks `time.monotonic() >= deadline`, the port asks
//! [`Steps::exhausted`]; where v1 does work, the port spends.  `Steps::unlimited()`
//! is v1 with `deadline=None`.

use crate::{Result, apply_move, canonical_fen, immediate_end, legal_moves, terminal_status};
use av2_model::Status;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// The shared work budget that replaces v1's monotonic deadline (D1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Steps {
    left: u64,
    spent: u64,
}

impl Steps {
    pub fn new(steps: u64) -> Steps {
        Steps { left: steps, spent: 0 }
    }
    /// v1 with `deadline=None`.
    pub fn unlimited() -> Steps {
        Steps::new(u64::MAX)
    }
    /// v1's `deadline is not None and monotonic() >= deadline`.
    #[inline]
    pub fn exhausted(&self) -> bool {
        self.left == 0
    }
    #[inline]
    pub fn spend(&mut self) {
        if self.left != u64::MAX {
            self.left = self.left.saturating_sub(1);
        }
        self.spent += 1;
    }
    pub fn left(&self) -> u64 {
        self.left
    }
    pub fn spent(&self) -> u64 {
        self.spent
    }
}

/// `logic.verify_mate_pv`: the PV is legal ply by ply, never repeats a
/// position (canonical FEN), no position before its end is terminal, and the
/// end is terminal and won by `winner_white`.  An empty PV judges the root.
pub fn verify_mate_pv(root_fen: &str, pv: &[&str], winner_white: bool, steps: &mut Steps) -> Result<bool> {
    let mut fen = canonical_fen(root_fen);
    let mut seen = HashSet::new();
    seen.insert(fen.clone());
    for uci in pv {
        if steps.exhausted() {
            return Ok(false);
        }
        steps.spend();
        if terminal_status(&fen)?.is_some() {
            return Ok(false);
        }
        if !legal_moves(&fen)?.iter().any(|m| m == uci) {
            return Ok(false);
        }
        fen = apply_move(&fen, uci)?;
        if !seen.insert(fen.clone()) {
            return Ok(false);
        }
    }
    if steps.exhausted() {
        return Ok(false);
    }
    steps.spend();
    let want = if winner_white { Status::WhiteWin } else { Status::BlackWin };
    Ok(terminal_status(&fen)? == Some(want))
}

/// `logic.walk_pv`: the canonical positions of a PV, `[root, after 1 ply,
/// ...]`, with `verify_mate_pv`'s per-ply checks; says nothing of the end.
pub fn walk_pv(root_fen: &str, pv: &[&str], steps: &mut Steps) -> Result<Option<Vec<String>>> {
    let mut fen = canonical_fen(root_fen);
    let mut fens = vec![fen.clone()];
    let mut seen = HashSet::new();
    seen.insert(fen.clone());
    for uci in pv {
        if steps.exhausted() {
            return Ok(None);
        }
        steps.spend();
        if terminal_status(&fen)?.is_some() {
            return Ok(None);
        }
        if !legal_moves(&fen)?.iter().any(|m| m == uci) {
            return Ok(None);
        }
        fen = apply_move(&fen, uci)?;
        if !seen.insert(fen.clone()) {
            return Ok(None);
        }
        fens.push(fen.clone());
    }
    Ok(Some(fens))
}

/// The verdict of [`prove_forced_mate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Proven,
    NoMate,
    Inconclusive,
}

impl Verdict {
    pub fn v1(self) -> &'static str {
        match self {
            Verdict::Proven => "PROVEN",
            Verdict::NoMate => "NO_MATE",
            Verdict::Inconclusive => "INCONCLUSIVE",
        }
    }
}

/// What a proof returns: the verdict, the worst reversible run of the proven
/// strategy (MPV-2.2, only for `Proven`), and the positions it entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proof {
    pub verdict: Verdict,
    pub worst_run: Option<u32>,
    pub visited: u64,
}

struct Exhausted;

/// What the proof asks the movegen about a node, remembered for the rest of
/// the proof.  Like v1's process memo (MPV-2.3) it never changes an answer
/// or a count: it only stops asking the same question twice.
///
/// `Node`: the legal moves and the terminal flag, asked of every position
/// entered.  `Kids`: the canonical child of every move and whether it resets
/// the fifty-move counter, asked only of positions the search expands (not
/// of leaves at the horizon), with one library call (`pf::children`: one
/// fresh position per child, exactly `get_fen(fen, [move])`).
struct Node {
    moves_empty: bool,
    terminal: bool,
}

struct Kids {
    moves: Vec<String>,
    children: Vec<String>,
    zeroing: Vec<bool>,
}

#[derive(Default)]
struct Memo {
    nodes: HashMap<String, Rc<Node>>,
    kids: HashMap<String, Rc<Kids>>,
}

impl Memo {
    fn node(&mut self, fen: &str) -> Result<Rc<Node>> {
        if let Some(n) = self.nodes.get(fen) {
            return Ok(n.clone());
        }
        let moves = legal_moves(fen)?;
        // `not moves or _immediate_end(fen)`: the flag is only asked when
        // there are moves.
        let terminal = moves.is_empty() || immediate_end(fen)?;
        let n = Rc::new(Node { moves_empty: moves.is_empty(), terminal });
        self.nodes.insert(fen.to_string(), n.clone());
        Ok(n)
    }

    /// `fen` is canonical (the root is canonicalised, children come from
    /// `canonical_fen`), so the raw child's halfmove field is v1's
    /// `is_zeroing(fen, move)`.
    fn kids(&mut self, fen: &str) -> Result<Rc<Kids>> {
        if let Some(k) = self.kids.get(fen) {
            return Ok(k.clone());
        }
        let raw = crate::pf::children(fen)?;
        let mut moves = Vec::with_capacity(raw.len());
        let mut children = Vec::with_capacity(raw.len());
        let mut zeroing = Vec::with_capacity(raw.len());
        for (uci, after) in raw {
            zeroing.push(after.split_whitespace().nth(4) == Some("0"));
            children.push(canonical_fen(&after));
            moves.push(uci);
        }
        let k = Rc::new(Kids { moves, children, zeroing });
        self.kids.insert(fen.to_string(), k.clone());
        Ok(k)
    }
}
struct Search<'a> {
    winner: Status,
    winner_white: bool,
    budget_positions: u64,
    visited: u64,
    track_run: bool,
    steps: &'a mut Steps,
    path: HashSet<String>,
    memo: Memo,
}

enum Fail {
    Exhausted,
    Chess(crate::ChessError),
}

impl From<crate::ChessError> for Fail {
    fn from(e: crate::ChessError) -> Self {
        Fail::Chess(e)
    }
}
impl From<Exhausted> for Fail {
    fn from(_: Exhausted) -> Self {
        Fail::Exhausted
    }
}

impl Search<'_> {
    /// `(proved, worst_run)`; the run means something only when proved.
    fn search(&mut self, node: &str, plies_left: u32, hint: &[&str], run: u32) -> std::result::Result<(bool, u32), Fail> {
        if self.visited >= self.budget_positions || self.steps.exhausted() {
            return Err(Exhausted.into());
        }
        self.visited += 1;
        self.steps.spend();

        let n = self.memo.node(node)?;
        debug_assert!(!n.moves_empty || n.terminal);
        if n.terminal {
            let t = terminal_status(node)?;
            return Ok((t == Some(self.winner), run));
        }
        if plies_left == 0 {
            return Ok((false, run));
        }
        let n = self.memo.kids(node)?;
        // Movegen order, with the hinted move moved to the front.
        let hinted = hint.first().copied();
        let mut order: Vec<usize> = (0..n.moves.len()).collect();
        if let Some(h) = hinted
            && let Some(i) = n.moves.iter().position(|m| m == h)
        {
            order.remove(i);
            order.insert(0, i);
        }
        let winner_to_move = (node.split_whitespace().nth(1) == Some("w")) == self.winner_white;
        if winner_to_move {
            for &i in &order {
                let (mv, child) = (&n.moves[i], &n.children[i]);
                if self.path.contains(child) {
                    continue;
                }
                let child_hint: &[&str] = if Some(mv.as_str()) == hinted { &hint[1..] } else { &[] };
                let child_run = if self.track_run && n.zeroing[i] { 0 } else { run + 1 };
                self.path.insert(child.clone());
                let r = self.search(child, plies_left - 1, child_hint, child_run);
                self.path.remove(child);
                let (proved, worst) = r?;
                if proved {
                    return Ok((true, run.max(worst)));
                }
            }
            return Ok((false, run));
        }
        let mut worst_here = run;
        for &i in &order {
            let (mv, child) = (&n.moves[i], &n.children[i]);
            if self.path.contains(child) {
                return Ok((false, run));
            }
            let child_hint: &[&str] = if Some(mv.as_str()) == hinted { &hint[1..] } else { &[] };
            let child_run = if self.track_run && n.zeroing[i] { 0 } else { run + 1 };
            self.path.insert(child.clone());
            let r = self.search(child, plies_left - 1, child_hint, child_run);
            self.path.remove(child);
            let (proved, worst) = r?;
            if !proved {
                return Ok((false, run));
            }
            if self.track_run {
                worst_here = worst_here.max(worst);
            }
        }
        Ok((true, worst_here))
    }
}

/// v1's default `budget_positions`.
pub const PROOF_BUDGET_POSITIONS: u64 = 200_000;

/// `logic.prove_forced_mate` (MPV-2.1) with `return_run` (MPV-2.2) when
/// `track_run`.  Depth-first AND/OR search, movegen order after the hint, no
/// transposition table, a repetition on the branch fails the branch.
pub fn prove_forced_mate(
    fen: &str,
    winner_white: bool,
    max_plies: u32,
    budget_positions: u64,
    hint: &[&str],
    track_run: bool,
    steps: &mut Steps,
) -> Result<Proof> {
    let root = canonical_fen(fen);
    let mut s = Search {
        winner: if winner_white { Status::WhiteWin } else { Status::BlackWin },
        winner_white,
        budget_positions,
        visited: 0,
        track_run,
        steps,
        path: HashSet::new(),
        memo: Memo::default(),
    };
    s.path.insert(root.clone());
    let r = s.search(&root, max_plies, hint, 0);
    let visited = s.visited;
    match r {
        Ok((true, worst)) => Ok(Proof { verdict: Verdict::Proven, worst_run: track_run.then_some(worst), visited }),
        Ok((false, _)) => Ok(Proof { verdict: Verdict::NoMate, worst_run: None, visited }),
        Err(Fail::Exhausted) => Ok(Proof { verdict: Verdict::Inconclusive, worst_run: None, visited }),
        Err(Fail::Chess(e)) => Err(e),
    }
}
