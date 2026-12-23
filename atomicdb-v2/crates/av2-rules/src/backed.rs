//! Steps 6 and 7 of the port: the inputs of the backed decision and the
//! decision itself.
//!
//! - BKD-1 child contributions (`_child_contribution`, `_ChildValue`), the
//!   echo rule (BKD-1.3), and BKD-1.4, v2 only: a walked value counts for
//!   one ply (`config::walked_one_ply`, jean 20-Dec-2026), and BKD-1.5, v2
//!   only: the parent's line stands over a shallower child search
//!   (`lines_stand`, `config::line_stands`, jean 20-Dec-2026)
//! - BKD-2 comparisons (`conv::better_for_mover`, the quality tolerance)
//! - BKD-3 floors (`is_floor`, `_showcase_lines`, `_beats_certificate`,
//!   `refuses_floor`), and BKD-3.5, v2 only: a Black position whose every
//!   reply is searched is no floor (`replies_searched`,
//!   `config::replies_searched`, jean 22-Dec-2026)
//! - BKD-4 coverage (`_showcase_bound`, `coverage_is_partial`, bounded and
//!   complete), and BKD-4.4, v2 only: math_god's leftover-replies cap
//!   (`leftover_capped`, poll 16-Dec-2026)
//! - BKD-5 `_backed_for` (with the repetition branches ready for the flags
//!   the loop rules set: `cycles`, `returns`, `circular`), and BKD-5.6, v2
//!   only: MoKy's discrepancies in a complete branch
//!   (`config::complete_discrepancies`, jean 20-Dec-2026)
//! - BKD-6 the tie order (`_best_child`, `_proof_rank`, `_defence_moves`,
//!   `_grounding`)
//!
//! `backed_eval` and every value here are White's point of view.

use crate::bands::PLAIN_MAX;
use crate::config::BACKED_ECHO_PLIES;
use crate::conv::{MATE_BAND, PROVEN_QUALITY, TB_CLAMP_CEILING, better_for_mover, status_eval, stm_white, uci_order};
use av2_model::{Core, Ext, GraphRead, Move, PosId, Status};
use serde_json::Value;

/// `ingest.BACKED_QUALITY_TOLERANCE` = 0.5, compared exactly as
/// `2 * quality < own_quality`.
pub const BACKED_QUALITY_TOLERANCE_DEN: u128 = 2;
/// `REQUEST_BUDGET_LADDER[0]`: the rung a floor's purchase is held at (BKD-3.3).
pub const REQUEST_FIRST_RUNG: u64 = 128_000_000;

/// `_ChildValue`: what a child gives the parent's negamax.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildValue {
    pub mv: Move,
    pub value: Option<i32>,
    pub quality: u64,
    pub plies: i64,
    pub id: PosId,
    /// The child's `backed_move` when its value is borrowed (else `NONE`).
    pub spine: Move,
    /// Decided child: its value is the truth (BKD-1.1).
    pub exact: bool,
    /// Plies to mate of a decided child (ties only, BKD-6.2).
    pub mate_in: Option<i64>,
    /// BKD-3.1.
    pub floor: bool,
    /// Set by the repetition walk (LOOP-1.1): the edge comes back here.
    pub cycles: bool,
    /// BKD-6.4: the parent's pointer through this move would close a loop.
    pub returns: bool,
    /// BKD-6.4: the child's pointers run into a loop elsewhere.
    pub circular: bool,
    /// BKD-1.5: the value is the parent's own line through this move, which
    /// stands over the child's shallower search; the child is bought deeper.
    pub line: bool,
}

impl ChildValue {
    pub fn uninformed(mv: Move, id: PosId) -> ChildValue {
        ChildValue {
            mv,
            value: None,
            quality: 0,
            plies: 0,
            id,
            spine: Move::NONE,
            exact: false,
            mate_in: None,
            floor: false,
            cycles: false,
            returns: false,
            circular: false,
            line: false,
        }
    }
}

/// BKD-3.1 `is_floor`: a backed value on a child never searched and not
/// decided.
#[inline]
pub fn is_floor(status: Status, nodes_invested: u64, backed_eval: Option<i32>) -> bool {
    backed_eval.is_some() && nodes_invested == 0 && status_eval(status).is_none()
}

/// BKD-1.1 to BKD-1.3 `_child_contribution`, with v1's `BACKED_ECHO_PLIES`.
pub fn child_contribution(mv: Move, id: PosId, child: &Core, ext: &Ext) -> ChildValue {
    child_contribution_with(mv, id, child, ext, BACKED_ECHO_PLIES)
}

