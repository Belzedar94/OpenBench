//! The bodies of the public read API (`docs/api-contract.md`, section 3):
//! `api/query` (`_query_block`), `api/principal-variations`
//! (`_principal_variations`) and `api/backed-source` (`api_backed_source`).

use crate::json::Json;
use crate::lines::LineBudget;
use crate::moves::{MoveRow, analysis_passes, arrow_move, child_moves, last_analysis};
use crate::source::{Pos, ViewSource, to_mover};
use av2_model::{Closure, Edge, GraphRead, Move, PosId, Status};

/// `views.PV_API_MAX_LINES`, `PV_API_MAX_PLIES`.
pub const PV_API_MAX_LINES: usize = 5;
pub const PV_API_MAX_PLIES: usize = 5;
/// `views.BACKED_SPINE_MAX_PLIES` (= `ingest.BACKED_ECHO_PLIES`).
pub const BACKED_SPINE_MAX_PLIES: usize = av2_rules::config::BACKED_ECHO_PLIES as usize;

fn opt_v1_closure(c: Closure) -> Json {
    if c == Closure::None { Json::Null } else { Json::str(c.v1()) }
}

/// `_trust_for`.
pub fn trust(p: &Pos) -> &'static str {
    trust_of(&p.core)
}

/// `_trust_for` over a record: what `api/query` serves as `trust` and the
/// explorer prints after a MINIMAX closure.
pub fn trust_of(core: &av2_model::Core) -> &'static str {
    match core.closure() {
        Closure::Terminal | Closure::Tb | Closure::Solve => "VERIFIED",
        c => {
            let proof = core.proof().v1();
            if !proof.is_empty() {
                proof
            } else if matches!(c, Closure::MatePv | Closure::Minimax) {
                "UNCLASSIFIED"
            } else {
                "UNPROVEN"
            }
        }
    }
}

