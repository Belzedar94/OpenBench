//! MPV-6: the Verify-PV walk (`ingest.enqueue_pv_verification`).
//!
//! A click on a position walks its current engine lines (and, when they
//! run out, its best tree moves), materialising every position of the line
//! as a click would (`link::materialise_child`, EXP-1.2 included) and buying
//! analysis where verification is missing (`av2_queue::Input::VerifyBuy`).
//!
//! The walk reads the graph and the queue's answers as it goes (a covered
//! position hands the walk to its own line), so it runs in the writer; the
//! movegen it needs (legal moves, child keys) is prepared outside along the
//! lines the click will most likely walk ([`prepare_walk`]) and computed in
//! place only where the walk leaves the prepared path.  What the writer does
//! around each step (the climbs, the revival, the purchase) is the caller's
//! [`WalkEnv`].

use crate::link::{self, DoorOutcome, LinkConfig, Moves};
use av2_model::{Edge, GraphRead, GraphWrite, Move, PosId, Status};
use av2_rules::RulesError;
use serde_json::Value;
use std::collections::BTreeMap;

/// `ingest.PV_VERIFY_MAX_PLIES`.
pub const PV_VERIFY_MAX_PLIES: usize = 16;
/// `ingest.PV_VERIFY_MAX_LINES`.
pub const PV_VERIFY_MAX_LINES: usize = 3;
/// MoKy, 12-Dec-2026: an engine line is requested as shown, move by move,
/// down to the last ply whose subtree its search still covered at this
/// depth: a depth-30 line requests its first 7 moves (`30 - 24 + 1`).
pub const PV_VERIFY_COVER_DEPTH: u64 = 24;

/// How many moves of an engine line of search depth `depth` a click walks:
/// `depth - PV_VERIFY_COVER_DEPTH + 1`, at least 1, at most
/// [`PV_VERIFY_MAX_PLIES`]; a line without a depth walks the maximum.
pub fn line_plies(depth: Option<u64>) -> usize {
    match depth {
        Some(d) => (d.saturating_sub(PV_VERIFY_COVER_DEPTH - 1) as usize).clamp(1, PV_VERIFY_MAX_PLIES),
        None => PV_VERIFY_MAX_PLIES,
    }
}

/// The search depth of one stored line (its `raw` info string).
fn line_depth(line: &Value) -> Option<u64> {
    crate::showcase::info_fields(line.get("raw")).get("depth").and_then(Value::as_u64)
}

fn last_analysis(g: &dyn GraphRead, id: PosId) -> Option<Value> {
    let ext = g.ext(id)?;
    if ext.analysis.is_none() {
        return None;
    }
    serde_json::from_slice(&g.blob(ext.analysis)?).ok()
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// MPV-6.1 `_verify_lines`: the current lines of `pos` (dict lines without
/// `prior_pass`), in stored order.
pub fn verify_lines(g: &dyn GraphRead, pos: PosId) -> Vec<Value> {
    match last_analysis(g, pos) {
        Some(Value::Array(lines)) => lines.into_iter().filter(|l| l.is_object() && !truthy(l.get("prior_pass"))).collect(),
        _ => Vec::new(),
    }
}

/// `solve_estimate.current_line(node)['pv']`.
fn own_pv(g: &dyn GraphRead, node: PosId) -> Option<Vec<Value>> {
    verify_lines(g, node).first().and_then(|l| l.get("pv")).and_then(Value::as_array).cloned()
}

/// MPV-6.1 `_verify_tree_moves(pos, taken)`: the open children with a
/// known value whose move no line took, best for the side to move first,
/// ties by move.
pub fn verify_tree_moves(g: &dyn GraphRead, pos: PosId, taken: &[String]) -> Vec<String> {
    let white = !g.core(pos).black_to_move();
    let mut edges: Vec<Edge> = Vec::new();
    g.children(pos, &mut edges);
    let mut ranked: Vec<(i64, String)> = Vec::new();
    for e in &edges {
        let uci = e.mv.to_uci();
        let c = g.edge_core(pos, e);
        if taken.contains(&uci) || c.status() != Status::Unknown {
            continue;
        }
        let Some(known) = av2_rules::conv::best_known_eval(&c) else { continue };
        let known = known as i64;
        ranked.push((-(if white { known } else { -known }), uci));
    }
    ranked.sort();
    ranked.into_iter().map(|(_, u)| u).collect()
}

/// One line a click may walk.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// The number the page offers (1-based).
    pub number: usize,
    pub pv: Vec<Value>,
    pub from_tree: bool,
    /// The most moves the walk takes: [`line_plies`] for an engine line,
    /// [`PV_VERIFY_MAX_PLIES`] for a tree move.
    pub max_plies: usize,
}

