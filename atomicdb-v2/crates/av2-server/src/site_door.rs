//! The website's request doors on the writer (`PipelineInput::Api`): what
//! v1's session views `request/`, `request-unexplored/`, `request-moves/`,
//! `pv-verify/` and the click of `proven-line-end/` do inside their
//! transaction.  The HTTP layer (`api/site.rs`) checks the method, CSRF, the
//! session, the key, the budget and the line first, as v1's views do before
//! they open a transaction; everything that reads or writes the queue or the
//! tree runs here, in one writer step.
//!
//! A request may walk below its position (the breadth swap, Q-7.6, and the
//! searches below, Q-7.10).  A walk that reaches an open position that is not
//! expanded answers `Output::Expand`: the writer expands those positions
//! (EXP-1, with the revivals it causes) and applies the same input again
//! (docs/queue.md section 8, [`PipelineRules::request_expanding`]).

use crate::door::{DoorRequestOut, PreparedMove, live_user_task};
use crate::pipeline::PipelineRules;
use av2_facts::{Fact, Opaque, RawJson};
use av2_model::key::Key;
use av2_model::{GraphRead, GraphWrite, PosId, Status};
use av2_queue::{GraphEnv, Input, Output, RequestOut, RequestReq};
use av2_rules::RulesError;

/// How many times one request may ask for an expansion and be applied again.
/// Each round takes a walk one level further; v1's walks stop on their own
/// guards long before (the descent's depth, the subtree's scan limit).
pub const EXPAND_ROUNDS: usize = 256;

fn opaque(kind: &str, data: serde_json::Value) -> Fact {
    Fact::Opaque(Opaque { kind: kind.into(), data: RawJson(data.to_string()) })
}

fn key_of(g: &dyn GraphRead, id: PosId) -> String {
    g.fen(id).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_default()
}

/// `request/<key>/` (`views._api_request_once` from the `expect` check on).
#[derive(Clone, Debug)]
pub struct SiteRequest {
    pub req: RequestReq,
    /// The depth the page named (`expect`, or the rung chosen on the
    /// slider): a position whose searches already reached it answers
    /// `already-analyzed`.
    pub target: Option<u64>,
}

/// `request-unexplored/<key>/` (`views.api_request_unexplored`).
#[derive(Clone, Debug)]
pub struct SiteUnexplored {
    pub now: av2_queue::Ms,
    pub account: String,
    pub ip: String,
    pub pos: PosId,
    pub route: String,
    /// The account's default (seaside_cliff, 9-Dec-2026): the first this
    /// many unanalysed replies not already waiting, in edge order; `None`:
    /// all of them, up to the click's cap.
    pub limit: Option<usize>,
    /// The legal moves that are not in the tree yet, with the position's
    /// whole legal list (for `_complete_parent`): the click puts them in the
    /// tree and requests them too (seaside_cliff, 26-Dec-2026).  `None` asks
    /// only for replies in the tree.
    pub missing: Option<(Vec<PreparedMove>, av2_landing::link::Moves)>,
}

/// What the unexplored-moves button did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnexploredOut {
    /// `queued`, `nothing-to-do`, `already-solved`, `queue-full-account`.
    pub status: String,
    pub queued: usize,
    pub candidates: usize,
    /// The account's own waiting requests that the click moved to the front
    /// of its queue.
    pub moved: usize,
    /// The other candidates that were already in the queue.
    pub waiting: usize,
}

