//! Q-7: the frontier one ply below a position, the breadth swap's descent,
//! the subtree request, and the two AUTO arms a landing can trigger
//! (uncertainty expansion, witness-refuted revisit).
//!
//! Spec: `docs/rules-spec-queue.md` Q-7.1 .. Q-7.12; v1 code
//! `atomicdb/ingest.py:_frontier_rank:7886 .. _breadth_swap_eligible:8544`.
//!
//! # Expansion is a writer effect
//!
//! v1's walks expand the positions they reach (`_ensure_expanded`,
//! `_expand_frontier`, `_subtree_parents`: EXP-1 `expand`), inside the
//! request's transaction.  The queue cannot create edges or positions, so
//! here every walk is split in two:
//!
//! 1. a **probe** over `&self` that walks exactly as v1 walks (same reads,
//!    same order) and either produces the plan of what the request buys, or
//!    stops at the first level that needs an unexpanded, open position and
//!    returns those positions (walk order);
//! 2. the **execution** of the plan (the purchases, in v1's order).
//!
//! When the probe stops, the request input changes nothing at all (no delta,
//! no event) and answers [`crate::Output::Expand`]: the writer expands those
//! positions (EXP-1, which also sends the revivals it causes) and applies
//! the **same input** again.  The re-run walks the same path and gets one
//! level further.  This gives exactly v1's result because
//!
//! - nothing in the probe depends on a purchase made by the same walk: the
//!   descent buys only at the level where it stops, and in the subtree walk
//!   a purchase touches only its own position's rows, which no later
//!   candidate reads (the visited set makes every candidate a distinct
//!   position), and the outcome of a subtree purchase (`_request_rung` with
//!   `only_if_missing`) is decided by the same reads the coverage made;
//! - nothing before the walk in `request_analysis` / `_queue_request`
//!   mutates the queue on the paths that reach a walk (Q-6.24, Q-6.25 and
//!   Q-5.10 only write on the paths that return early);
//! - `expand` is idempotent and does not change the status or the values of
//!   the position it expands, so the positions v1 would have expanded are
//!   exactly the ones the re-runs ask for, in the same order.
//!
//! # Unordered queries (owner decision D3)
//!
//! - Q-7.4 route of a child reached by two moves (v1 builds a dict from an
//!   unordered edge query): the **last** edge in edge order wins, as in
//!   `enqueue_unexplored_children` (Q-8.18) in this crate.
//! - Q-7.5 `Edge...values_list('move_uci').first()` without `order_by`: the
//!   **first** edge in edge order.
//! - Q-7.11 / Q-7.12 rows of an unordered `key__in` query with a cumulative
//!   cap: ascending position id, each position once.

use crate::budget::*;
use crate::consts::*;
use crate::env::{PosInfo, QueueEnv};
use crate::model::*;
use crate::request::{Outcome, unjudged_children};
use crate::state::QueueState;
use av2_model::Status;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// `ingest.FRONTIER_OR_WIDTH` (Q-7.2).
pub const FRONTIER_OR_WIDTH: usize = 3;
/// `ingest.FRONTIER_AND_CAP` (Q-7.2).
pub const FRONTIER_AND_CAP: usize = 64;
/// `ingest.FRONTIER_BLIND_WIDTH` (Q-7.2).
pub const FRONTIER_BLIND_WIDTH: usize = 8;
/// `ingest.FRONTIER_CLICK_CAP` (Q-7.2, Q-7.5).
pub const FRONTIER_CLICK_CAP: i64 = 64;
/// `ingest.FRONTIER_DESCENT_MAX_PLIES` (Q-7.5, Q-7.10).
pub const FRONTIER_DESCENT_MAX_PLIES: u32 = 32;
/// `ingest.SUBTREE_SCAN_CAP` (Q-7.10).
pub const SUBTREE_SCAN_CAP: usize = 4_096;
/// `ingest.SUBTREE_CHUNK` (Q-7.8).
pub const SUBTREE_CHUNK: usize = 64;
/// `ingest.SUBTREE_EVENT`.
pub const SUBTREE_EVENT: &str = "SUBTREE_REQUEST";
/// `ingest.UNCERTAINTY_GAP` (Q-7.11, Q-7.12).
pub const UNCERTAINTY_GAP: i64 = 150;
/// `ingest.UNCERTAINTY_EXPAND_CAP` (Q-7.11).
pub const UNCERTAINTY_EXPAND_CAP: usize = 4;
/// `ingest.WITNESS_REFUTED_CAP` (Q-7.12).
pub const WITNESS_REFUTED_CAP: usize = 2;
/// The rank of a child nothing is known about (Q-7.1).
pub const UNKNOWN_RANK: f64 = -9_999.5;