/// `_child_contribution` with the echo cut (BKD-1.3) at `echo_plies`: a
/// backed value carried further than that is no longer read at face value
/// (`RulesConfig::echo_plies`; v1's tests patch the module constant).
///
/// BKD-1.4 (v2 only; Eclipsia's complaint, approved by jean on 20-Dec-2026):
/// a walked value, one with no engine node behind it (the child has neither
/// its own search nor any weight in its backing), counts for one ply.  A
/// walked child carrying a backed value up from below (`backed_plies >= 1`)
/// is read as its own eval, as the echo cut reads a value carried too far,
/// and with no eval of its own it informs nothing until it is searched.  A
/// draw (0) is not cut: weightless repetition verdicts are the loop rules'.
/// Switch: [`crate::config::walked_one_ply`].
pub fn child_contribution_with(mv: Move, id: PosId, child: &Core, ext: &Ext, echo_plies: u16) -> ChildValue {
    let mut c = ChildValue::uninformed(mv, id);
    if let Some(exact) = status_eval(child.status()) {
        c.value = Some(exact);
        c.quality = PROVEN_QUALITY;
        c.exact = true;
        c.mate_in = child.mate().map(i64::from);
        return c;
    }
    let backed = child.backed().map(i32::from);
    // BKD-1.4: a walked value (no engine node behind it) is read for one ply.
    // A draw (0) is left alone: it is the loop rules' repetition verdict,
    // weightless by design, and they decide how far it counts.
    let walked = ext.backed_nodes == 0 && ext.nodes_invested == 0 && backed != Some(0);
    let cut = if walked && crate::config::walked_one_ply() { 0 } else { echo_plies };
    if backed.is_some() && child.backed_plies <= cut {
        c.value = backed;
        c.quality = ext.backed_nodes.max(ext.nodes_invested);
        c.plies = child.backed_plies as i64;
        c.spine = child.backed_move;
        c.floor = is_floor(child.status(), ext.nodes_invested, backed);
        return c;
    }
    if let Some(e) = child.eval() {
        c.value = Some(e as i32);
        c.quality = ext.nodes_invested;
    }
    c
}

/// `c`, a child of `parent`, read as an echo (BKD-1.3): its own eval, or
/// nothing, as if its borrowed number had been carried past the echo cut
/// (`ascent::loop_echo_child`).  The loop marks of `c` are kept.
pub fn echo_read(g: &dyn GraphRead, parent: PosId, c: &ChildValue) -> ChildValue {
    let e = av2_model::Edge { child: c.id, mv: c.mv };
    let mut r = child_contribution_with(c.mv, c.id, &g.edge_core(parent, &e), &g.ext(c.id).unwrap_or_default(), 0);
    r.cycles = c.cycles;
    r.returns = c.returns;
    r.circular = c.circular;
    r
}

/// The children of `id` as the backed decision reads them, in edge order
/// (v1 `_backed_children_by_parent`; its order is the database's and only
/// orders the discrepancies, see `docs/rules-port-status.md`).
pub fn children_of(g: &dyn GraphRead, id: PosId, buf: &mut Vec<av2_model::Edge>) -> Vec<ChildValue> {
    children_of_with(g, id, buf, BACKED_ECHO_PLIES)
}

/// [`children_of`] with the echo cut at `echo_plies`, and the parent's lines
/// standing over shallower child searches (BKD-1.5, [`lines_stand`]).
pub fn children_of_with(g: &dyn GraphRead, id: PosId, buf: &mut Vec<av2_model::Edge>, echo_plies: u16) -> Vec<ChildValue> {
    buf.clear();
    g.children(id, buf);
    let exts: Vec<Ext> = buf.iter().map(|e| g.ext(e.child).unwrap_or_default()).collect();
    let mut kids: Vec<ChildValue> =
        buf.iter().zip(&exts).map(|(e, x)| child_contribution_with(e.mv, e.child, &g.edge_core(id, e), x, echo_plies)).collect();
    if crate::config::line_stands() {
        lines_stand(g, id, &exts, &mut kids);
    }
    settle_floors(g, id, &mut kids);
    kids
}

// ---------------------------------------------------------------- BKD-3.5

/// BKD-3.5 (v2 only; jean, 22-Dec-2026): is `id` an open position with Black
/// to move that nobody searched, whose every legal reply is in the tree
/// (`expanded`) and either decided or searched itself?  Its value is then the
/// best of a complete, searched list of replies, not a floor.  Always false
/// with the rule off ([`crate::config::replies_searched`]).
///
/// It reads every reply's row: ask it only where the answer matters.
pub fn replies_searched(g: &dyn GraphRead, id: PosId) -> bool {
    if !crate::config::replies_searched() {
        return false;
    }
    let core = g.core(id);
    if stm_white(&core) || core.status() != Status::Unknown || !core.expanded() {
        return false;
    }
    let invested = |p: PosId| g.ext(p).map(|e| e.nodes_invested).unwrap_or(0);
    if invested(id) != 0 {
        return false;
    }
    let mut replies = Vec::new();
    g.children(id, &mut replies);
    !replies.is_empty() && replies.iter().all(|e| status_eval(g.core(e.child).status()).is_some() || invested(e.child) > 0)
}