/// `request-moves/<key>/` (`views._request_moves` from the queue cap on).
#[derive(Clone, Debug)]
pub struct SiteMoves {
    pub now: av2_queue::Ms,
    pub account: String,
    pub ip: String,
    pub pos: PosId,
    /// The position's whole legal list (for `_complete_parent`).
    pub moves: av2_landing::link::Moves,
    /// The legal moves asked for, deduplicated, in the order given.
    pub wanted: Vec<PreparedMove>,
    /// The keys of the line the page is on (`_route_prefix_keys`).
    pub on_line: Vec<Key>,
    /// The page's validated route, `""` when none.
    pub route: String,
    pub chosen: Option<u64>,
    /// The moves the page showed without a search.  Such a move gets its
    /// first search or nothing: one that landed after the page was loaded
    /// would else buy the next rung (math_god, 27-Dec-2026).
    pub unsearched: Vec<String>,
    /// `false`: put the moves in the tree and request nothing (jean_heibig,
    /// 22-Dec-2026: "Add all replies").
    pub search: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovesOut {
    /// `queue-full-account` (refused before the batch), else `done`.
    pub status: String,
    /// `(uci, status)` per move, in order.
    pub outcomes: Vec<(String, String)>,
}

/// A line put in the tree move by move, as clicking through it would: each
/// move with the whole legal list of the position before it.  Nothing is
/// requested (a line sweep asks for its positions itself, `line_sweep.rs`).
#[derive(Clone, Debug)]
pub struct SiteLine {
    pub now: av2_queue::Ms,
    pub pos: PosId,
    pub steps: Vec<(PreparedMove, av2_landing::link::Moves)>,
}

/// `pv-verify/<key>/` (`views.api_pv_verify` from the queue cap on).
#[derive(Clone, Debug)]
pub struct SiteVerify {
    pub now: av2_queue::Ms,
    pub account: String,
    pub pos: PosId,
    pub route: String,
    pub line: usize,
    pub prepared: Box<av2_landing::verify::PreparedWalk>,
}

/// `proven-line-end/<key>/`: the walk down the proven line with the click's
/// materialisation (`views._walk_proven_line(pos, materialise=True)`).
#[derive(Clone, Debug)]
pub struct SiteProvenLine {
    pub now: av2_queue::Ms,
    pub pos: PosId,
}

/// The end of a jump: where it landed, the moves walked, and `""`,
/// `repetition` or `incomplete`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpOut {
    pub end: PosId,
    pub walked: Vec<String>,
    pub outcome: &'static str,
}

/// `views.JUMP_REPETITION`, `JUMP_INCOMPLETE`.
pub const JUMP_REPETITION: &str = "repetition";
pub const JUMP_INCOMPLETE: &str = "incomplete";

/// `views.PROVEN_LINE_MAX_PLIES` (`ingest.WON_LINE_MAX_PLIES`).
pub const PROVEN_LINE_MAX_PLIES: usize = av2_closure::chain::WON_LINE_MAX_PLIES;

/// The moves of a won line as stored (`won_line.split()`).
fn won_line(g: &dyn GraphRead, id: PosId) -> Vec<String> {
    av2_closure::won_line_text(g, id).split_whitespace().map(str::to_string).collect()
}

/// `_proven_next_move(pos)`.
fn proven_next_move(g: &dyn GraphRead, id: PosId) -> String {
    let c = g.core(id);
    if c.status() == Status::Unknown {
        return String::new();
    }
    match won_line(g, id).into_iter().next() {
        Some(m) => m,
        None => {
            if c.best_move.is_none() {
                String::new()
            } else {
                c.best_move.to_uci()
            }
        }
    }
}

fn edge_child(g: &dyn GraphRead, id: PosId, uci: &str) -> Option<PosId> {
    let mut es = Vec::new();
    g.children(id, &mut es);
    es.iter().find(|e| e.mv.to_uci() == uci).map(|e| e.child)
}

/// The graph a proven-line walk reads, and whether it may build a missing
/// chain (the click) or not (a read).
pub trait ProvenGraph {
    fn read(&self) -> &dyn GraphRead;
    /// Build `owner`'s chain (`ingest.materialise_won_line(owner)` and the
    /// cascade of what it closed); `false` when this walk may not build.
    fn build(&mut self, owner: PosId) -> Result<bool, RulesError>;
}

/// A read-only walk: stops where the tree does.
pub struct ReadOnly<'a>(pub &'a dyn GraphRead);

impl ProvenGraph for ReadOnly<'_> {
    fn read(&self) -> &dyn GraphRead {
        self.0
    }
    fn build(&mut self, _: PosId) -> Result<bool, RulesError> {
        Ok(false)
    }
}