/// The v1 module constants the v1 tests patch with `mock.patch` (the
/// frontier widths and caps, the subtree bounds, the backlog's
/// `ADOPT_WAITING_MAX` and the `views.REQUEST_QUEUE_MAX` the adoption reads).
/// Production keeps the defaults, which are the v1 constants; they live in
/// the configuration only so that a test can set them through a logged
/// input, as every other switch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleLimits {
    pub frontier_or_width: usize,
    pub frontier_blind_width: usize,
    pub frontier_and_cap: usize,
    pub frontier_click_cap: i64,
    pub descent_max_plies: u32,
    pub subtree_task_cap: u64,
    pub subtree_scan_cap: usize,
    pub subtree_chunk: usize,
    /// `views.REQUEST_QUEUE_MAX` as `backlog._queue_room` reads it (Q-6.42).
    pub backlog_queue_max: usize,
    /// `backlog.ADOPT_WAITING_MAX` (Q-6.42), in places.
    pub adopt_waiting_max: f64,
    /// `backlog::ADOPT_OWN_MAX`, in places.
    pub adopt_own_max: f64,
}

impl Default for RuleLimits {
    fn default() -> Self {
        RuleLimits {
            frontier_or_width: FRONTIER_OR_WIDTH,
            frontier_blind_width: FRONTIER_BLIND_WIDTH,
            frontier_and_cap: FRONTIER_AND_CAP,
            frontier_click_cap: FRONTIER_CLICK_CAP,
            descent_max_plies: FRONTIER_DESCENT_MAX_PLIES,
            subtree_task_cap: SUBTREE_TASK_CAP,
            subtree_scan_cap: SUBTREE_SCAN_CAP,
            subtree_chunk: SUBTREE_CHUNK,
            backlog_queue_max: REQUEST_QUEUE_MAX,
            adopt_waiting_max: crate::backlog::ADOPT_WAITING_MAX,
            adopt_own_max: crate::backlog::ADOPT_OWN_MAX,
        }
    }
}

/// The lines of a v1 `last_analysis` value, as Python iterates
/// `pos.last_analysis or []`.  v1 stores a JSON list; anything else reads as
/// no lines (iterating a dict yields its keys, never a dict line).
pub fn analysis_lines(v: Option<&Value>) -> &[Value] {
    match v {
        Some(Value::Array(a)) => a.as_slice(),
        _ => &[],
    }
}

/// `line.get('move') if isinstance(line, dict) else None`, per line, in
/// order (only a string can match an edge's move).
pub fn line_moves(analysis: Option<&Value>) -> Vec<Option<String>> {
    analysis_lines(analysis)
        .iter()
        .map(|l| l.as_object().and_then(|o| o.get("move")).and_then(|m| m.as_str()).map(str::to_string))
        .collect()
}

/// Q-7.1 `_frontier_rank(child, stm_white)`.
pub fn frontier_rank(child: &PosInfo, stm_white: bool) -> f64 {
    match child.known_eval() {
        None => UNKNOWN_RANK,
        Some(k) => {
            let k = k as i64;
            (if stm_white { k } else { -k }) as f64
        }
    }
}

/// A child as the ranking reads it.
#[derive(Clone, Debug)]
pub struct Child {
    pub pos: u64,
    pub info: PosInfo,
}