/// MPV-6.1 `_verify_candidates(pos)`.
pub fn verify_candidates(g: &dyn GraphRead, pos: PosId) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut taken: Vec<String> = Vec::new();
    let mut slot = 0;
    for (i, line) in verify_lines(g, pos).iter().take(PV_VERIFY_MAX_LINES).enumerate() {
        let number = i + 1;
        slot = number;
        let Some(pv) = line.get("pv").and_then(Value::as_array).filter(|p| !p.is_empty()) else { continue };
        if let Some(first) = pv[0].as_str() {
            taken.push(first.to_string());
        }
        out.push(Candidate { number, pv: pv.clone(), from_tree: false, max_plies: line_plies(line_depth(line)) });
    }
    let room = PV_VERIFY_MAX_LINES - out.len();
    for (offset, uci) in verify_tree_moves(g, pos, &taken).into_iter().take(room).enumerate() {
        out.push(Candidate { number: slot + offset + 1, pv: vec![Value::String(uci)], from_tree: true, max_plies: PV_VERIFY_MAX_PLIES });
    }
    out
}

/// The candidates of a click that names `line`: the page offers every engine
/// line, also those past [`PV_VERIFY_MAX_LINES`], which only bounds how many
/// a click without a line falls through.  `line = 0` is that click.
fn chosen_candidates(g: &dyn GraphRead, pos: PosId, line: usize) -> Vec<Candidate> {
    if line > PV_VERIFY_MAX_LINES {
        let lines = verify_lines(g, pos);
        return lines
            .get(line - 1)
            .and_then(|l| Some((l, l.get("pv").and_then(Value::as_array).filter(|p| !p.is_empty())?)))
            .map(|(l, pv)| Candidate { number: line, pv: pv.clone(), from_tree: false, max_plies: line_plies(line_depth(l)) })
            .into_iter()
            .collect();
    }
    let mut out = verify_candidates(g, pos);
    if line != 0 {
        out.retain(|c| c.number == line);
    }
    out
}

/// The first move of the line with this number.
pub fn first_of(g: &dyn GraphRead, pos: PosId, line: usize) -> Option<String> {
    if line == 0 {
        return None;
    }
    chosen_candidates(g, pos, line).first()?.pv.first()?.as_str().map(str::to_string)
}

/// The number the line that starts with `first` has now: `was`, or another
/// one after a new search of `pos`, any the page offers; `None` when it is
/// gone.
pub fn line_of(g: &dyn GraphRead, pos: PosId, first: &str, was: usize) -> Option<usize> {
    if first_of(g, pos, was).as_deref() == Some(first) {
        return Some(was);
    }
    (1..=verify_lines(g, pos).len().max(PV_VERIFY_MAX_LINES)).find(|&n| first_of(g, pos, n).as_deref() == Some(first))
}