/// `views._walk_proven_line(pos, materialise)`.  `needs_build` (read-only
/// walks): the walk stopped on a missing ply that the click would build.
pub fn walk_proven_line(g: &mut dyn ProvenGraph, pos: PosId) -> (JumpOut, bool) {
    let mut needs_build = false;
    if g.read().core(pos).status() == Status::Unknown {
        return (JumpOut { end: pos, walked: Vec::new(), outcome: "" }, false);
    }
    let mut node = pos;
    let mut walked: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::from([pos]);
    let line = won_line(g.read(), pos);
    let mut built: std::collections::HashSet<PosId> = std::collections::HashSet::new();
    for step in 0..PROVEN_LINE_MAX_PLIES {
        let (uci, owner) = if !line.is_empty() {
            (line.get(step).cloned().unwrap_or_default(), Some(pos))
        } else {
            let uci = proven_next_move(g.read(), node);
            let owner = (!won_line(g.read(), node).is_empty()).then_some(node);
            (uci, owner)
        };
        if uci.is_empty() {
            return (JumpOut { end: node, walked, outcome: "" }, needs_build);
        }
        let mut child = edge_child(g.read(), node, &uci);
        if child.is_none()
            && let Some(o) = owner
            && !built.contains(&o)
        {
            built.insert(o);
            match g.build(o) {
                Ok(true) => child = edge_child(g.read(), node, &uci),
                Ok(false) => needs_build = true,
                Err(e) => {
                    eprintln!("av2: proven line of {o}: {e}");
                }
            }
        }
        let Some(child) = child else {
            return (JumpOut { end: node, walked, outcome: JUMP_INCOMPLETE }, needs_build);
        };
        if !seen.insert(child) {
            return (JumpOut { end: node, walked, outcome: JUMP_REPETITION }, needs_build);
        }
        walked.push(uci);
        node = child;
    }
    let outcome = if !line.is_empty() && walked.len() >= line.len() { "" } else { JUMP_INCOMPLETE };
    (JumpOut { end: node, walked, outcome }, needs_build)
}

/// The writer's side of a proven-line click.
struct WriterProven<'a> {
    rules: &'a mut PipelineRules,
    g: &'a mut dyn GraphWrite,
    now: av2_queue::Ms,
    facts: &'a mut Vec<Fact>,
    calls: &'a mut Vec<Vec<PosId>>,
}

impl ProvenGraph for WriterProven<'_> {
    fn read(&self) -> &dyn GraphRead {
        &*self.g
    }
    fn build(&mut self, owner: PosId) -> Result<bool, RulesError> {
        self.rules.materialise_chain(self.g, owner, self.now, self.facts, self.calls)?;
        Ok(true)
    }
}

impl PipelineRules {
    /// One person's request as the queue answers it, expanding what a walk
    /// below the position asks for (docs/queue.md section 8).
    pub(crate) fn request_expanding(
        &mut self,
        g: &mut dyn GraphWrite,
        req: &RequestReq,
        facts: &mut Vec<Fact>,
    ) -> Result<RequestOut, RulesError> {
        let mut sanitized = req.clone();
        // The "improve distance" request only with the writer's switch on.
        sanitized.improve &= self.improve_distance;
        let input = Input::Request(sanitized);
        for _ in 0..EXPAND_ROUNDS {
            match self.queue_apply(g, &input, facts) {
                Output::Request(o) => return Ok(o),
                Output::Expand { positions } => self.expand_for_walk(g, req.now, &positions, facts)?,
                other => return Err(RulesError::Rejected(format!("request answered {other:?}"))),
            }
        }
        Err(RulesError::Rejected(format!("request on {}: still asking for expansions after {EXPAND_ROUNDS} rounds", req.pos)))
    }

    /// EXP-1 on the positions a walk reached, then the revivals of every
    /// child it reached (as a landing's expansion).
    fn expand_for_walk(
        &mut self,
        g: &mut dyn GraphWrite,
        now: av2_queue::Ms,
        positions: &[u64],
        facts: &mut Vec<Fact>,
    ) -> Result<(), RulesError> {
        let mut revive: Vec<u64> = Vec::new();
        for &p in positions {
            let Some(fen) = g.fen(PosId(p)) else { continue };
            let prepared = av2_expand::prepare(&fen).map_err(|e| RulesError::Rejected(format!("expand {p}: {e}")))?;
            let e = av2_expand::expand(g, PosId(p), &prepared).map_err(|e| RulesError::Rejected(format!("expand {p}: {e}")))?;
            revive.extend(e.children.iter().map(|c| c.0));
        }
        if !revive.is_empty() {
            revive.sort_unstable();
            revive.dedup();
            self.queue_apply(g, &Input::Revive { now, positions: revive }, facts);
        }
        Ok(())
    }