/// Q-7.1 `_rank_frontier(parent, moves)`: `(ranked, informed)`.  `moves`
/// are the parent's `(move, child)` pairs in edge order; `lines` the moves
/// of the parent's `last_analysis` lines.
pub fn rank_frontier(lines: &[Option<String>], stm_white: bool, moves: &[(String, Child)]) -> (Vec<Child>, bool) {
    let mut by_move: HashMap<&str, usize> = HashMap::new();
    let mut live: Vec<usize> = Vec::new();
    let mut listed: HashSet<u64> = HashSet::new();
    for (i, (mv, child)) in moves.iter().enumerate() {
        if child.info.status != Status::Unknown {
            continue;
        }
        by_move.entry(mv.as_str()).or_insert(i);
        if listed.insert(child.pos) {
            live.push(i);
        }
    }
    let mut ranked: Vec<Child> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    for mv in lines.iter().flatten() {
        if let Some(&i) = by_move.get(mv.as_str()) {
            let c = &moves[i].1;
            if seen.insert(c.pos) {
                ranked.push(c.clone());
            }
        }
    }
    let mut rest: Vec<Child> = live.iter().map(|&i| moves[i].1.clone()).filter(|c| !seen.contains(&c.pos)).collect();
    let informed = !ranked.is_empty() || rest.iter().any(|c| c.info.eval_cp.is_some());
    // Stable, best first (v1 sorts by `-rank`).
    rest.sort_by(|a, b| frontier_rank(&b.info, stm_white).partial_cmp(&frontier_rank(&a.info, stm_white)).unwrap());
    ranked.extend(rest);
    (ranked, informed)
}

/// Q-7.2 `_frontier_width(attacker_to_move, informed)`.
pub fn frontier_width(attacker_to_move: bool, informed: bool, lim: &RuleLimits) -> usize {
    if attacker_to_move { if informed { lim.frontier_or_width } else { lim.frontier_blind_width } } else { lim.frontier_and_cap }
}

/// Q-7.7 `_subtree_attacker_white(pos)`.
pub fn subtree_attacker_white(p: &PosInfo) -> bool {
    match p.backed_eval.or(p.eval_cp) {
        None => true,
        Some(v) => v >= 0,
    }
}

/// Q-7.9: whose live task covers a position (precedence server < others < mine).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Whose {
    Server,
    Others,
    Mine,
}

/// The four counters of a frontier expansion (Q-7.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrontierCounts {
    pub considered: u64,
    pub queued: u64,
    pub solved: u64,
    pub exhausted: u64,
}

impl FrontierCounts {
    fn add(&mut self, o: FrontierCounts) {
        self.considered += o.considered;
        self.queued += o.queued;
        self.solved += o.solved;
        self.exhausted += o.exhausted;
    }
}

/// Where the descent probe (Q-7.5) ends.
enum DescentEnd {
    /// Some child of `node` can still be bought: `_expand_frontier` there.
    Expand {
        node: u64,
        plies: u32,
        remaining: i64,
        route: String,
        totals: FrontierCounts,
    },
    Saturated {
        stop: &'static str,
        node: u64,
        plies: u32,
        totals: FrontierCounts,
    },
}

/// One step of a subtree plan (Q-7.10), in v1's order.
enum SubtreeStep {
    /// `_request_rung(child, requested_by, route, only_if_missing=True)`.
    Buy { pos: u64, route: String },
    /// The requester's own live searches on `pos` lose the background mark.
    Lift { pos: u64 },
}

#[derive(Default)]
struct SubtreePlan {
    steps: Vec<SubtreeStep>,
    queued: u64,
    waiting: u64,
    searched: u64,
    others: u64,
    deepest: u32,
    stop: &'static str,
    scanned: usize,
}

/// A parent of the subtree walk (`_SubtreeParent`).
struct WalkParent {
    pos: u64,
    white_to_move: bool,
    lines: Vec<Option<String>>,
    route: String,
}

impl QueueState {
    fn limits(&self) -> &RuleLimits {
        &self.config.limits
    }

