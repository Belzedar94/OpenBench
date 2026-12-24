//! VIEW-2.1 `views._child_moves`: the move table of a position, from its
//! side to move, in one order (by value), with what the API and the
//! explorer say of each row.

use crate::json::Json;
use crate::lines::{LineBudget, line_moves};
use crate::source::{Pos, ViewSource, to_mover};
use av2_model::{Closure, Edge, GraphRead, Move, PosId, Proof, Status};
use av2_rules::backed::{refuses_floor, replies_searched, showcase_from_graph};
use std::collections::BTreeMap;

/// The returning line of a `returns` row (`views._returning_lines`, the
/// part the API shows).
#[derive(Clone, Debug, PartialEq)]
pub struct ReturningRow {
    /// The positions of the path, one per move of `ucis`.
    pub ids: Vec<PosId>,
    pub ucis: Vec<String>,
    /// `(index, uci, value from White's side)`.
    pub exit: Option<(usize, String, Option<i32>)>,
}

/// One row of the table.
#[derive(Clone, Debug, PartialEq)]
pub struct MoveRow {
    pub uci: String,
    pub mv: Move,
    pub id: PosId,
    pub key: String,
    pub status: Status,
    pub closure: Closure,
    /// `trust_of` the child (`api/query`'s `trust` of its own page).
    pub trust: &'static str,
    /// From this position's side to move.
    pub score: Option<i32>,
    pub rank: f64,
    /// 4 proven win, 3 engine knowledge, 2 walked (or a line value), 1
    /// unanalysed, 0 proven loss.
    pub tier: u8,
    pub mate: Option<i64>,
    pub point: Option<i32>,
    pub backed_plies: i64,
    pub node_backed_plies: Option<i64>,
    pub visits: i64,
    pub searched_nodes: Option<u64>,
    pub floor: bool,
    pub borrowed: bool,
    pub foreign: bool,
    pub walked: bool,
    pub repetition: bool,
    pub returns: bool,
    /// The value on the line, from the side to move (0 on a repetition).
    pub line_value: Option<i32>,
    /// A move worth 0 because the visitor's route repeats: what it is worth
    /// by another line, when that is another number (math_god, 24-Dec-2026).
    /// Not on a `returns` row: that loop is there on every line.
    pub off_line: Option<i32>,
    pub returning: Option<ReturningRow>,
    /// The child's own search nodes (`nodes_invested`).
    pub nodes_invested: u64,
    /// `not _walked_value(child)`: an own search, or search weight in its
    /// backing (what the header's summary counts as searched).
    pub searched: bool,
    /// `ingest.is_unexplored(child)`: open, no own search, no backing weight.
    pub unexplored: bool,
}

/// `_walked_value`: nothing has searched here (no own search, no weight in
/// the backing).
pub fn walked_value(p: &Pos) -> bool {
    p.ext.nodes_invested == 0 && p.ext.backed_nodes == 0
}

/// The stored engine lines of a position (`last_analysis`), if any.
pub fn last_analysis(g: &dyn GraphRead, p: &Pos) -> Option<Json> {
    if p.ext.analysis.is_none() {
        return None;
    }
    let bytes = g.blob(p.ext.analysis)?;
    crate::json::parse(std::str::from_utf8(&bytes).ok()?).ok()
}

/// The stored pass summaries (`analysis_passes`), if any.
pub fn analysis_passes(g: &dyn GraphRead, p: &Pos) -> Option<Json> {
    if p.ext.passes.is_none() {
        return None;
    }
    let bytes = g.blob(p.ext.passes)?;
    crate::json::parse(std::str::from_utf8(&bytes).ok()?).ok()
}