    /// The account's queue is full: true, with its `LANE_CAP_HIT` receipt.
    pub(crate) fn cap_reached(&mut self, g: &mut dyn GraphWrite, now: av2_queue::Ms, account: &str, facts: &mut Vec<Fact>) -> bool {
        matches!(
            self.queue_apply(g, &Input::AccountCap { now, account: account.to_string() }, facts),
            Output::Status { status } if status == "queue-full-account"
        )
    }

    /// `request/<key>/`.
    pub(crate) fn site_request(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SiteRequest,
        facts: &mut Vec<Fact>,
    ) -> Result<DoorRequestOut, RulesError> {
        let pos = s.req.pos;
        if let Some(target) = s.target {
            let env = GraphEnv::new(&*g);
            if let Some(done) = self.queue.completed_max_budget(pos, &env).filter(|&c| c >= target) {
                let mut detail = serde_json::Map::new();
                detail.insert("completed_budget".into(), serde_json::json!(done));
                let out = RequestOut { status: "already-analyzed".into(), detail };
                return Ok(DoorRequestOut { pos, seeded: false, out, ahead: None, task: None });
            }
        }
        let out = self.request_expanding(g, &s.req, facts)?;
        let ahead = if s.req.with_place && matches!(out.status.as_str(), "queued" | "already-queued" | "moved-to-front") {
            let env = GraphEnv::new(&*g);
            self.queue.user_queue_ahead(pos, s.req.now, &env)
        } else {
            None
        };
        let task = live_user_task(&self.queue, pos, &s.req.account);
        Ok(DoorRequestOut { pos, seeded: false, out, ahead, task })
    }