    /// The `(move, child)` pairs of a position in edge order, with the child
    /// columns the ranking reads.
    fn edge_children(&self, pos: u64, env: &dyn QueueEnv) -> Vec<(String, Child)> {
        env.children(pos)
            .into_iter()
            .map(|(m, c)| {
                let info = env.edge_pos(pos, &m, c);
                (m, Child { pos: c, info })
            })
            .collect()
    }

    /// Q-7.2 `_frontier_children(parent, limit)`.
    pub fn frontier_children(&self, parent: u64, limit: Option<i64>, env: &dyn QueueEnv) -> Vec<Child> {
        let p = env.pos(parent);
        let moves = self.edge_children(parent, env);
        let (mut ranked, informed) = rank_frontier(&line_moves(env.analysis(parent).as_ref()), p.white_to_move, &moves);
        let lim = self.limits();
        let mut width = frontier_width(p.white_to_move, informed, lim).min(lim.frontier_click_cap.max(0) as usize);
        if let Some(l) = limit {
            width = width.min(l.max(0) as usize);
        }
        ranked.truncate(width);
        ranked
    }

    /// Q-7.3 `_ladder_spent_keys`: the max COMPLETED budget (absorbed rows
    /// included) reached the top request rung.
    fn ladder_spent(&self, pos: u64, env: &dyn QueueEnv) -> bool {
        self.completed_max_budget(pos, env).map(|b| b >= REQUEST_BUDGET_LADDER[2]).unwrap_or(false)
    }

    /// Q-7.6 `_breadth_swap_eligible(pos)`.
    pub fn breadth_swap_eligible(&self, pos: u64, env: &dyn QueueEnv) -> bool {
        if !self.config.breadth_swap {
            return false;
        }
        let p = env.pos(pos);
        if p.status != Status::Unknown || p.eval_cp.unwrap_or(0).abs() >= MATE_BAND {
            return false;
        }
        self.completed_max_budget(pos, env).map(|b| b >= REQUEST_BUDGET_LADDER[1]).unwrap_or(false)
    }

    // ------------------------------------------------------------ descent (Q-7.3..Q-7.5)

    /// The read-only walk of `_descend_frontier`: `Err` = positions to expand.
    fn descent_probe(&self, pos: u64, route: &str, env: &dyn QueueEnv) -> Result<DescentEnd, Vec<u64>> {
        let lim = self.limits().clone();
        let mut totals = FrontierCounts::default();
        let mut visited: HashSet<u64> = HashSet::from([pos]);
        let (mut node, mut plies, mut walked) = (pos, 0u32, route.to_string());
        loop {
            let remaining = lim.frontier_click_cap - totals.queued as i64;
            if remaining <= 0 {
                return Ok(DescentEnd::Saturated { stop: "budget-spent", node, plies, totals });
            }
            // Q-7.3 `_ensure_expanded`.
            let info = env.pos(node);
            if !info.expanded && info.status == Status::Unknown {
                return Err(vec![node]);
            }
            let children = self.frontier_children(node, Some(remaining), env);
            let spent = children.iter().filter(|c| self.ladder_spent(c.pos, env)).count();
            if spent < children.len() {
                return Ok(DescentEnd::Expand { node, plies, remaining, route: walked, totals });
            }
            totals.considered += children.len() as u64;
            totals.exhausted += children.len() as u64;
            let Some(following) = children.iter().find(|c| !visited.contains(&c.pos)).map(|c| c.pos) else {
                return Ok(DescentEnd::Saturated { stop: "no-candidate", node, plies, totals });
            };
            if plies >= lim.descent_max_plies {
                return Ok(DescentEnd::Saturated { stop: "depth-guard", node, plies, totals });
            }
            if !walked.is_empty() {
                walked = match env.children(node).into_iter().find(|(_, c)| *c == following) {
                    Some((m, _)) if !m.is_empty() => format!("{walked},{m}"),
                    _ => String::new(),
                };
            }
            visited.insert(following);
            node = following;
            plies += 1;
        }
    }