/// Has no other open move of `pos` a better eval for the side to move?  A
/// move without an eval, solved or not in the tree is not the best one.
pub fn still_best(g: &dyn GraphRead, pos: PosId, first: &str) -> bool {
    let black = g.core(pos).black_to_move();
    let mut edges: Vec<Edge> = Vec::new();
    g.children(pos, &mut edges);
    let (mut own, mut best) = (None, None);
    for e in &edges {
        let c = g.edge_core(pos, e);
        if c.status() != Status::Unknown {
            continue;
        }
        let Some(eval) = av2_rules::conv::best_known_eval(&c) else { continue };
        let good = if black { -i64::from(eval) } else { i64::from(eval) };
        if e.mv.to_uci() == first {
            own = Some(good);
        }
        best = best.max(Some(good));
    }
    own.is_some() && own == best
}

/// MPV-6.2 `_verify_step(node, spine, trust_own)`: the move from `node` and
/// the line left below it.  `own` is the node's current line (read only
/// when `trust_own`).
pub fn verify_step(legal: &[String], own: Option<&[Value]>, spine: &[Value], trust_own: bool) -> Option<(String, Vec<Value>)> {
    if trust_own
        && let Some(own) = own
        && let Some(first) = own.first().and_then(Value::as_str)
        && legal.iter().any(|m| m == first)
    {
        return Some((first.to_string(), own[1..].to_vec()));
    }
    let first = spine.first().and_then(Value::as_str)?;
    legal.iter().any(|m| m == first).then(|| (first.to_string(), spine[1..].to_vec()))
}

/// The movegen of one position of a walk: its legal moves (with child keys,
/// for EXP-1.2) and, per move, the child's position and its own moves (the
/// link at birth).
#[derive(Clone, Debug, Default)]
pub struct PreparedNode {
    pub legal: Vec<String>,
    pub moves: Moves,
    pub children: BTreeMap<String, (av2_expand::NewPosition, Moves)>,
}

/// The movegen of a walk, by canonical FEN (a position the walk will create
/// has no id yet).
#[derive(Clone, Debug, Default)]
pub struct PreparedWalk {
    pub nodes: BTreeMap<String, PreparedNode>,
}

impl PreparedWalk {
    fn node(&mut self, fen: &str) -> Result<&mut PreparedNode, RulesError> {
        if !self.nodes.contains_key(fen) {
            let legal = av2_chess::legal_moves(fen).map_err(|e| RulesError::Rejected(e.to_string()))?;
            let moves = link::prepare_moves(fen)?;
            self.nodes.insert(fen.to_string(), PreparedNode { legal, moves, children: BTreeMap::new() });
        }
        Ok(self.nodes.get_mut(fen).unwrap())
    }

    /// The legal moves of `fen` (prepared, else computed and kept).
    pub fn legal(&mut self, fen: &str) -> Result<Vec<String>, RulesError> {
        Ok(self.node(fen)?.legal.clone())
    }

    /// The child of `fen` through `uci` with its moves, and `fen`'s moves.
    pub fn child(&mut self, fen: &str, uci: &str) -> Result<(av2_expand::NewPosition, Moves, Moves), RulesError> {
        let node = self.node(fen)?;
        if !node.children.contains_key(uci) {
            let child_fen = av2_chess::apply_move(fen, uci).map_err(|e| RulesError::Rejected(e.to_string()))?;
            let new = av2_expand::NewPosition::from_fen(&child_fen).map_err(|e| RulesError::Rejected(e.to_string()))?;
            let moves = link::prepare_moves(&av2_chess::canonical_fen(&child_fen))?;
            node.children.insert(uci.to_string(), (new, moves));
        }
        let moves = node.moves.clone();
        let (new, child_moves) = node.children[uci].clone();
        Ok((new, child_moves, moves))
    }
}