/// BKD-3.5 on the children of `parent`: those whose replies are all searched
/// ([`replies_searched`]) are no floors.  Only a floor that beats the
/// parent's bound is looked into, the only case BKD-3.3 would hold back.
pub fn settle_floors(g: &dyn GraphRead, parent: PosId, kids: &mut [ChildValue]) {
    if !crate::config::replies_searched() || !kids.iter().any(|c| c.floor) || !stm_white(&g.core(parent)) {
        return;
    }
    let Some(ext) = g.ext(parent).filter(|x| !x.analysis.is_none()) else { return };
    let bound = match av2_model::record::derived::bound_of(ext.showcase_word) {
        Some(None) => return,
        Some(bound) => bound,
        None => None, // not derived: look into every floor
    };
    for c in kids.iter_mut().filter(|c| c.floor) {
        if bound.is_none_or(|b| c.value.is_some_and(|v| better_for_mover(v, b, true))) && replies_searched(g, c.id) {
            c.floor = false;
        }
    }
}

// ---------------------------------------------------------------- BKD-1.5

/// One current line of a position's analysis as BKD-1.5 reads it: the move
/// heading it, its plain eval (White's point of view) and its search depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineValue {
    pub mv: Move,
    pub eval: i32,
    pub depth: u32,
}

/// The `depth N` of a UCI `info` line (the last one wins, as `info_fields`).
pub fn raw_depth(raw: &str) -> Option<u32> {
    let mut words = raw.split_whitespace();
    let mut found = None;
    while let Some(w) = words.next() {
        if w == "depth"
            && let Some(n) = words.clone().next().and_then(|n| n.parse::<u32>().ok())
        {
            found = Some(n);
        }
    }
    found
}

fn current_lines(v: &Value) -> impl Iterator<Item = &serde_json::Map<String, Value>> {
    let items: &[Value] = match v {
        Value::Array(items) => items,
        _ => &[],
    };
    items.iter().filter_map(Value::as_object).filter(|l| !truthy(l.get("prior_pass")))
}

fn line_head(l: &serde_json::Map<String, Value>) -> Option<Move> {
    let head = match l.get("move") {
        Some(v) if truthy(Some(v)) => v.as_str(),
        _ => match l.get("pv") {
            Some(Value::Array(pv)) => pv.first().and_then(Value::as_str),
            _ => None,
        },
    }?;
    Move::parse(head).ok()
}

/// The current lines of an `analysis` value that BKD-1.5 can stand on: a
/// plain integer eval (no mate score, not in the mate or tablebase bands), an
/// exact score (no `lowerbound` / `upperbound`), and a depth.  The first line
/// of each move counts.
pub fn line_values(v: &Value) -> Vec<LineValue> {
    let mut out: Vec<LineValue> = Vec::new();
    for l in current_lines(v) {
        if !matches!(l.get("mate"), None | Some(Value::Null)) {
            continue;
        }
        let Some(eval) = l.get("eval_cp").and_then(Value::as_i64).filter(|e| e.unsigned_abs() <= PLAIN_MAX as u64) else { continue };
        let Some(raw) = l.get("raw").and_then(Value::as_str) else { continue };
        if raw.split_whitespace().any(|w| w == "lowerbound" || w == "upperbound") {
            continue;
        }
        let (Some(mv), Some(depth)) = (line_head(l), raw_depth(raw)) else { continue };
        if !out.iter().any(|x| x.mv == mv) {
            out.push(LineValue { mv, eval: eval as i32, depth });
        }
    }
    out
}

/// The nodes of the search that wrote the current lines (the last `nodes N`
/// of the first one).  `nodes_invested` adds up every search of a position:
/// two of 128M are 256M there, but the lines come from one of them.
pub fn pass_nodes(v: &Value) -> Option<u64> {
    let raw = current_lines(v).next()?.get("raw")?.as_str()?;
    let words: Vec<&str> = raw.split_whitespace().collect();
    words.windows(2).rev().find(|w| w[0] == "nodes").and_then(|w| w[1].parse().ok())
}