    /// Q-7.4 `_expand_frontier(parent, limit, requested_by, route, background)`.
    /// The parent is already expanded (the probe asked for it).
    #[allow(clippy::too_many_arguments)]
    fn expand_frontier(
        &mut self,
        parent: u64,
        limit: i64,
        user: &str,
        route: &str,
        background: bool,
        now: Ms,
        env: &dyn QueueEnv,
    ) -> FrontierCounts {
        let mut ucis: BTreeMap<u64, String> = BTreeMap::new();
        if !route.is_empty() {
            for (m, c) in env.children(parent) {
                ucis.insert(c, m);
            }
        }
        let mut counts = FrontierCounts::default();
        for child in self.frontier_children(parent, Some(limit), env) {
            counts.considered += 1;
            let child_route = match ucis.get(&child.pos) {
                Some(m) if !route.is_empty() => format!("{route},{m}"),
                _ => String::new(),
            };
            match self.request_rung(child.pos, user, &child_route, None, false, false, background, now, env) {
                Outcome::LadderExhausted => counts.exhausted += 1,
                Outcome::AlreadySolved => counts.solved += 1,
                _ => counts.queued += 1,
            }
        }
        counts
    }

    /// Q-7.5 `_descend_frontier`: `Walked`, or `NeedsExpansion`.
    pub(crate) fn descend_frontier(&mut self, pos: u64, user: &str, route: &str, background: bool, now: Ms, env: &dyn QueueEnv) -> Outcome {
        let end = match self.descent_probe(pos, route, env) {
            Err(positions) => return Outcome::NeedsExpansion(positions),
            Ok(e) => e,
        };
        let (expanded, stop, node, plies, totals) = match end {
            DescentEnd::Saturated { stop, node, plies, totals } => (false, stop, node, plies, totals),
            DescentEnd::Expand { node, plies, remaining, route, mut totals } => {
                let c = self.expand_frontier(node, remaining, user, &route, background, now, env);
                totals.add(c);
                (true, "queued", node, plies, totals)
            }
        };
        Outcome::Walked { expanded, detail: descent_detail(stop, node, plies, totals) }
    }

    /// Read-only: where the breadth swap's walk from `pos` ends, without
    /// buying anything: `(would expand, detail)`; for a walk that would
    /// expand, the `children_*` counters are the walk's before the
    /// purchase.  `Err` = positions to expand first.  (v1 tests read the
    /// detail of a saturated walk by calling `_descend_frontier` directly;
    /// through `request_analysis` that detail is dropped.)
    pub fn descent_preview(&self, pos: u64, route: &str, env: &dyn QueueEnv) -> Result<(bool, Map<String, Value>), Vec<u64>> {
        Ok(match self.descent_probe(pos, route, env)? {
            DescentEnd::Saturated { stop, node, plies, totals } => (false, descent_detail(stop, node, plies, totals)),
            DescentEnd::Expand { node, plies, totals, .. } => (true, descent_detail("queued", node, plies, totals)),
        })
    }
}

/// `_descent_outcome`'s detail.
/// `descent_key` is the position id (v1: its key; the HTTP layer maps it).
fn descent_detail(stop: &str, node: u64, plies: u32, totals: FrontierCounts) -> Map<String, Value> {
    let mut detail = Map::new();
    detail.insert("descent_plies".into(), json!(plies));
    detail.insert("descent_key".into(), json!(node));
    detail.insert("descent_stop".into(), json!(stop));
    detail.insert("children_considered".into(), json!(totals.considered));
    detail.insert("children_queued".into(), json!(totals.queued));
    detail.insert("children_solved".into(), json!(totals.solved));
    detail.insert("children_exhausted".into(), json!(totals.exhausted));
    detail
}

impl QueueState {
    // ------------------------------------------------------------ subtree (Q-7.7..Q-7.10)