/// The preparer's half: the movegen along each candidate line as written
/// (spine only, 16 plies; a covered position's own line is computed in
/// place by the writer if the walk turns there).  Pure over a snapshot.
pub fn prepare_walk(g: &dyn GraphRead, pos: PosId, line: usize) -> Result<PreparedWalk, RulesError> {
    let mut w = PreparedWalk::default();
    let Some(root_fen) = g.fen(pos) else { return Ok(w) };
    for c in chosen_candidates(g, pos, line) {
        let mut fen = root_fen.clone();
        let mut spine = c.pv.clone();
        for _ in 0..PV_VERIFY_MAX_PLIES {
            let legal = w.legal(&fen)?;
            let Some((uci, rest)) = verify_step(&legal, None, &spine, false) else { break };
            let (new, _, _) = w.child(&fen, &uci)?;
            fen = new.fen.clone();
            spine = rest;
        }
    }
    Ok(w)
}

/// What the purchase of one position found (`av2_queue::VerifyState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Buy {
    Covered,
    InFlight,
    Queued,
}

/// What the writer does around the walk.
pub trait WalkEnv {
    /// After a step's door: its climb (`out.climb`) and the revival of the
    /// children it reached (`out.linked.reached`, the queue's `Revive`).
    fn after_step(&mut self, g: &mut dyn GraphWrite, out: &DoorOutcome) -> Result<(), RulesError>;
    /// MPV-6.3: buy the verification of `child` (`Input::VerifyBuy`).
    fn buy(&mut self, g: &dyn GraphRead, child: PosId, route: &str) -> (Buy, u64);
    /// Only the first position that is missing: the rest of the line is asked
    /// for when its result is in, by another walk (Max, 29-Dec-2026).
    fn one_at_a_time(&self) -> bool {
        false
    }
}

/// The counts of one walk (v1's dict).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalkCounts {
    pub queued: u32,
    pub in_flight: u32,
    pub covered_plies: usize,
    pub plies: usize,
    pub budget: Option<u64>,
    pub mv: String,
    pub move_fen: String,
    /// The first position whose result is on its way, and the nodes it had
    /// when the walk reached it.
    pub next: Option<(PosId, u64)>,
}

/// MPV-6.5 `_mark_verified`: the covered prefix grows only while nothing
/// was queued and it is contiguous.
fn mark_verified(c: &mut WalkCounts, plies: usize) {
    if c.queued == 0 && c.covered_plies + 1 == plies {
        c.covered_plies = plies;
    }
}

/// MPV-6.4 `_walk_pv_frontier(pos, pv, requested_by, route)`, at most
/// `max_plies` moves.  With `follow_own` a covered position hands the walk
/// to its own line (v1, kept for a tree move, whose line is one move long);
/// without it the walk keeps to `pv` as written (an engine line, MoKy
/// 12-Dec-2026).
#[allow(clippy::too_many_arguments)]
pub fn walk_pv_frontier(
    g: &mut dyn GraphWrite,
    env: &mut dyn WalkEnv,
    prepared: &mut PreparedWalk,
    pos: PosId,
    pv: &[Value],
    route: &str,
    max_plies: usize,
    follow_own: bool,
) -> Result<WalkCounts, RulesError> {
    let cfg = LinkConfig::default();
    let mut counts = WalkCounts::default();
    let mut visited = vec![pos];
    let mut node = pos;
    let mut spine = pv.to_vec();
    let mut plies = 0;
    // At `pos` the caller chose the line: its own analysis does not speak.
    let mut trust_own = false;
    let mut walked_route = route.to_string();
    while plies < max_plies {
        let Some(fen) = g.fen(node) else { break };
        let legal = prepared.legal(&fen)?;
        let own = if trust_own { own_pv(&*g, node) } else { None };
        let Some((uci, rest)) = verify_step(&legal, own.as_deref(), &spine, trust_own) else { break };
        spine = rest;
        let (new, child_moves, node_moves) = prepared.child(&fen, &uci)?;
        let mv = Move::parse(&uci).map_err(|e| RulesError::Rejected(e.to_string()))?;
        // The click's door: linked at birth, the edge, EXP-1.2 on `node`
        // when the edge is new, and the climb v1's walk runs.
        let out = link::materialise_child(g, cfg, node, mv, &new, &child_moves, Some(&node_moves))?;
        env.after_step(g, &out)?;
        let child = out.pos.expect("the door returns the child");
        if !walked_route.is_empty() {
            walked_route.push(',');
            walked_route.push_str(&uci);
        }
        node = child;
        plies += 1;
        if visited.contains(&child) {
            break; // a cycle or a transposition: the edge stays written
        }
        visited.push(child);
        if g.core(child).status() != Status::Unknown {
            // A closure has a witness, not a line: the inherited claim leads.
            trust_own = false;
            mark_verified(&mut counts, plies);
            continue;
        }
        let (state, budget) = env.buy(&*g, child, &walked_route);
        trust_own = follow_own && state == Buy::Covered;
        match state {
            Buy::Covered => mark_verified(&mut counts, plies),
            Buy::InFlight => counts.in_flight += 1,
            Buy::Queued => {
                if counts.queued == 0 {
                    counts.budget = Some(budget);
                    counts.mv = uci.clone();
                    counts.move_fen = fen.clone();
                }
                counts.queued += 1;
            }
        }
        if state != Buy::Covered {
            counts.next = counts.next.or_else(|| Some((child, g.ext(child).map_or(0, |x| x.nodes_invested))));
            if env.one_at_a_time() {
                break;
            }
        }
    }
    counts.plies = plies;
    Ok(counts)
}