    /// `request-unexplored/<key>/`.
    pub(crate) fn site_unexplored(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SiteUnexplored,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<UnexploredOut, RulesError> {
        let answer = |status: &str| Ok(UnexploredOut { status: status.into(), queued: 0, candidates: 0, moved: 0, waiting: 0 });
        // A position proven lost for its side to move may still have its
        // unsearched replies queued (seaside_cliff, 2-Dec-2026): each
        // defence then gets its mate distance.  Only the children are ever
        // queued here (`unexplored_children` keeps open, unsearched ones);
        // the closed parent never is.
        let core = g.core(s.pos);
        if !core.user_servable() && !core.lost_to_move() {
            return answer("already-solved");
        }
        if self.cap_reached(g, s.now, &s.account, facts) {
            return answer("queue-full-account");
        }
        let not_made = match &s.missing {
            Some((missing, moves)) => self.make_missing(g, s, missing, moves, facts, calls)?,
            None => 0,
        };
        let unexplored = av2_queue::request::unexplored_children(&GraphEnv::new(&*g), s.pos.0);
        let candidates = unexplored.len() + not_made;
        if candidates == 0 {
            return answer("nothing-to-do");
        }
        let in_queue = unexplored.iter().filter(|(_, c)| !self.queue.live_tasks_of(*c).is_empty()).count();
        // The account's own waiting requests among them, as `(child, task,
        // place)`: the click asks for them again, which moves them to the
        // front of its queue.
        let mut own: Vec<(u64, u64, i64)> = unexplored
            .iter()
            .filter_map(|(_, c)| {
                let t = *self.queue.live_tasks_of(*c).first()?;
                let own = t.state == av2_queue::TState::Pending
                    && t.source == av2_queue::Source::User
                    && !s.account.is_empty()
                    && t.requested_by == s.account;
                own.then_some((*c, t.id, t.queue_seq))
            })
            .collect();
        // A limit names the children itself (the input's own field), so the
        // queue and its log need nothing new.  A reply already waiting stays
        // unanalysed until its search lands: it is skipped, so the next
        // click takes the next replies.  With none left to queue, the click
        // is for the account's own waiting ones.
        let children = s.limit.map(|l| {
            let new: Vec<u64> = unexplored.iter().map(|(_, c)| *c).filter(|&c| self.queue.live_tasks_of(c).is_empty()).take(l).collect();
            if new.is_empty() { own.iter().map(|o| o.0).take(l).collect() } else { new }
        });
        if let Some(children) = &children {
            if children.is_empty() {
                return Ok(UnexploredOut { status: "queued".into(), queued: 0, candidates, moved: 0, waiting: in_queue });
            }
            own.retain(|o| children.contains(&o.0));
        }
        let bulk = Input::BulkChildren {
            now: s.now,
            account: s.account.clone(),
            pos: s.pos.0,
            route: s.route.clone(),
            source: av2_queue::Source::User,
            children,
        };
        let queued = match self.queue_apply(g, &bulk, facts) {
            Output::Made { count } => count,
            _ => 0,
        };
        self.queue_apply(g, &Input::RequestReceipt { now: s.now, ip: s.ip.clone(), pos: s.pos.0 }, facts);
        let key = key_of(&*g, s.pos);
        facts.push(opaque("BULK_REQUEST", serde_json::json!({"ip": s.ip, "key": key, "queued": queued, "candidates": candidates})));
        // One request that was first already has not moved.
        let any = own.iter().any(|(c, id, seq)| self.queue.live_tasks_of(*c).iter().any(|t| t.id == *id && t.queue_seq != *seq));
        let moved = if any { own.len() } else { 0 };
        Ok(UnexploredOut { status: "queued".into(), queued, candidates, moved, waiting: in_queue - moved })
    }

    /// Put the `missing` replies in the tree, as following each one would,
    /// until the click has as many to request as it may; returns how many
    /// stay out.
    fn make_missing(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SiteUnexplored,
        missing: &[PreparedMove],
        moves: &av2_landing::link::Moves,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<usize, RulesError> {
        let mut edges = Vec::new();
        g.children(s.pos, &mut edges);
        let there: std::collections::HashSet<String> = edges.iter().map(|e| e.mv.to_uci()).collect();
        let missing: Vec<&PreparedMove> = missing.iter().filter(|m| !there.contains(&m.uci)).collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let new = av2_queue::request::unexplored_children(&GraphEnv::new(&*g), s.pos.0)
            .iter()
            .filter(|(_, c)| self.queue.live_tasks_of(*c).is_empty())
            .count();
        let cap = av2_queue::consts::UNEXPLORED_CLICK_CAP;
        let mut room = s.limit.map_or(cap, |l| l.min(cap)).saturating_sub(new);
        let mut made = 0;
        for m in &missing {
            if room == 0 {
                break;
            }
            let child = self.click_child(g, s.now, s.pos, m, None, facts, calls)?;
            made += 1;
            // A move into a position the tree knew already, searched or
            // waiting, adds nothing to request.
            let info = av2_queue::QueueEnv::pos(&GraphEnv::new(&*g), child.0);
            if av2_queue::request::is_unexplored(&info) && self.queue.live_tasks_of(child.0).is_empty() {
                room -= 1;
            }
        }
        self.door(g, &crate::landing::Door::Complete { now: s.now, pos: s.pos, moves: moves.clone() }, facts, calls)?;
        Ok(missing.len() - made)
    }

    /// `request-moves/<key>/` from the account's cap on: each move is made
    /// as following it would make it (`Door::Click` without completing the
    /// parent), then requested as from its own button with `one_search`; one
    /// `Door::Complete` at the end (`_complete_parent`).  With `search`
    /// off nothing is requested: a move is `added` or already `in-tree`
    /// (a repetition too: the position is complete only with every move), and
    /// the account's cap, which counts waiting requests, does not apply.
    pub(crate) fn site_moves(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SiteMoves,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<MovesOut, RulesError> {
        if s.search && self.cap_reached(g, s.now, &s.account, facts) {
            return Ok(MovesOut { status: "queue-full-account".into(), outcomes: Vec::new() });
        }
        let mut edges: std::collections::HashMap<String, PosId> = std::collections::HashMap::new();
        {
            let mut es = Vec::new();
            g.children(s.pos, &mut es);
            for e in es {
                edges.entry(e.mv.to_uci()).or_insert(e.child);
            }
        }
        let mut outcomes: Vec<(String, String)> = Vec::new();
        for (index, m) in s.wanted.iter().enumerate() {
            if s.search && s.on_line.contains(&m.child.key) {
                outcomes.push((m.uci.clone(), "blocked".into()));
                continue;
            }
            let (child, made) = match edges.get(&m.uci) {
                Some(&c) => (c, false),
                None => {
                    let c = self.click_child(g, s.now, s.pos, m, None, facts, calls)?;
                    edges.insert(m.uci.clone(), c);
                    (c, true)
                }
            };
            if !s.search {
                outcomes.push((m.uci.clone(), if made { "added" } else { "in-tree" }.into()));
                continue;
            }
            let req = RequestReq {
                now: s.now,
                account: s.account.clone(),
                pos: child.0,
                ip: s.ip.clone(),
                route: child_route(&s.route, &m.uci),
                budget_floor: s.chosen,
                only_if_missing: s.chosen.is_some() || s.unsearched.contains(&m.uci),
                one_search: true,
                only_unexplored: false,
                background: false,
                then_verify: false,
                improve: false,
                with_place: false,
            };
            let out = self.request_expanding(g, &req, facts)?;
            if out.status == "queue-full-account" {
                outcomes.extend(s.wanted[index..].iter().map(|r| (r.uci.clone(), "queue-full".to_string())));
                break;
            }
            outcomes.push((m.uci.clone(), out.status));
        }
        self.door(g, &crate::landing::Door::Complete { now: s.now, pos: s.pos, moves: s.moves.clone() }, facts, calls)?;
        let queued = outcomes.iter().filter(|(_, st)| st == "queued").count();
        let key = key_of(&*g, s.pos);
        facts.push(opaque(
            "BULK_REQUEST",
            serde_json::json!({"ip": s.ip, "key": key, "via": if s.search { "moves" } else { "add" },
                               "queued": queued, "candidates": s.wanted.len()}),
        ));
        Ok(MovesOut { status: "done".into(), outcomes })
    }

    /// `_materialise_child(pos, uci, complete_parent)`: `parent_moves` when
    /// the position before is completed too.
    fn click_child(
        &mut self,
        g: &mut dyn GraphWrite,
        now: av2_queue::Ms,
        parent: PosId,
        m: &PreparedMove,
        parent_moves: Option<av2_landing::link::Moves>,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<PosId, RulesError> {
        let click =
            crate::landing::Door::Click { now, parent, mv: m.mv, child: m.child.clone(), child_moves: m.child_moves.clone(), parent_moves };
        let id = match self.door(g, &click, facts, calls)? {
            crate::pipeline::PipelineOutput::Door(s) => s.pos,
            _ => None,
        };
        id.or_else(|| av2_expand::find(&*g, &m.child.key).ok().flatten())
            .ok_or_else(|| RulesError::Rejected(format!("click: {} was not made", m.uci)))
    }

    pub(crate) fn site_line(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SiteLine,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<(), RulesError> {
        let mut at = s.pos;
        for (m, moves) in &s.steps {
            at = self.click_child(g, s.now, at, m, Some(moves.clone()), facts, calls)?;
        }
        Ok(())
    }

    /// `pv-verify/<key>/` from the account's cap on: `None` when the cap
    /// refused it.
    pub(crate) fn site_verify(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SiteVerify,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<Option<av2_landing::verify::VerifyOutcome>, RulesError> {
        if self.cap_reached(g, s.now, &s.account, facts) {
            return Ok(None);
        }
        let door = crate::landing::Door::VerifyPv {
            now: s.now,
            pos: s.pos,
            account: s.account.clone(),
            route: s.route.clone(),
            line: s.line,
            prepared: s.prepared.clone(),
        };
        match self.door(g, &door, facts, calls)? {
            crate::pipeline::PipelineOutput::Verified(v) => Ok(Some(v)),
            other => Err(RulesError::Rejected(format!("verify answered {other:?}"))),
        }
    }

    /// `proven-line-end/<key>/`: the walk, building what it lacks.
    pub(crate) fn site_proven_line(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SiteProvenLine,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> JumpOut {
        let mut w = WriterProven { rules: self, g, now: s.now, facts, calls };
        walk_proven_line(&mut w, s.pos).0
    }

    /// `ingest.materialise_won_line(owner)` then `backup_cascade(closed)` and
    /// `backup_backed_evals(closed)`, with the closures' effects as a door's.
    fn materialise_chain(
        &mut self,
        g: &mut dyn GraphWrite,
        owner: PosId,
        now: av2_queue::Ms,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<(), RulesError> {
        use av2_rules::effects::{Attribution, Recorder};
        let attribution = Attribution::default();
        let mut rec = Recorder::default();
        let mut out = av2_closure::Out::default();
        let tables = self.tables.clone();
        let made = {
            let mut pc = av2_rules::proofs::ProofCalls::new(&mut rec);
            let mut buyer = self.queue.quality_buyer(now);
            let mut z = av2_prepare::FsfZeroing;
            let made = {
                let mut env = av2_rules::climb::ClimbEnv {
                    cfg: &self.cfg,
                    effects: &mut pc,
                    zeroing: &mut z,
                    tasks: &mut buyer,
                    loops: &mut self.loops,
                    attribution: &attribution,
                };
                av2_closure::chain::materialise_won_line(g, &mut env, &mut out, owner, false, tables.as_deref()).map_err(|e| match e {
                    av2_closure::DoorError::Graph(ge) => RulesError::Graph(ge),
                    other => RulesError::Rejected(other.to_string()),
                })?
            };
            calls.extend(pc.calls);
            facts.extend(buyer.finish_fact());
            made
        };
        self.apply_intents(g, &mut out, None, now, facts);
        {
            let key = |id: PosId| key_of(&*g, id);
            for c in &rec.closed {
                facts.push(crate::projection::closure_fact(c, &key));
            }
            for e in &out.events {
                facts.push(opaque(e.kind, e.payload.clone()));
            }
            facts.extend(rec.events.iter().map(|e| e.to_fact(&key)));
        }
        self.closures(g, &rec, now, facts);
        if !made.closed_keys.is_empty() {
            self.climb_from(g, &made.closed_keys, &made.closed_keys, &attribution, None, now, facts, calls)?;
        }
        Ok(())
    }
}

/// The route a move's request is listed under: the page's route plus the
/// move, when that still fits a `?play=` link (`_validated_route_for` on the
/// child: the parent's route was validated and the child exists by now).
pub fn child_route(route: &str, uci: &str) -> String {
    if route.is_empty() {
        return String::new();
    }
    let r = format!("{route},{uci}");
    let plies = r.split(',').count();
    if plies > av2_view::lineage::PLAY_ROUTE_MAX_PLIES || r.len() > av2_view::lineage::PLAY_ROUTE_MAX_CHARS {
        return String::new();
    }
    r
}
/// `fen/`: a position the tree does not have yet is seeded
/// (`get_or_create_position_linked` and its climb).  With `ip` (the position
/// box) it also writes v1's `RequestLog(ip, position)` and the `SEEDED`
/// event; the one-result opening jump writes neither.
#[derive(Clone, Debug)]
pub struct SiteSeed {
    pub now: av2_queue::Ms,
    pub new: av2_expand::NewPosition,
    pub moves: av2_landing::link::Moves,
    pub ip: Option<String>,
}

impl PipelineRules {
    /// `fen/`'s seed: the position's id, made if it was missing.
    pub(crate) fn site_seed(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SiteSeed,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<PosId, RulesError> {
        if let Some(id) = av2_expand::find(&*g, &s.new.key).map_err(|e| RulesError::Rejected(format!("seed: {e}")))? {
            return Ok(id);
        }
        let create = crate::landing::Door::Create { now: s.now, new: s.new.clone(), campaign: None, moves: s.moves.clone() };
        let id = match self.door(g, &create, facts, calls)? {
            crate::pipeline::PipelineOutput::Door(d) => d.pos,
            _ => None,
        };
        let id = id
            .or_else(|| av2_expand::find(&*g, &s.new.key).ok().flatten())
            .ok_or_else(|| RulesError::Rejected(format!("seed: {} was not created", s.new.key.to_hex())))?;
        if let Some(ip) = &s.ip {
            self.queue_apply(g, &Input::RequestReceipt { now: s.now, ip: ip.clone(), pos: id.0 }, facts);
            facts.push(opaque("SEEDED", serde_json::json!({"key": s.new.key.to_hex(), "fen": s.new.fen, "ip": ip})));
        }
        Ok(id)
    }
}