    /// Q-7.9 for one key: `Some(None)` searched, `Some(Some(whose))` live,
    /// `None` neither.
    fn subtree_coverage(&self, key: u64, user: &str, env: &dyn QueueEnv) -> Option<Option<Whose>> {
        if self.searched_budget(key, env).map(|b| b >= SUBTREE_SEARCH_NODES).unwrap_or(false) {
            return Some(None);
        }
        let mut best: Option<Whose> = None;
        for t in self.live_tasks_of(key) {
            if t.source != Source::User && t.budget < SUBTREE_SEARCH_NODES {
                continue;
            }
            let whose = if t.source != Source::User {
                Whose::Server
            } else if t.requested_by == user || (!user.is_empty() && t.also.iter().any(|a| a == user)) {
                Whose::Mine
            } else {
                Whose::Others
            };
            best = Some(best.map_or(whose, |b| b.max(whose)));
        }
        best.map(Some)
    }

    /// The read-only walk of `request_subtree`: `Ok(None)` = closed root,
    /// `Err` = positions to expand.
    fn subtree_probe(
        &self,
        root: u64,
        user: &str,
        route: &str,
        background: bool,
        env: &dyn QueueEnv,
    ) -> Result<Option<SubtreePlan>, Vec<u64>> {
        let r = env.pos(root);
        if r.status != Status::Unknown {
            return Ok(None);
        }
        let lim = self.limits().clone();
        let attacker_white = subtree_attacker_white(&r);
        let mut plan = SubtreePlan { stop: "exhausted", ..Default::default() };
        let mut plies = 0u32;
        let mut visited: HashSet<u64> = HashSet::from([root]);
        let mut level: Vec<(u64, String)> = vec![(root, route.to_string())];
        let chunk_size = lim.subtree_chunk.max(1);
        while !level.is_empty() && plan.stop == "exhausted" {
            if plan.queued + plan.waiting >= lim.subtree_task_cap {
                plan.stop = "cap";
                break;
            }
            if plies >= lim.descent_max_plies {
                plan.stop = "depth-guard";
                break;
            }
            plies += 1;
            let mut following: Vec<(u64, String)> = Vec::new();
            for chunk in level.chunks(chunk_size) {
                if plan.scanned >= lim.subtree_scan_cap {
                    plan.stop = "scan-limit";
                    break;
                }
                // `_subtree_parents`: walk order, missing and closed dropped,
                // unexpanded ones expanded first (here: by the writer).
                let mut parents = Vec::new();
                let mut unexpanded = Vec::new();
                for (key, rt) in chunk {
                    let p = env.pos(*key);
                    if !p.exists || p.status != Status::Unknown {
                        continue;
                    }
                    if !p.expanded {
                        unexpanded.push(*key);
                    }
                    parents.push(WalkParent {
                        pos: *key,
                        white_to_move: p.white_to_move,
                        lines: line_moves(env.analysis(*key).as_ref()),
                        route: rt.clone(),
                    });
                }
                if !unexpanded.is_empty() {
                    return Err(unexpanded);
                }
                // `_subtree_replies` + `_subtree_candidates`.
                let mut candidates: Vec<(u64, String)> = Vec::new();
                for parent in &parents {
                    let moves = self.edge_children(parent.pos, env);
                    plan.scanned += moves.len();
                    let (ranked, informed) = rank_frontier(&parent.lines, parent.white_to_move, &moves);
                    let attacker_to_move = parent.white_to_move == attacker_white;
                    let mut first_move: HashMap<u64, &str> = HashMap::new();
                    for (m, c) in &moves {
                        first_move.entry(c.pos).or_insert(m.as_str());
                    }
                    for child in ranked.iter().take(frontier_width(attacker_to_move, informed, &lim)) {
                        if !visited.insert(child.pos) {
                            continue;
                        }
                        let child_route =
                            if parent.route.is_empty() { String::new() } else { format!("{},{}", parent.route, first_move[&child.pos]) };
                        candidates.push((child.pos, child_route));
                    }
                }
                let coverage: Vec<Option<Option<Whose>>> = candidates.iter().map(|(k, _)| self.subtree_coverage(*k, user, env)).collect();
                for ((key, child_route), cov) in candidates.into_iter().zip(coverage) {
                    if plan.queued + plan.waiting >= lim.subtree_task_cap {
                        plan.stop = "cap";
                        break;
                    }
                    match cov {
                        Some(None) => {
                            plan.searched += 1;
                            following.push((key, child_route));
                        }
                        Some(Some(Whose::Mine)) => {
                            plan.waiting += 1;
                            if !background {
                                plan.steps.push(SubtreeStep::Lift { pos: key });
                            }
                        }
                        Some(Some(Whose::Others)) => plan.others += 1,
                        // Not searched and nothing of the requester's or of
                        // somebody else's: `_request_rung(only_if_missing)`.
                        // Its answer is decided by the reads the coverage
                        // made: closed -> nothing (cannot happen, candidates
                        // are open), searched -> walked through (cannot
                        // happen, just checked), else queued/already-queued.
                        _ => {
                            if env.status(key) != Status::Unknown {
                                continue;
                            }
                            plan.queued += 1;
                            plan.deepest = plies;
                            plan.steps.push(SubtreeStep::Buy { pos: key, route: child_route });
                        }
                    }
                }
                if plan.stop != "exhausted" {
                    break;
                }
            }
            level = following;
        }
        Ok(Some(plan))
    }