/// The depth of a position's own search: that of the first current line of
/// its analysis.
pub fn own_depth(v: &Value) -> Option<u32> {
    current_lines(v).next().and_then(|l| l.get("raw")).and_then(Value::as_str).and_then(raw_depth)
}

fn analysis_value(g: &dyn GraphRead, ext: &Ext) -> Option<Value> {
    if ext.analysis.is_none() {
        return None;
    }
    serde_json::from_slice(&g.blob(ext.analysis)?).ok()
}

/// BKD-1.5 (v2 only; math_god's Nxg5 and Eclipsia's 104d5f97, approved by
/// jean on 20-Dec-2026): the parent's line for a move stands until the
/// child's own search reaches about the line's depth.
///
/// A child of `parent` is read at the eval of the parent's current line it
/// heads ([`line_values`]) when
/// - it is not decided (BKD-1.1 always holds), and its value is plain (a
///   mate or tablebase number is the mate rules');
/// - it was searched with at most half the parent's nodes (a child nobody
///   searched is a floor, BKD-3, or walked, BKD-1.4), and nothing heavier
///   than half the parent's search backs its value.  Two searches of one
///   budget differ by a few hundred nodes of overshoot: neither is the
///   cheap search the rule is for;
/// - its own search ([`own_depth`]) is shallower than the line by more than
///   one ply: `child depth + 1 < line depth`.  Where either depth is not
///   known, the child keeps its value;
/// - half of the parent's nodes means half of the one search the lines come
///   from ([`pass_nodes`]), not of all its searches together;
/// - its value does not come from a search further down that reaches the same
///   depth ([`value_depth`]; MoKy, approved by jean on 23-Dec-2026;
///   [`crate::config::line_depth`]).
///
/// The move then weighs the parent's own search, at distance 0, and the
/// child is bought a deeper search (`ChildValue::line`, a discrepancy at
/// the parent's quality).  Switch: [`crate::config::line_stands`].
pub fn lines_stand(g: &dyn GraphRead, parent: PosId, exts: &[Ext], kids: &mut [ChildValue]) {
    let Some(p) = g.ext(parent) else { return };
    let own = p.nodes_invested;
    let lighter = |q: u64| q.saturating_mul(2) <= own;
    let candidate = |c: &ChildValue, x: &Ext| {
        !c.exact
            && c.value.is_some_and(|v| v.unsigned_abs() <= PLAIN_MAX as u32)
            && x.nodes_invested > 0
            && lighter(x.nodes_invested)
            && lighter(c.quality)
    };
    if p.analysis.is_none() || !kids.iter().zip(exts).any(|(c, x)| candidate(c, x)) {
        return;
    }
    let Some(analysis) = analysis_value(g, &p) else { return };
    let lines = line_values(&analysis);
    // math_god's case of 23-Dec-2026: the lines are one search's, so a child
    // is cheap against that search, not against every search of the parent.
    let pass = if crate::config::line_depth() { pass_nodes(&analysis).unwrap_or(own).min(own) } else { own };
    let lighter = |q: u64| q.saturating_mul(2) <= pass;
    for (c, x) in kids.iter_mut().zip(exts) {
        if !candidate(c, x) {
            continue;
        }
        if !lighter(x.nodes_invested) || !lighter(c.quality) {
            continue;
        }
        let Some(line) = lines.iter().find(|l| l.mv == c.mv) else { continue };
        let Some(depth) = analysis_value(g, x).as_ref().and_then(own_depth) else { continue };
        if depth + 1 >= line.depth {
            continue;
        }
        if crate::config::line_depth() && value_depth(g, c.id).is_some_and(|d| d + 1 >= line.depth) {
            continue;
        }
        c.value = Some(line.eval);
        c.quality = own;
        c.plies = 0;
        c.spine = Move::NONE;
        c.floor = false;
        c.line = true;
    }
}

/// The depth that comes up with the value of `id`: the plies down to the
/// position whose own search gives it, plus the depth of that search
/// ([`own_depth`]).  It follows the backed moves while the stored distance
/// falls by one at each step; where it does not (a parent's line stands
/// there, or the row is not settled yet), the value is that position's own.
/// `None` for a decided position, a loop, or a search with no known depth.
pub fn value_depth(g: &dyn GraphRead, id: PosId) -> Option<u32> {
    let (mut at, mut seen, mut buf) = (id, Vec::new(), Vec::new());
    loop {
        if seen.contains(&at) || seen.len() > BACKED_ECHO_PLIES as usize {
            return None;
        }
        seen.push(at);
        let core = g.core(at);
        if status_eval(core.status()).is_some() {
            return None;
        }
        let next = if core.backed_move.is_none() {
            None
        } else {
            buf.clear();
            g.children(at, &mut buf);
            buf.iter().find(|e| e.mv == core.backed_move).map(|e| e.child).filter(|&c| {
                let below = g.core(c);
                let informed = !below.backed_move.is_none() || g.ext(c).is_some_and(|x| x.nodes_invested > 0);
                informed && below.backed_plies + 1 == core.backed_plies
            })
        };
        match next {
            Some(c) => at = c,
            None => return Some(seen.len() as u32 - 1 + own_depth(&analysis_value(g, &g.ext(at)?)?)?),
        }
    }
}