/// `ingest._INFO_RE` over a raw `info` line: `depth seldepth nodes nps time
/// hashfull` as `\b(name) (\d+)\b`, first occurrence keeps its place, the
/// last one its value (a dict comprehension).
pub fn info_fields(raw: &str) -> Vec<(String, Json)> {
    const NAMES: [&str; 6] = ["depth", "seldepth", "nodes", "nps", "time", "hashfull"];
    let b = raw.as_bytes();
    let word = |i: usize| i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_');
    let mut out: Vec<(String, Json)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if word(i) && (i == 0 || !word(i - 1)) {
            let mut matched = None;
            for name in NAMES {
                let n = name.len();
                if b[i..].starts_with(name.as_bytes()) && b.get(i + n) == Some(&b' ') {
                    let start = i + n + 1;
                    let mut end = start;
                    while end < b.len() && b[end].is_ascii_digit() {
                        end += 1;
                    }
                    // `\d+\b`: at least one digit, then not a word character.
                    if end > start && !word(end) {
                        matched = Some((name, start, end));
                        break;
                    }
                }
            }
            if let Some((name, start, end)) = matched {
                let text = &raw[start..end];
                let v = match text.parse::<i64>() {
                    Ok(v) => Json::Int(v),
                    Err(_) => Json::Num(text.trim_start_matches('0').to_string()),
                };
                match out.iter_mut().find(|(k, _)| k == name) {
                    Some(slot) => slot.1 = v,
                    None => out.push((name.to_string(), v)),
                }
                // The regex resumes after the digits.
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `_analysis_line`.
fn analysis_line(line: &Json, white: bool) -> Json {
    let flip = |v: Option<&Json>| match v {
        None => Json::Null,
        Some(Json::Null) => Json::Null,
        Some(v) if white => v.clone(),
        Some(v) => v.negated(),
    };
    let mut row = vec![
        ("move".to_string(), line.get("move").cloned().unwrap_or(Json::Null)),
        ("cp".to_string(), flip(line.get("eval_cp"))),
        ("mate".to_string(), flip(line.get("mate"))),
        ("pv".to_string(), line.get("pv").filter(|v| v.truthy()).cloned().unwrap_or(Json::Arr(vec![]))),
        ("pv_truncated".to_string(), Json::Bool(line.get("pv_truncated").is_some_and(Json::truthy))),
    ];
    if let Some(Json::Str(raw)) = line.get("raw")
        && !raw.is_empty()
    {
        row.push(("raw".to_string(), Json::str(raw.clone())));
        row.extend(info_fields(raw));
    }
    Json::Obj(row)
}

/// `_analysis_block`: the engine's own lines, or `null`.
pub fn analysis_block(src: &dyn ViewSource, p: &Pos) -> Json {
    let g = src.graph();
    let stored: Vec<Json> = last_analysis(g, p)
        .and_then(|a| if let Json::Arr(items) = a { Some(items) } else { None })
        .unwrap_or_default()
        .into_iter()
        .filter(Json::is_object)
        .collect();
    let passes: Vec<Json> = analysis_passes(g, p)
        .and_then(|a| if let Json::Arr(items) = a { Some(items) } else { None })
        .unwrap_or_default()
        .into_iter()
        .filter(Json::is_object)
        .collect();
    if stored.is_empty() && passes.is_empty() {
        return Json::Null;
    }
    let white = p.white_to_move();
    let prior = |l: &Json| l.get("prior_pass").is_some_and(Json::truthy);
    let current: Vec<&Json> = stored.iter().filter(|l| !prior(l)).collect();
    let previous: Vec<&Json> = stored.iter().filter(|l| prior(l)).collect();
    // Lines stored before the budget tag existed carry no `_budget`: fall back
    // to the deepest COMPLETED task's budget, what `only_if_missing` checks.
    let budget = current
        .first()
        .and_then(|l| l.get("_budget"))
        .and_then(Json::as_int)
        .filter(|&b| b > 0)
        .or_else(|| src.searched_budget(p.id).map(|n| n as i64));
    let visits = p.ext.visits as i64;
    let complete = passes.len() as i64 >= visits;
    Json::Obj(vec![
        ("lines".into(), Json::Arr(current.iter().map(|l| analysis_line(l, white)).collect())),
        ("previous".into(), Json::Arr(previous.iter().map(|l| analysis_line(l, white)).collect())),
        ("budget_nodes".into(), Json::opt_int(budget)),
        ("passes".into(), Json::Arr(passes)),
        ("passes_complete".into(), Json::Bool(complete)),
        ("visits".into(), Json::Int(visits)),
        ("nodes".into(), Json::Int(p.ext.nodes_invested as i64)),
        ("seconds".into(), Json::Float(p.ext.time_invested)),
    ])
}
/// The API's view of one move row.
fn api_move(src: &dyn ViewSource, parent: PosId, r: &MoveRow, white: bool) -> Json {
    let returns_line = match &r.returning {
        Some(ret) => Json::Arr(ret.ucis.iter().map(|u| Json::str(u.clone())).collect()),
        None => Json::Null,
    };
    let returns_exit = match r.returning.as_ref().and_then(|ret| ret.exit.as_ref()) {
        Some((index, uci, value)) => Json::Obj(vec![
            ("index".into(), Json::Int(*index as i64)),
            ("uci".into(), Json::str(uci.clone())),
            ("score".into(), Json::opt_int(value.map(|v| to_mover(v, white) as i64))),
        ]),
        None => Json::Null,
    };
    let mut row = vec![
        ("uci".into(), Json::str(r.uci.clone())),
        ("status".into(), Json::str(r.status.v1())),
        ("closure".into(), opt_v1_closure(r.closure)),
        ("score".into(), Json::opt_int(r.score.map(i64::from))),
        ("point".into(), Json::opt_int(r.point.map(i64::from))),
        ("mate".into(), Json::opt_int(r.mate)),
        ("backed_plies".into(), Json::Int(r.backed_plies)),
        ("node_backed_plies".into(), Json::opt_int(r.node_backed_plies)),
        ("visits".into(), Json::Int(r.visits)),
        ("searched_nodes".into(), Json::opt_int(r.searched_nodes.map(|n| n as i64))),
        ("floor".into(), Json::Bool(r.floor)),
        ("borrowed".into(), Json::Bool(r.borrowed)),
        ("repetition".into(), Json::Bool(r.repetition)),
        ("returns".into(), Json::Bool(r.returns)),
        ("returns_line".into(), returns_line),
        ("returns_exit".into(), returns_exit),
    ];
    if src.serves_entropy() {
        // jean / bmanbj, 3-Dec: a value from an eval rather than combined
        // from the child's moves is flagged (it counts like any other).
        let (h, estimate) = src.shown_move_entropy(parent, r.mv, r.id);
        row.push(("entropy_bits".into(), entropy_bits(h)));
        row.push(("entropy_estimate".into(), Json::Bool(estimate && h.is_some_and(f64::is_finite))));
    }
    Json::Obj(row)
}

/// Display-only proof entropy of `id` in bits (`ViewSource::proof_entropy`),
/// `null` at +inf or without a campaign.  A prototype for crawlers choosing
/// between branches; it changes no closure, value, priority or selection.
fn entropy_bits(h: Option<f64>) -> Json {
    match h.filter(|h| h.is_finite()) {
        Some(h) => Json::Float(h),
        None => Json::Null,
    }
}

fn score_of(p: &Pos) -> Json {
    Json::opt_int(p.best_known_eval().map(|v| to_mover(v, p.white_to_move()) as i64))
}

fn point_of(p: &Pos) -> Json {
    Json::opt_int(p.eval().map(|v| to_mover(v, p.white_to_move()) as i64))
}

/// `_query_block(pos)`.
pub fn query_block(src: &dyn ViewSource, p: &Pos, budget: &mut LineBudget) -> Json {
    let white = p.white_to_move();
    let rows = child_moves(src, p, budget);
    let best = if p.core.closure() == Closure::Terminal { None } else { arrow_move(&rows, p) };
    let mut block = vec![
        ("fen".into(), Json::str(p.fen.clone())),
        ("key".into(), Json::str(p.key.clone())),
        ("status".into(), Json::str(p.core.status().v1())),
        ("closure".into(), opt_v1_closure(p.core.closure())),
        ("score".into(), score_of(p)),
        ("point".into(), point_of(p)),
        ("backed_plies".into(), Json::Int(p.core.backed_plies as i64)),
        ("best_move".into(), Json::opt_str(best.as_deref())),
        ("tier".into(), Json::str("PRACTICAL")),
        ("trust".into(), Json::str(trust(p))),
        ("history_scope".into(), Json::str("COUNTERS_AND_REPETITION_IGNORED")),
        ("visits".into(), Json::Int(p.ext.visits as i64)),
        ("nodes".into(), Json::Int(p.ext.nodes_invested as i64)),
        ("moves".into(), Json::Arr(rows.iter().map(|r| api_move(src, p.id, r, white)).collect())),
        ("analysis".into(), analysis_block(src, p)),
    ];
    if src.serves_entropy() {
        // After `nodes`, before `moves`.
        let (h, estimate) = src.shown_proof_entropy(p.id);
        block.insert(13, ("entropy_bits".into(), entropy_bits(h)));
        block.insert(14, ("entropy_estimate".into(), Json::Bool(estimate && h.is_some_and(f64::is_finite))));
    }
    Json::Obj(block)
}

/// `api_query`'s body: the block, plus the opening when asked (`opening=1`).
pub fn query(src: &dyn ViewSource, id: PosId, opening: bool) -> Json {
    let p = Pos::load(src.graph(), id);
    let mut budget = LineBudget::per_table();
    let block = query_block(src, &p, &mut budget);
    if !opening {
        return block;
    }
    let Json::Obj(mut pairs) = block else { unreachable!() };
    let reading = src.opening(id);
    pairs.push(("opening".into(), Json::opt_str(reading.as_ref().map(|r| r.0.as_str()).filter(|s| !s.is_empty()))));
    pairs.push(("opening_named_by".into(), Json::opt_str(reading.as_ref().filter(|r| !r.0.is_empty()).and_then(|r| r.1.as_deref()))));
    Json::Obj(pairs)
}

/// The child of `parent` through `mv`, if the tree has that edge.
fn step(g: &dyn GraphRead, parent: PosId, mv: &str, buf: &mut Vec<Edge>) -> Option<PosId> {
    let mv = Move::parse(mv).ok()?;
    buf.clear();
    g.children(parent, buf);
    buf.iter().find(|e| e.mv == mv).map(|e| e.child)
}

/// `_bounded_int(raw, default, top)`: Python's `int(raw)` clamped to
/// `[1, top]`, `default` when unreadable.
pub fn bounded_int(raw: Option<&str>, default: usize, top: usize) -> usize {
    let Some(raw) = raw else { return default };
    let t = raw.trim().replace('_', "");
    match t.parse::<i128>() {
        Ok(v) => v.clamp(1, top as i128) as usize,
        Err(_) => default,
    }
}

/// `_principal_variations(root, line_count, ply_count)`.
pub fn principal_variations(src: &dyn ViewSource, root: PosId, line_count: usize, ply_count: usize) -> Json {
    let g = src.graph();
    let mut budget = LineBudget::default();
    let rp = Pos::load(g, root);
    let block = query_block(src, &rp, &mut budget);
    let firsts: Vec<String> = block
        .get("moves")
        .and_then(Json::as_array)
        .unwrap_or(&[])
        .iter()
        .take(line_count)
        .filter_map(|m| m.get("uci").and_then(Json::as_str).map(str::to_string))
        .collect();
    let mut lines: Vec<(String, Json)> = Vec::new();
    let mut positions: Vec<(String, Json)> = Vec::new();
    let mut known: std::collections::HashMap<PosId, (Json, Option<String>)> = std::collections::HashMap::new();
    let mut buf = Vec::new();
    for first in firsts {
        let mut line = vec![first.clone()];
        let mut current = step(g, root, &first, &mut buf);
        while let Some(id) = current {
            let p = Pos::load(g, id);
            let (record, best) = match known.get(&id) {
                Some(k) => k.clone(),
                None => {
                    let best =
                        if p.core.closure() == Closure::Terminal { None } else { arrow_move(&child_moves(src, &p, &mut budget), &p) };
                    let record = Json::Obj(vec![
                        ("key".into(), Json::str(p.key.clone())),
                        ("status".into(), Json::str(p.core.status().v1())),
                        ("closure".into(), opt_v1_closure(p.core.closure())),
                        ("score".into(), score_of(&p)),
                        ("best_move".into(), Json::opt_str(best.as_deref())),
                    ]);
                    known.insert(id, (record.clone(), best.clone()));
                    (record, best)
                }
            };
            match positions.iter_mut().find(|(f, _)| *f == p.fen) {
                Some(slot) => slot.1 = record,
                None => positions.push((p.fen.clone(), record)),
            }
            let Some(best) = best.filter(|b| !b.is_empty()) else { break };
            if line.len() >= ply_count {
                break;
            }
            line.push(best.clone());
            current = step(g, id, &best, &mut buf);
        }
        let value = Json::Arr(line.into_iter().map(Json::Str).collect());
        match lines.iter_mut().find(|(k, _)| *k == first) {
            Some(slot) => slot.1 = value,
            None => lines.push((first, value)),
        }
    }
    Json::Obj(vec![
        ("position".into(), block),
        ("lines".into(), Json::Obj(lines)),
        ("positions".into(), Json::Obj(positions)),
        ("line_count".into(), Json::Int(line_count as i64)),
        ("ply_count".into(), Json::Int(ply_count as i64)),
    ])
}

/// The answer about a finished request (`api/my-results`): the values of the
/// query block without its moves and lines.
pub fn result_block(src: &dyn ViewSource, id: PosId, budget: &mut LineBudget) -> Vec<(String, Json)> {
    let p = &Pos::load(src.graph(), id);
    let best = if p.core.closure() == Closure::Terminal { None } else { arrow_move(&child_moves(src, p, budget), p) };
    let mut block = compact_record(p);
    block.push(("best_move".into(), Json::opt_str(best.as_deref())));
    block
}

/// `_compact_record`.
fn compact_record(p: &Pos) -> Vec<(String, Json)> {
    vec![
        ("fen".into(), Json::str(p.fen.clone())),
        ("key".into(), Json::str(p.key.clone())),
        ("status".into(), Json::str(p.core.status().v1())),
        ("closure".into(), opt_v1_closure(p.core.closure())),
        ("score".into(), score_of(p)),
        ("point".into(), point_of(p)),
        ("visits".into(), Json::Int(p.ext.visits as i64)),
        ("nodes".into(), Json::Int(p.ext.nodes_invested as i64)),
    ]
}

/// `_walk_backed_spine`: `(origin, moves walked, "" | "repetition" |
/// "incomplete")`.
pub fn walk_backed_spine(g: &dyn GraphRead, id: PosId) -> (PosId, Vec<String>, &'static str) {
    let mut node = id;
    let mut walked = Vec::new();
    let mut seen = vec![id];
    let mut buf = Vec::new();
    for _ in 0..BACKED_SPINE_MAX_PLIES {
        let c = g.core(node);
        if c.status() != Status::Unknown || c.backed_move.is_none() || c.backed().is_none() || c.backed() == c.eval() {
            return (node, walked, "");
        }
        buf.clear();
        g.children(node, &mut buf);
        let Some(child) = buf.iter().find(|e| e.mv == c.backed_move).map(|e| e.child) else {
            return (node, walked, "incomplete");
        };
        if seen.contains(&child) {
            return (node, walked, "repetition");
        }
        seen.push(child);
        walked.push(c.backed_move.to_uci());
        node = child;
    }
    (node, walked, "incomplete")
}

/// One position with Black to move on the way down a backed line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlackStop {
    pub id: PosId,
    /// The moves that lead here from where the walk began.
    pub path: Vec<String>,
    /// Its replies in the tree: the move, the child, and whether no engine
    /// has searched it yet (an open position without a search below it).
    pub replies: Vec<(String, PosId, bool)>,
}

/// The positions with Black to move from `id` down its backed line (seaside_cliff,
/// 24-Dec-2026).  The end of the line, whose value is its own search, is
/// not one of them.
pub fn black_stops(g: &dyn GraphRead, id: PosId) -> Vec<BlackStop> {
    let (_, walked, _) = walk_backed_spine(g, id);
    let mut out = Vec::new();
    let mut node = id;
    let mut buf = Vec::new();
    for (i, uci) in walked.iter().enumerate() {
        buf.clear();
        g.children(node, &mut buf);
        if g.core(node).black_to_move() {
            let replies = buf
                .iter()
                .map(|e| {
                    let p = Pos::load(g, e.child);
                    (e.mv.to_uci(), e.child, p.core.status() == Status::Unknown && crate::moves::walked_value(&p))
                })
                .collect();
            out.push(BlackStop { id: node, path: walked[..i].to_vec(), replies });
        }
        let Some(next) = buf.iter().find(|e| e.mv.to_uci() == *uci) else { break };
        node = next.child;
    }
    out
}

/// `api_backed_source`'s body.
pub fn backed_source(src: &dyn ViewSource, id: PosId) -> Json {
    let g = src.graph();
    let (origin, walked, outcome) = walk_backed_spine(g, id);
    let o = Pos::load(g, origin);
    let mut origin_record = compact_record(&o);
    origin_record.push(("analysis".into(), analysis_block(src, &o)));
    let plies = walked.len() as i64;
    Json::Obj(vec![
        ("position".into(), Json::Obj(compact_record(&Pos::load(g, id)))),
        ("origin".into(), Json::Obj(origin_record)),
        ("moves".into(), Json::Arr(walked.into_iter().map(Json::Str).collect())),
        ("plies".into(), Json::Int(plies)),
        ("end".into(), Json::str(if outcome.is_empty() { "origin" } else { outcome })),
    ])
}