/// `VerifyOutcome`: the tasks the click bought, with the receipt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub queued: u32,
    pub line: usize,
    pub lines_tried: usize,
    pub from_tree: bool,
    pub covered_plies: usize,
    pub plies: usize,
    pub in_flight: u32,
    pub budget: Option<u64>,
    pub mv: String,
    pub move_fen: String,
    pub unknown_line: bool,
    /// [`WalkCounts::next`].
    pub next: Option<(PosId, u64)>,
    /// The first move of the line it is on.
    pub first: String,
}

/// MPV-6.6 `enqueue_pv_verification(pos, requested_by, route, line)`.
/// `line = 0` falls through the candidates to the first with something to
/// do; `line = N` walks that candidate only; a number not offered buys
/// nothing (`unknown_line`).
pub fn enqueue_pv_verification(
    g: &mut dyn GraphWrite,
    env: &mut dyn WalkEnv,
    prepared: &mut PreparedWalk,
    pos: PosId,
    route: &str,
    line: usize,
) -> Result<VerifyOutcome, RulesError> {
    let candidates = chosen_candidates(&*g, pos, line);
    if line != 0 && candidates.is_empty() {
        return Ok(VerifyOutcome { line, unknown_line: true, ..VerifyOutcome::default() });
    }
    let (mut covered, mut walked, mut tried) = (0, 0, 0);
    for c in &candidates {
        tried += 1;
        let w = walk_pv_frontier(g, env, prepared, pos, &c.pv, route, c.max_plies, c.from_tree)?;
        covered = covered.max(w.covered_plies);
        walked = walked.max(w.plies);
        if w.queued > 0 || w.in_flight > 0 {
            return Ok(VerifyOutcome {
                queued: w.queued,
                line: c.number,
                lines_tried: tried,
                from_tree: c.from_tree,
                covered_plies: w.covered_plies,
                plies: w.plies,
                in_flight: w.in_flight,
                budget: w.budget,
                mv: w.mv,
                move_fen: w.move_fen,
                unknown_line: false,
                next: w.next,
                first: c.pv.first().and_then(Value::as_str).unwrap_or_default().to_string(),
            });
        }
    }
    Ok(VerifyOutcome {
        line,
        lines_tried: tried,
        from_tree: line != 0 && candidates.first().is_some_and(|c| c.from_tree),
        covered_plies: covered,
        plies: walked,
        ..VerifyOutcome::default()
    })
}