// ---------------------------------------------------------------- showcase

/// The certificate of a multipv showcase: its bound (BKD-4.1) and the moves
/// heading its current lines (BKD-3.2).  Empty lines exactly when no bound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Showcase {
    pub bound: Option<i32>,
    pub lines: Vec<Move>,
}

/// Parse `last_analysis` (a JSON list of lines).
pub fn showcase_of(last_analysis: Option<&Value>) -> Showcase {
    let Some(Value::Array(items)) = last_analysis else { return Showcase::default() };
    let current: Vec<&serde_json::Map<String, Value>> =
        items.iter().filter_map(|l| l.as_object()).filter(|l| !truthy(l.get("prior_pass"))).collect();
    if current.len() < 2 {
        return Showcase::default();
    }
    // `isinstance(worst, int)`: an integer JSON number (a bool is an int to
    // Python too; no worker sends one).
    let bound = match current.last().unwrap().get("eval_cp") {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.as_i64().map(|v| v as i32),
        Some(Value::Bool(b)) => Some(*b as i32),
        _ => None,
    };
    if bound.is_none() {
        return Showcase::default();
    }
    let mut lines = Vec::new();
    for l in current {
        let head = match l.get("move") {
            Some(v) if truthy(Some(v)) => v.as_str().map(str::to_string),
            _ => match l.get("pv") {
                Some(Value::Array(pv)) if !pv.is_empty() => pv[0].as_str().map(str::to_string),
                _ => None,
            },
        };
        if let Some(Ok(m)) = head.filter(|s| !s.is_empty()).map(|s| Move::parse(&s))
            && !lines.contains(&m)
        {
            lines.push(m);
        }
    }
    Showcase { bound, lines }
}

/// Read and parse a position's `last_analysis` blob.
pub fn showcase_from_graph(g: &dyn GraphRead, id: PosId) -> Showcase {
    let Some(ext) = g.ext(id) else { return Showcase::default() };
    if ext.analysis.is_none() {
        return Showcase::default();
    }
    let Some(bytes) = g.blob(ext.analysis) else { return Showcase::default() };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => showcase_of(Some(&v)),
        Err(_) => Showcase::default(),
    }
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

/// BKD-3.3 `_beats_certificate`: a floor, outside the lines, better for the
/// mover than their last.
#[inline]
pub fn beats_certificate(floor: bool, value: i32, mv: Move, show: &Showcase, stm_white: bool) -> bool {
    floor && show.bound.is_some_and(|b| !show.lines.contains(&mv) && better_for_mover(value, b, stm_white))
}

/// BKD-3.4 `refuses_floor`: the same predicate for one row of a page.
pub fn refuses_floor(row: &Core, show: &Showcase, child: &Core, child_ext: &Ext, mv: Move) -> bool {
    let backed = child.backed().map(i32::from);
    beats_certificate(is_floor(child.status(), child_ext.nodes_invested, backed), backed.unwrap_or(0), mv, show, stm_white(row))
        && backed.is_some()
}

/// BKD-4.2 `coverage_is_partial`.
pub fn coverage_is_partial(expanded: bool, children: &[ChildValue]) -> bool {
    let informed = children.iter().filter(|c| c.value.is_some()).count();
    if informed == 0 {
        return true;
    }
    !(expanded && informed == children.len())
}

// ---------------------------------------------------------------- ties

/// `float('-inf')` / `float('inf')` in the tie keys.
const NEG_INF: i64 = i64::MIN;
const POS_INF: i64 = i64::MAX;

/// BKD-6.4 `_grounding`.
#[inline]
pub fn grounding(c: &ChildValue) -> i64 {
    if c.returns {
        0
    } else if c.circular {
        1
    } else {
        2
    }
}

/// BKD-6.2 `_proof_rank`.
pub fn proof_rank(c: &ChildValue, stm_white: bool) -> (i64, i64) {
    let v = match (c.exact, c.value) {
        (true, Some(v)) if v != 0 => v,
        _ => return (0, 0),
    };
    let wins = (v > 0) == stm_white;
    match c.mate_in {
        None => (if wins { 1 } else { -1 }, NEG_INF),
        Some(m) => {
            if wins {
                (1, -m)
            } else {
                (-1, m)
            }
        }
    }
}