    /// Q-7.10 `request_subtree(pos, requested_by, route, background)`.
    pub(crate) fn request_subtree(&mut self, root: u64, user: &str, route: &str, background: bool, now: Ms, env: &dyn QueueEnv) -> Outcome {
        let plan = match self.subtree_probe(root, user, route, background, env) {
            Err(positions) => return Outcome::NeedsExpansion(positions),
            Ok(None) => return Outcome::AlreadySolved,
            Ok(Some(p)) => p,
        };
        for step in &plan.steps {
            match step {
                SubtreeStep::Buy { pos, route } => {
                    let o = self.request_rung(*pos, user, route, None, true, false, background, now, env);
                    debug_assert!(matches!(o, Outcome::Queued | Outcome::AlreadyQueued { .. }), "subtree purchase answered {o:?}");
                }
                SubtreeStep::Lift { pos } => {
                    let ids: Vec<u64> =
                        self.live_tasks_of(*pos).iter().filter(|t| t.source == Source::User && t.background).map(|t| t.id).collect();
                    for id in ids {
                        self.update_task(id, |t| t.background = false);
                    }
                }
            }
        }
        if plan.queued > 0 {
            self.event(
                SUBTREE_EVENT,
                json!({"key": root, "queued": plan.queued, "waiting": plan.waiting, "plies": plan.deepest, "stop": plan.stop}),
            );
        }
        let counted = plan.queued + plan.waiting;
        let mut detail = Map::new();
        detail.insert("subtree".into(), json!(true));
        detail.insert("subtree_plies".into(), json!(plan.deepest));
        detail.insert("subtree_stop".into(), json!(plan.stop));
        detail.insert("positions_scanned".into(), json!(plan.scanned));
        detail.insert("searches_queued".into(), json!(plan.queued));
        detail.insert("searches_waiting".into(), json!(plan.waiting));
        detail.insert("positions_searched".into(), json!(plan.searched));
        detail.insert("positions_others".into(), json!(plan.others));
        Outcome::Walked { expanded: counted > 0, detail }
    }

    // ------------------------------------------------------------ landing arms (Q-7.11, Q-7.12)