/// The stored `won_line` text.
pub fn won_line_text(g: &dyn GraphRead, p: &Pos) -> Option<String> {
    if p.ext.won_line.is_none() {
        return None;
    }
    g.blob(p.ext.won_line).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `_own_line_values`: `{uci: values}` the position's own engine lines give
/// each move, White's side, current and earlier wider pass alike.
pub fn own_line_values(analysis: Option<&Json>) -> BTreeMap<String, Vec<f64>> {
    let mut values: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let Some(lines) = analysis.and_then(Json::as_array) else { return values };
    for line in lines.iter().filter(|l| l.is_object()) {
        let mv = line
            .get("move")
            .filter(|m| m.truthy())
            .cloned()
            .or_else(|| line.get("pv").and_then(Json::as_array).and_then(|pv| pv.first()).cloned());
        let Some(Json::Str(uci)) = mv.filter(|m| m.truthy()) else { continue };
        let value = match line.get("eval_cp") {
            Some(Json::Int(i)) => *i as f64,
            Some(Json::Float(f)) => *f,
            Some(Json::Num(t)) => match t.parse::<f64>() {
                Ok(f) => f,
                Err(_) => continue,
            },
            Some(Json::Bool(b)) => *b as i64 as f64,
            _ => continue,
        };
        values.entry(uci).or_default().push(value);
    }
    values
}

/// `_header_move`: the move the header's number comes from.
pub fn header_move(p: &Pos) -> Option<Move> {
    if p.core.status() != Status::Unknown || p.core.backed().is_none() {
        return None;
    }
    if !p.core.backed_move.is_none() {
        return Some(p.core.backed_move);
    }
    if p.core.backed() == p.core.eval() && !p.core.best_move.is_none() {
        return Some(p.core.best_move);
    }
    None
}

/// `_first_among_equals`: the move that leads rows of equal rank.
pub fn first_among_equals(rows: &[MoveRow], p: &Pos) -> Option<Move> {
    if let Some(h) = header_move(p)
        && rows.iter().any(|r| r.mv == h && !r.floor)
    {
        return Some(h);
    }
    (!p.core.best_move.is_none()).then_some(p.core.best_move)
}

/// VIEW-2.2 `_arrow_move` (the API's `best_move`).
pub fn arrow_move(rows: &[MoveRow], p: &Pos) -> Option<String> {
    arrow_move_with(rows, p, &[])
}

/// `_arrow_move(moves, pos)` on a page whose rows carry `blocked`: with no
/// row carrying a number, a blocked `best_move` keeps the arrow quiet.
pub fn arrow_move_with(rows: &[MoveRow], p: &Pos, blocked: &[&str]) -> Option<String> {
    // rhaxier, 9-Dec: in an open position a proven loss is never the move to
    // play.  A move is still unproven, linked or not, so a known loss as the
    // arrow sent a bot into a mate in one.  A lost position still points at
    // its longest defence.
    let open = p.core.status() == Status::Unknown;
    let losing = |r: &MoveRow| open && r.tier == 0;
    let header = header_move(p);
    for r in rows {
        if r.line_value.is_some() {
            break; // the line, not the header, decides from here
        }
        if Some(r.mv) == header && !r.floor && !losing(r) {
            return Some(r.uci.clone());
        }
    }
    for r in rows {
        if r.floor {
            continue;
        }
        if (r.score.is_some() || r.mate.is_some()) && !losing(r) {
            return Some(r.uci.clone());
        }
        break;
    }
    let best = (!p.core.best_move.is_none()).then(|| p.core.best_move.to_uci())?;
    let lost = rows.iter().any(|r| r.uci == best && losing(r));
    (!blocked.contains(&best.as_str()) && !lost).then_some(best)
}

/// Whether a reply from `child` lands on a position of the route (the
/// current position included): the opponent can repeat one ply deeper.
fn opponent_can_repeat(g: &dyn GraphRead, child: PosId, route: &[PosId]) -> bool {
    let mut replies: Vec<Edge> = Vec::new();
    g.children(child, &mut replies);
    replies.iter().any(|r| route.contains(&r.child))
}

/// `_child_moves(pos, route_keys)`: the rows, sorted.  `route` is the line
/// the visitor came by, the position included (empty for the API).
pub fn child_moves(src: &dyn ViewSource, p: &Pos, route: &[PosId], budget: &mut LineBudget) -> Vec<MoveRow> {
    let g = src.graph();
    let white = p.white_to_move();
    let (win, loss) = if white { (Status::WhiteWin, Status::BlackWin) } else { (Status::BlackWin, Status::WhiteWin) };
    let open = p.core.status() == Status::Unknown;
    let on_route: &[PosId] = if open { route } else { &[] };
    // `_repetition_moves`: a proven position never reads its children.
    let (on_line, detail) = if open {
        let line: Vec<PosId> = route.iter().copied().filter(|&k| k != p.id).collect();
        line_moves(g, p.id, &line, budget)
    } else {
        Default::default()
    };
    let mut edges: Vec<Edge> = Vec::new();
    g.children(p.id, &mut edges);
    let analysis = last_analysis(g, p);
    let own_values = own_line_values(analysis.as_ref());
    let show = showcase_from_graph(g, p.id);
    let mut rows = Vec::with_capacity(edges.len());
    for e in &edges {
        let c = Pos::load_edge(g, p.id, e);
        let uci = e.mv.to_uci();
        let point = c.eval().map(|v| to_mover(v, white));
        let mut backed_plies: i64 = 0;
        let mut walked = false;
        let status = c.core.status();
        let (mut score, mut rank, mut tier): (Option<i32>, f64, u8);
        if status == win {
            (score, rank, tier) = (Some(10_000), 10_001.0, 4);
        } else if status == loss {
            (score, rank, tier) = (Some(-10_000), -10_001.0, 0);
        } else if status == Status::Draw {
            (score, rank, tier) = (Some(0), 0.0, 3);
        } else if c.backed().is_some() || c.eval().is_some() {
            let known = to_mover(c.best_known_eval().unwrap(), white);
            score = Some(known);
            rank = (known as f64).clamp(-9_999.0, 9_999.0);
            if c.backed().is_some() && c.backed() != c.eval() {
                backed_plies = c.core.backed_plies as i64;
            }
            walked = walked_value(&c);
            tier = if walked { 2 } else { 3 };
        } else {
            (score, rank, tier) = (None, -9_999.5, 1);
        }
        let seen = on_line.get(&e.mv).copied();
        let repetition = on_route.contains(&c.id) || seen.is_some_and(|s| s.repeats);
        let returns = !repetition && seen.is_some();
        let mut line_value = None;
        let mut off_line = None;
        if repetition {
            off_line = score.filter(|_| on_route.contains(&c.id));
            (score, rank, tier) = (Some(0), 0.0, 2);
            backed_plies = 0;
            walked = false;
            line_value = Some(0);
        } else if returns {
            let v = to_mover(seen.unwrap().value.unwrap_or(0), white);
            score = Some(v);
            rank = (v as f64).clamp(-9_999.0, 9_999.0);
            backed_plies = 0;
            walked = false;
            line_value = Some(v);
        } else if !on_route.is_empty()
            && status == Status::Unknown
            && score.is_some_and(|s| s > 0)
            && opponent_can_repeat(g, c.id, on_route)
        {
            // jean, 2-Dec-2026: the line walk follows stored best moves, so
            // a reply that steps back onto the route was missed when it is
            // not the child's stored best.  The opponent can take that
            // repetition, so the move is worth at most 0 to the mover.
            off_line = score;
            (score, rank, tier) = (Some(0), 0.0, 2);
            backed_plies = 0;
            walked = false;
            line_value = Some(0);
        }
        let floor = line_value.is_none() && refuses_floor(&p.core, &show, &c.core, &c.ext, e.mv) && !replies_searched(g, c.id);
        let foreign = walked
            && backed_plies == 0
            && !floor
            && !c.best_known_eval().is_some_and(|v| own_values.get(&uci).is_some_and(|vs| vs.contains(&(v as f64))));
        let borrowed = foreign && !own_values.is_empty();
        let mut mate = None;
        if (status == win || status == loss) && !repetition {
            let plies = if let Some(m) = c.core.mate() {
                Some(1 + m as i64)
            } else if c.core.closure() == Closure::Terminal {
                Some(1)
            } else if c.core.closure() == Closure::MatePv && c.core.proof() != Proof::TbLine {
                won_line_text(g, &c).filter(|t| !t.is_empty()).map(|t| 1 + t.split_whitespace().count() as i64)
            } else {
                None
            };
            if let Some(plies) = plies {
                let n = (plies + 1).div_euclid(2);
                mate = Some(if status == win { n } else { -n });
                let step = if status == win { 999 - n.min(999) } else { n.min(999) };
                rank += step as f64 * 1e-3;
            } else {
                // A proven result with no mate distance (a tablebase line,
                // or anything standing on one: WDL tables give no count)
                // sorts as the weakest mate of its winner (owner, 1-Dec,
                // seaside_cliff): a win just after the longest known mate,
                // a loss just before it, both still beyond every engine eval.
                rank += if status == win { -0.0005 } else { 999.5e-3 };
            }
        }
        let returning = if returns {
            detail.get(&e.mv).and_then(|d| {
                if !d.path.iter().all(|(k, _)| g.fen(*k).is_some()) {
                    return None;
                }
                Some(ReturningRow {
                    ids: d.path.iter().map(|(k, _)| *k).collect(),
                    ucis: d.path.iter().map(|(_, m)| m.to_uci()).collect(),
                    exit: d.exit.map(|(i, m, v)| (i, m.to_uci(), v)),
                })
            })
        } else {
            None
        };
        rows.push(MoveRow {
            uci,
            mv: e.mv,
            id: c.id,
            key: c.key.clone(),
            status,
            closure: c.core.closure(),
            trust: crate::query::trust_of(&c.core),
            score,
            rank,
            tier,
            mate,
            point,
            backed_plies,
            node_backed_plies: c.backed().map(|_| c.core.backed_plies as i64),
            visits: c.ext.visits as i64,
            searched_nodes: src.searched_budget(c.id),
            floor,
            borrowed,
            foreign,
            walked,
            repetition,
            returns,
            line_value,
            off_line: off_line.filter(|&s| s != 0 && status == Status::Unknown),
            returning,
            nodes_invested: c.ext.nodes_invested,
            searched: !walked_value(&c),
            unexplored: status == Status::Unknown && walked_value(&c),
        });
    }
    let first = first_among_equals(&rows, p);
    rows.sort_by(|a, b| {
        b.rank
            .partial_cmp(&a.rank)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.floor.cmp(&b.floor))
            .then((Some(a.mv) != first).cmp(&(Some(b.mv) != first)))
            .then(a.uci.cmp(&b.uci))
    });
    rows
}