/// BKD-6.3 `_defence_moves`.
pub fn defence_moves(c: &ChildValue, stm_white: bool) -> Option<i64> {
    let v = c.value?;
    if (v < 0) != stm_white || v == 0 {
        return None;
    }
    if c.exact {
        return Some(match c.mate_in {
            None => NEG_INF,
            Some(m) => (m + 1).div_euclid(2),
        });
    }
    let a = v.unsigned_abs() as i64;
    if a >= 10_000 {
        return Some(POS_INF);
    }
    if a > TB_CLAMP_CEILING as i64 {
        return Some(10_000 - a);
    }
    None
}

type TieKey = (i64, i64, (i64, i64), u64, i64, bool);

/// `a` and `b` tie in BKD-6.1's order on everything before the distance:
/// the same value, grounding, proof rank and support, neither a defence
/// count (not mate values).  Then only the distance (shorter first) and the
/// own move separate them.
pub fn ties_before_distance(a: &ChildValue, b: &ChildValue, stm_white: bool) -> bool {
    a.value.is_some()
        && a.value == b.value
        && defence_moves(a, stm_white).is_none()
        && defence_moves(b, stm_white).is_none()
        && grounding(a) == grounding(b)
        && proof_rank(a, stm_white) == proof_rank(b, stm_white)
        && a.quality == b.quality
}

/// BKD-6.1 `_best_child`: the index (into `children`) of the child the side
/// to move stands on, among informed `children` (all must be informed).
pub fn best_child(children: &[ChildValue], idx: &[usize], stm_white: bool, own_move: Move) -> usize {
    let sign: i64 = if stm_white { 1 } else { -1 };
    let mut order: Vec<usize> = idx.to_vec();
    order.sort_by_key(|&i| uci_order(children[i].mv));
    let defences: Vec<Option<i64>> = order.iter().map(|&i| defence_moves(&children[i], stm_white)).collect();
    let longest = !order.is_empty() && defences.iter().all(Option::is_some);
    let own = |c: &ChildValue| !own_move.is_none() && c.mv == own_move;
    let key = |k: usize| -> TieKey {
        let c = &children[order[k]];
        if longest {
            (grounding(c), defences[k].unwrap(), proof_rank(c, stm_white), c.quality, -c.plies, own(c))
        } else {
            (sign * c.value.unwrap() as i64, grounding(c), proof_rank(c, stm_white), c.quality, -c.plies, own(c))
        }
    };
    let mut best = 0;
    let mut best_key = key(0);
    for k in 1..order.len() {
        let kk = key(k);
        if kk > best_key {
            best = k;
            best_key = kk;
        }
    }
    order[best]
}

// ---------------------------------------------------------------- decision

/// The four backed columns: `(backed_eval, backed_move, backed_plies,
/// backed_nodes)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Backed {
    pub value: Option<i32>,
    pub mv: Move,
    pub plies: i64,
    pub quality: u64,
}

impl Backed {
    pub const NOTHING: Backed = Backed { value: None, mv: Move::NONE, plies: 0, quality: 0 };

    /// What a row stores (`_backed_stored`'s left side).
    pub fn stored(core: &Core, ext: &Ext) -> Backed {
        Backed { value: core.backed().map(i32::from), mv: core.backed_move, plies: core.backed_plies as i64, quality: ext.backed_nodes }
    }
}

/// What `_backed_for` reads of the row.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub id: PosId,
    pub core: Core,
    pub nodes_invested: u64,
}

/// A question the decision leaves open, bought at the end of the level
/// (BKD-11): `(move, parent, quality)`.
pub type Discrepancy = (Move, PosId, u64);