    /// Q-7.11 `_uncertainty_expand(keys)`: AUTO children of the landed
    /// position and its parents where own eval and backed value disagree.
    pub(crate) fn uncertainty_expand(&mut self, keys: &[u64], now: Ms, env: &dyn QueueEnv) -> usize {
        if !self.config.breadth_swap {
            return 0;
        }
        let rows: BTreeSet<u64> =
            keys.iter().copied().filter(|&k| k != 0 && env.pos(k).exists && env.status(k) == Status::Unknown).collect();
        let mut total = 0;
        for key in rows {
            let p = env.pos(key);
            if let (Some(own), Some(backed)) = (p.eval_cp, p.backed_eval)
                && own.abs() < MATE_BAND
                && backed.abs() < MATE_BAND
                && (own as i64 - backed as i64).abs() > UNCERTAINTY_GAP
            {
                let children: Vec<u64> = unjudged_children(env, key).into_iter().map(|(_, c)| c).collect();
                let queued = self.enqueue_unexplored_children(key, 2, Source::Auto, "", "", Some(children), now, env);
                if queued > 0 {
                    total += queued;
                    self.event("UNCERTAINTY_EXPAND", json!({"key": key, "own": own, "backed": backed, "queued": queued}));
                }
            }
            if total >= UNCERTAINTY_EXPAND_CAP {
                break;
            }
        }
        total
    }

    /// Q-7.12 `_witness_refuted_revisit(pos, parent_keys)`: a deep AUTO
    /// revisit of the parents whose own first line `pos` just refuted.
    pub(crate) fn witness_refuted_revisit(&mut self, pos: u64, parents: &[u64], now: Ms, env: &dyn QueueEnv) -> usize {
        if !self.config.breadth_swap {
            return 0;
        }
        let row = env.pos(pos);
        if !row.exists || row.status != Status::Unknown {
            return 0;
        }
        let Some(child_value) = row.backed_eval.or(row.eval_cp) else { return 0 };
        if child_value.abs() >= MATE_BAND {
            return 0;
        }
        let candidates: BTreeSet<u64> =
            parents.iter().copied().filter(|&k| k != 0 && env.pos(k).exists && env.status(k) == Status::Unknown).collect();
        let mut queued = 0;
        for parent in candidates {
            if queued >= WITNESS_REFUTED_CAP {
                break;
            }
            let pinfo = env.pos(parent);
            let Some(claimed) = pinfo.eval_cp else { continue };
            if claimed.abs() >= MATE_BAND {
                continue;
            }
            let Some(witness) = witness_move(env.analysis(parent).as_ref(), env.best_move(parent)) else { continue };
            if !env.children(parent).iter().any(|(m, c)| *m == witness && *c == pos) {
                continue;
            }
            let (cv, cl) = (child_value as i64, claimed as i64);
            let refuted = if pinfo.white_to_move { cv < cl - UNCERTAINTY_GAP } else { cv > cl + UNCERTAINTY_GAP };
            if !refuted {
                continue;
            }
            let budget = BUDGET_LADDER[1].max(budget_for(&pinfo));
            let budget = server_picked_budget(budget, None, Some(&pinfo), self.config.interior_deep_rungs);
            if self.slot(parent, pinfo.visits).is_some() {
                continue;
            }
            let id = self.alloc_task_id();
            let mut t = Task::new(id, parent, pinfo.visits, budget, now);
            t.multipv = DEPTH_MULTIPV;
            t.source = Source::Auto;
            self.insert_task(t);
            queued += 1;
            self.event(
                "WITNESS_REFUTED",
                json!({"parent": parent, "child": pos, "move": witness, "claimed": claimed, "child_value": child_value}),
            );
        }
        queued
    }
}

/// Q-7.12: `last_analysis[0].pv[0]` when the first line is a dict with a
/// non-empty `pv`, else `best_move`; `None` for an empty witness.
pub fn witness_move(analysis: Option<&Value>, best_move: Option<String>) -> Option<String> {
    let lines = analysis_lines(analysis);
    let first = lines.first().and_then(|l| l.as_object());
    let pv0 = first.and_then(|o| o.get("pv")).and_then(|pv| match pv {
        Value::Array(a) if !a.is_empty() => Some(a[0].as_str().map(str::to_string).unwrap_or_default()),
        // A truthy string `pv` indexes its first character in Python.
        Value::String(s) if !s.is_empty() => s.chars().next().map(|c| c.to_string()),
        _ => None,
    });
    let witness = match pv0 {
        Some(w) => w,
        None => best_move.unwrap_or_default(),
    };
    if witness.is_empty() { None } else { Some(witness) }
}