/// BKD-5.1 `_backed_for`.  `children` are the `ChildValue`s of all the
/// row's edges; repetitions among them are set to 0 with no weight in place,
/// as v1 does to its child objects.
pub fn backed_for(
    row: &Row,
    children: &mut [ChildValue],
    mut discrepancies: Option<&mut Vec<Discrepancy>>,
    show: &Showcase,
    mut cycle_picks: Option<&mut Vec<Discrepancy>>,
) -> Backed {
    let core = &row.core;
    if let Some(exact) = status_eval(core.status()) {
        return Backed { value: Some(exact), mv: core.best_move, plies: 0, quality: PROVEN_QUALITY };
    }
    if !children.iter().any(|c| c.value.is_some()) {
        return Backed::NOTHING;
    }
    let stm = stm_white(core);
    for c in children.iter_mut() {
        if c.value.is_some() && c.cycles {
            c.value = Some(0);
            c.quality = 0;
        }
    }
    let own = core.eval().map(i32::from);
    let own_quality = row.nodes_invested;
    // BKD-1.5: a move valued at the parent's line buys its child a search at
    // the parent's depth.
    if let Some(d) = discrepancies.as_deref_mut() {
        for c in children.iter().filter(|c| c.line) {
            if !d.iter().any(|&(m, p, _)| m == c.mv && p == row.id) {
                d.push((c.mv, row.id, own_quality));
            }
        }
    }
    let own_back = |own: Option<i32>| match own {
        Some(o) => Backed { value: Some(o), mv: Move::NONE, plies: 0, quality: own_quality },
        None => Backed::NOTHING,
    };
    // BKD-3.3: the certificate holds against a floor.
    let floors: Vec<usize> = (0..children.len())
        .filter(|&i| {
            let c = &children[i];
            c.value.is_some() && !c.cycles && beats_certificate(c.floor, c.value.unwrap(), c.mv, show, stm)
        })
        .collect();
    let mut local: Vec<ChildValue>;
    let kids: &[ChildValue] = if floors.is_empty() {
        children
    } else {
        if let Some(d) = discrepancies.as_deref_mut() {
            let rung = own_quality.min(REQUEST_FIRST_RUNG);
            d.extend(floors.iter().map(|&i| (children[i].mv, row.id, rung)));
        }
        local = children.to_vec();
        for &i in &floors {
            local[i] = ChildValue::uninformed(local[i].mv, local[i].id);
        }
        if !local.iter().any(|c| c.value.is_some()) {
            return own_back(own);
        }
        local.as_mut_slice()
    };
    let informed: Vec<usize> = (0..kids.len()).filter(|&i| kids[i].value.is_some()).collect();
    let partial = coverage_is_partial(core.expanded(), kids);
    let bounded = show.bound.is_some() && (informed.len() < kids.len() || partial);
    let mut best = best_child(kids, &informed, stm, core.best_move);
    let complete = bounded || !partial;
    if kids[best].cycles {
        if let Some(p) = cycle_picks.as_deref_mut() {
            p.push((kids[best].mv, row.id, own_quality));
        }
        if !complete {
            return own_back(own);
        }
    }
    if let Some(o) = own {
        let b = &kids[best];
        if b.quality == 0 && (bounded || !complete) && better_for_mover(b.value.unwrap(), o, stm) {
            if let Some(d) = discrepancies.as_deref_mut() {
                d.push((b.mv, row.id, own_quality));
            }
            let vetoed: Vec<usize> =
                informed.iter().copied().filter(|&i| kids[i].quality == 0 && better_for_mover(kids[i].value.unwrap(), o, stm)).collect();
            let rest: Vec<usize> = if vetoed.iter().any(|&i| kids[i].cycles || kids[i].mv == core.best_move) {
                informed.iter().copied().filter(|&i| kids[i].quality > 0 && better_for_mover(kids[i].value.unwrap(), o, stm)).collect()
            } else {
                informed.iter().copied().filter(|i| !vetoed.contains(i)).collect()
            };
            if rest.is_empty() {
                return own_back(own);
            }
            best = best_child(kids, &rest, stm, core.best_move);
            if kids[best].cycles
                && let Some(p) = cycle_picks
            {
                p.push((kids[best].mv, row.id, own_quality));
            }
        }
    }
    let b = kids[best];
    let bv = b.value.unwrap();
    if !complete {
        if let Some(o) = own {
            if !better_for_mover(bv, o, stm) {
                return own_back(own);
            }
            if (b.quality as u128) * BACKED_QUALITY_TOLERANCE_DEN < own_quality as u128
                && let Some(d) = discrepancies
            {
                d.push((b.mv, row.id, own_quality));
            }
        } else if if stm { bv <= -MATE_BAND } else { bv >= MATE_BAND } {
            return Backed::NOTHING;
        }
    } else if let Some(o) = own
        && !b.cycles
        && better_for_mover(bv, o, stm)
        && (b.quality as u128) * BACKED_QUALITY_TOLERANCE_DEN < own_quality as u128
        && crate::config::complete_discrepancies()
        && let Some(d) = discrepancies
        && !d.iter().any(|&(m, p, _)| m == b.mv && p == row.id)
    {
        // BKD-5.6 (v2, MoKy / jean 20-Dec-2026): the same question in a
        // complete branch, only bought; the value below is unchanged.
        d.push((b.mv, row.id, own_quality));
    }
    let mut quality = b.quality;
    if (!complete || bounded) && quality >= PROVEN_QUALITY {
        quality = row.nodes_invested;
    }
    Backed { value: Some(leftover_capped(bv, bounded, stm, show)), mv: b.mv, plies: 1 + b.plies, quality }
}

/// BKD-4.4 math_god's leftover-replies rule (poll 16-Dec-2026): with Black
/// to move and coverage only vouched for by the showcase bound (`bounded`),
/// the replies nobody informed count at that bound, the worst line the
/// position's own multipv search showed.  So the value is at most the bound
/// (White's point of view) until every reply is informed.  The move stays the
/// best informed reply: the line, the arrow and the selector's spine follow
/// it as before, only the number is held.  White to move is untouched: one
/// good move is enough there.
#[inline]
pub fn leftover_capped(value: i32, bounded: bool, stm_white: bool, show: &Showcase) -> i32 {
    match show.bound {
        Some(cap) if bounded && !stm_white && value > cap && crate::config::leftover_cap() => cap,
        _ => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cv(m: &str, value: Option<i32>, quality: u64) -> ChildValue {
        let mut c = ChildValue::uninformed(Move::parse(m).unwrap(), PosId(0));
        c.value = value;
        c.quality = quality;
        c
    }

    #[test]
    fn showcase_bound_and_lines() {
        // test_backprop_floor.py::FloorTests::test_the_bound_is_the_last_line_and_not_the_own_number (pure half)
        let a =
            json!([{"move": "e2e4", "eval_cp": 50}, {"move": "d2d4", "eval_cp": 20}, {"move": "c2c4", "eval_cp": -10, "prior_pass": true}]);
        let s = showcase_of(Some(&a));
        assert_eq!(s.bound, Some(20));
        assert_eq!(s.lines, vec![Move::parse("e2e4").unwrap(), Move::parse("d2d4").unwrap()]);
        // ::test_without_two_lines_there_is_no_certificate_to_hold
        let one = json!([{"move": "e2e4", "eval_cp": 50}]);
        assert_eq!(showcase_of(Some(&one)), Showcase::default());
        // a mate line without eval_cp bounds nothing; a float is not an int.
        let mate = json!([{"move": "e2e4", "eval_cp": 50}, {"move": "d2d4", "mate": 3}]);
        assert_eq!(showcase_of(Some(&mate)), Showcase::default());
        let float = json!([{"move": "e2e4", "eval_cp": 50}, {"move": "d2d4", "eval_cp": 2.5}]);
        assert_eq!(showcase_of(Some(&float)).bound, None);
        // the first move of the pv when `move` is missing.
        let pv = json!([{"pv": ["g1f3", "d7d5"], "eval_cp": 50}, {"move": "", "pv": ["b1c3"], "eval_cp": 1}]);
        assert_eq!(showcase_of(Some(&pv)).lines, vec![Move::parse("g1f3").unwrap(), Move::parse("b1c3").unwrap()]);
        assert_eq!(showcase_of(None), Showcase::default());
    }

    #[test]
    fn coverage() {
        let a = cv("a2a3", Some(1), 1);
        let n = cv("a2a4", None, 0);
        assert!(coverage_is_partial(true, &[n]));
        assert!(coverage_is_partial(false, &[a]));
        assert!(coverage_is_partial(true, &[a, n]));
        assert!(!coverage_is_partial(true, &[a]));
    }

    #[test]
    fn proof_rank_and_defence() {
        let mut win = cv("a2a3", Some(10_000), PROVEN_QUALITY);
        win.exact = true;
        win.mate_in = Some(3);
        assert_eq!(proof_rank(&win, true), (1, -3));
        assert_eq!(proof_rank(&win, false), (-1, 3));
        win.mate_in = None;
        assert_eq!(proof_rank(&win, true), (1, NEG_INF));
        let mut draw = cv("a2a3", Some(0), PROVEN_QUALITY);
        draw.exact = true;
        assert_eq!(proof_rank(&draw, true), (0, 0));
        assert_eq!(defence_moves(&draw, true), None);
        let mut loss = cv("a2a3", Some(-10_000), PROVEN_QUALITY);
        loss.exact = true;
        loss.mate_in = Some(13);
        assert_eq!(defence_moves(&loss, true), Some(7));
        loss.exact = false;
        assert_eq!(defence_moves(&loss, true), Some(POS_INF));
        let engine = cv("a2a3", Some(-9_995), 1);
        assert_eq!(defence_moves(&engine, true), Some(5));
        assert_eq!(defence_moves(&cv("a2a3", Some(-9_400), 1), true), None);
        assert_eq!(defence_moves(&cv("a2a3", Some(9_995), 1), true), None);
    }
}
