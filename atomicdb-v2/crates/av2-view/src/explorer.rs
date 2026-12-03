//! The explorer's move table and header, as `views.explore` composes them:
//! `_child_moves` + `_with_search_depth` + `_with_pending_marks`, the
//! blocked rows and off-tree moves of the route guard, SAN, `_arrow_move`,
//! `_line_note`, `_moves_summary`, `_node_story` and the header's values.
//!
//! What stays with the page (`av2-web`): URLs and opening anchors, the
//! request ladder and live request, the proven-line jump, provenance, the
//! win/draw/loss bars.  Everything that decides a number, an order or a
//! word about a number is here, so the explorer and `api/query` cannot
//! disagree.

use crate::json::Json;
use crate::lines::LineBudget;
use crate::moves::{MoveRow, arrow_move_with, child_moves, header_move, last_analysis, walked_value};
use crate::san::sans;
use crate::source::{ClaimKind, Pending, Pos, ViewSource, to_mover};
use crate::text;
use av2_model::{Closure, Edge, GraphRead, Move, PosId, Status};
use std::collections::{BTreeMap, HashSet};

/// Where a returning row's line goes out of the loop
/// (`_returning_lines(...)[uci]['exit']`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitWords {
    /// Index in the returning path of the position whose side leaves.
    pub index: usize,
    pub uci: String,
    pub san: String,
    /// `"White"` or `"Black"`: the side that leaves.
    pub side: &'static str,
    /// From the side that leaves, in pawns (`_signed_pawns`).
    pub pawns: String,
    /// White's side, as stored.
    pub value: Option<i32>,
}

/// The words of a returning row (`views._returning_lines`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturningWords {
    pub ucis: Vec<String>,
    pub sans: Vec<String>,
    /// `"…"` when the path starts with Black to move, else `""`.
    pub lead: &'static str,
    /// Cut to its head and tail beyond [`RETURNS_CHIP_MAX_PLIES`].
    pub short_san: String,
    pub short_uci: String,
    pub full_san: String,
    pub plies: usize,
    pub exit: Option<ExitWords>,
}

/// `views.RETURNS_CHIP_MAX_PLIES`.
pub const RETURNS_CHIP_MAX_PLIES: usize = 6;

/// One row of the explorer's table: the API row ([`MoveRow`]) plus what
/// only the page shows.
#[derive(Clone, Debug, PartialEq)]
pub struct ExplorerRow {
    /// The row as `_child_moves` values it (score, rank, tier, mate, floor,
    /// borrowed, repetition, returns, ...): the same struct `api/query` prints.
    pub row: MoveRow,
    pub san: String,
    /// `(pn, dn)` of the active campaign, `None` without a `ProofNode`.
    pub pn: Option<u64>,
    pub dn: Option<u64>,
    /// `pn_h`, `dn_h` (`proof.format_number`), `None` without a `ProofNode`.
    pub pn_h: Option<String>,
    pub dn_h: Option<String>,
    /// Display-only proof entropy of the move's position, in bits
    /// (`ViewSource::proof_entropy`): `None` without a campaign, `+inf`
    /// where no proof is expected.
    pub est_bits: Option<f64>,
    /// Display-only estimate where `est_bits` is `None`
    /// (`ViewSource::move_entropy_estimate`): the leaf rule on the move's own
    /// eval for an unexplored child.  Never combined into this position's
    /// entropy; the cell shows it apart ("~").
    pub est_guess: Option<f64>,
    /// `_line_numbers`: which current engine line of this position the move
    /// heads, 1-based.
    pub line_no: Option<usize>,
    /// The cell's tooltip for a number no search of the move backs
    /// (`_claim_note` or `_FLOOR_NOTE`), `None` elsewhere.
    pub claim: Option<String>,
    /// `_move_css`: `won`, `lost`, `draw`, `hot`, `warm`, `cold`.
    pub css: &'static str,
    /// `backed`: the backed chip shows (`backed_plies != 0`).
    pub backed: bool,
    /// `backed_light`: the chip's value came up a walked line.
    pub backed_light: bool,
    /// `_own_search(point, nodes)`, the backed chip's tooltip.
    pub own_search: String,
    /// `M3`, `-M5`, `None` (`mate_str`).
    pub mate_str: Option<String>,
    /// `searched_h`: `_budget_label` of `row.searched_nodes`.
    pub searched_h: Option<String>,
    /// `_with_pending_marks`.
    pub pending_state: Option<Pending>,
    pub pending: Option<(&'static str, &'static str)>,
    pub in_flight: bool,
    pub claim_kind: Option<ClaimKind>,
    pub claim_mark: Option<(&'static str, &'static str)>,
    /// The move's position is on the visitor's route: no link (`blocked`).
    pub blocked: bool,
    /// The returning line's words (`returning`), on `returns` rows only.
    pub returning: Option<ReturningWords>,
}

/// A legal move with no edge yet (the page's "off the tree" rows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OffTreeMove {
    pub uci: String,
    pub san: String,
    /// `sha256(canonical FEN)` of the position it leads to.
    pub key: String,
    /// It would re-enter the route.
    pub blocked: bool,
}

/// The header's numbers (`views.explore` context).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Header {
    /// `eval_stm`: `best_known_eval` from the side to move; `None` closed.
    pub eval_stm: Option<i32>,
    /// `eval_stm_str`: `"+12cp"`.
    pub eval_stm_str: Option<String>,
    /// `point_stm`: the own eval from the side to move.
    pub point_stm: Option<i32>,
    /// The header quotes a backed value, not the own eval.
    pub eval_backed: bool,
    pub eval_backed_plies: u32,
    /// Nobody searched here (`_walked_value`).
    pub eval_walked: bool,
    pub eval_backed_light: bool,
    /// `_header_move`: the move the number comes from.
    pub header_move: Option<String>,
}

/// Everything of the explorer page that depends on the rules.
#[derive(Clone, Debug)]
pub struct ExplorerTable {
    pub pos: Pos,
    pub header: Header,
    /// In display order.
    pub rows: Vec<ExplorerRow>,
    /// Legal moves without an edge, in move-generator order.
    pub offtree: Vec<OffTreeMove>,
    /// All legal moves (none for a terminal position).
    pub legal: Vec<String>,
    /// Legal moves that do not re-enter the route, with their SAN (the
    /// board's clickable moves, `legal_move_links`).
    pub playable: Vec<(String, String)>,
    /// `_arrow_move`; `None` for a terminal position.
    pub arrow: Option<String>,
    pub best_move_san: Option<String>,
    /// `_line_note`: the rows follow the route and the header does not.
    pub line_note: bool,
    /// `_moves_summary` (with its `Moves here: ` prefix, `""` without rows).
    pub moves_summary: String,
    /// `_node_story`.
    pub node_story: String,
}

/// `_line_numbers(pos)`: `{uci: N}` of the first move of each current line.
pub fn line_numbers(analysis: Option<&Json>) -> BTreeMap<String, usize> {
    let mut numbers = BTreeMap::new();
    for (index, line) in current_lines(analysis).iter().enumerate() {
        if let Some(uci) = line_move(line) {
            numbers.entry(uci).or_insert(index + 1);
        }
    }
    numbers
}

fn current_lines(analysis: Option<&Json>) -> Vec<&Json> {
    analysis
        .and_then(Json::as_array)
        .unwrap_or(&[])
        .iter()
        .filter(|l| l.is_object() && !l.get("prior_pass").is_some_and(Json::truthy))
        .collect()
}

fn line_move(line: &Json) -> Option<String> {
    let mv = line
        .get("move")
        .filter(|m| m.truthy())
        .cloned()
        .or_else(|| line.get("pv").and_then(Json::as_array).and_then(|pv| pv.first()).cloned());
    match mv {
        Some(Json::Str(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// `_line_value(pos, line_no, stm_white)`: what current line `line_no`
/// says of its move, from the side to move; `None` without one or on a mate.
pub fn line_value(analysis: Option<&Json>, line_no: Option<usize>, white: bool) -> Option<i32> {
    let n = line_no.filter(|&n| n > 0)?;
    let current = current_lines(analysis);
    let line = current.get(n - 1)?;
    if line.get("mate").is_some_and(|m| !matches!(m, Json::Null)) {
        return None;
    }
    let v = line.get("eval_cp").and_then(Json::as_int)? as i32;
    Some(to_mover(v, white))
}

/// `_move_css(status, score, win_status)`.
pub fn move_css(status: Status, score: Option<i32>, win: Status) -> &'static str {
    if status == Status::Draw {
        return "draw";
    }
    if status != Status::Unknown {
        return if status == win { "won" } else { "lost" };
    }
    let e = score.unwrap_or(0).unsigned_abs();
    if e >= 500 {
        "hot"
    } else if e >= 200 {
        "warm"
    } else {
        "cold"
    }
}

/// `_returning_lines`, for one row: `None` when a position of the path
/// has no FEN.
pub fn returning_words(g: &dyn GraphRead, ret: &crate::moves::ReturningRow) -> Option<ReturningWords> {
    let fens: Vec<String> = ret.ids.iter().map(|&k| g.fen(k)).collect::<Option<_>>()?;
    let sans_: Vec<String> = fens.iter().zip(&ret.ucis).map(|(f, u)| crate::san::san(f, u, None)).collect();
    let lead = if fens.first().and_then(|f| f.split_whitespace().nth(1)) == Some("b") { "\u{2026}" } else { "" };
    let (short_san, short_uci) = if ret.ucis.len() > RETURNS_CHIP_MAX_PLIES {
        let cut = |v: &[String]| {
            let mut out: Vec<String> = v[..3].to_vec();
            out.push("\u{2026}".into());
            out.extend_from_slice(&v[v.len() - 2..]);
            out.join(" ")
        };
        (cut(&sans_), cut(&ret.ucis))
    } else {
        (sans_.join(" "), ret.ucis.join(" "))
    };
    let exit = ret.exit.as_ref().map(|(index, uci, value)| {
        let fen = &fens[*index];
        let white = fen.split_whitespace().nth(1) == Some("w");
        ExitWords {
            index: *index,
            uci: uci.clone(),
            san: crate::san::san(fen, uci, None),
            side: if white { "White" } else { "Black" },
            pawns: text::signed_pawns(value.map(|v| to_mover(v, white))),
            value: *value,
        }
    });
    Some(ReturningWords {
        full_san: format!("{lead}{}", sans_.join(" ")),
        plies: ret.ucis.len(),
        ucis: ret.ucis.clone(),
        sans: sans_,
        lead,
        short_san,
        short_uci,
        exit,
    })
}

/// `_line_note(moves, arrow, eval_stm, route_keys)`.
pub fn line_note(rows: &[ExplorerRow], arrow: Option<&str>, eval_stm: Option<i32>, has_route: bool) -> bool {
    let (Some(arrow), Some(eval_stm)) = (arrow, eval_stm) else { return false };
    if !has_route || !rows.iter().any(|r| r.row.line_value.is_some()) {
        return false;
    }
    rows.iter().find(|r| r.row.uci == arrow).is_some_and(|b| b.row.score.is_some() && b.row.mate.is_none() && b.row.score != Some(eval_stm))
}

/// `_moves_summary(moves)` (rows already carry `in_flight`).
pub fn moves_summary(rows: &[ExplorerRow]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let searched = rows.iter().filter(|r| r.row.searched).count();
    let walked = rows.iter().filter(|r| r.row.walked).count();
    let queued = rows.iter().filter(|r| r.in_flight).count();
    let mut parts = vec![format!("{searched} searched")];
    if walked > 0 {
        parts.push(format!("{walked} from lines only"));
    }
    if queued > 0 {
        parts.push(format!("{queued} queued"));
    }
    format!("Moves here: {}", parts.join(" \u{b7} "))
}

/// The route as position ids from `root` by `ucis` along the tree's edges
/// (`_route_prefix_keys` of a validated `?play=`): `Err(i)` when the `i`-th
/// move is not an edge.
pub fn route_from(g: &dyn GraphRead, root: PosId, ucis: &[String]) -> Result<Vec<PosId>, usize> {
    let mut keys = vec![root];
    let mut node = root;
    let mut buf: Vec<Edge> = Vec::new();
    for (i, u) in ucis.iter().enumerate() {
        let mv = Move::parse(u).map_err(|_| i)?;
        buf.clear();
        g.children(node, &mut buf);
        node = buf.iter().find(|e| e.mv == mv).map(|e| e.child).ok_or(i)?;
        keys.push(node);
    }
    Ok(keys)
}

/// The explorer's table of `id`.  `route` is the active route's positions
/// from its top, `id` included (`_route_prefix_keys`), or `None` without an
/// active route; `legal` the position's legal moves when the caller already
/// has them (else they are generated, none for a terminal position).
pub fn explorer_table(
    src: &dyn ViewSource,
    id: PosId,
    route: Option<&[PosId]>,
    legal: Option<Vec<String>>,
    budget: &mut LineBudget,
) -> ExplorerTable {
    let g = src.graph();
    let p = Pos::load(g, id);
    let white = p.white_to_move();
    let win = if white { Status::WhiteWin } else { Status::BlackWin };
    let terminal = p.core.closure() == Closure::Terminal;
    let legal: Vec<String> =
        if terminal { Vec::new() } else { legal.unwrap_or_else(|| av2_chess::legal_moves(&p.fen).unwrap_or_default()) };
    let base = child_moves(src, &p, route.unwrap_or(&[]), budget);
    let analysis = last_analysis(g, &p);
    let numbers = line_numbers(analysis.as_ref());
    let blocked_ids: Option<HashSet<PosId>> = route.map(|r| r.iter().copied().collect());

    let mut rows: Vec<ExplorerRow> = Vec::with_capacity(base.len());
    for r in base {
        let pn_dn = src.proof_numbers(r.id);
        let (shown, guessed) = src.shown_move_entropy(id, r.mv, r.id);
        let (est_bits, est_guess) = if guessed { (None, shown) } else { (shown, None) };
        let pending = src.pending(r.id);
        let claim_kind = if r.status == Status::Unknown { src.open_claim(r.id) } else { None };
        let line_no = numbers.get(&r.uci).copied();
        let claim = if r.floor {
            Some(text::FLOOR_NOTE.to_string())
        } else if r.walked && r.backed_plies == 0 {
            Some(text::claim_note(line_no, line_value(analysis.as_ref(), line_no, white), r.score, r.foreign))
        } else {
            None
        };
        let returning = r.returning.as_ref().and_then(|ret| returning_words(g, ret));
        rows.push(ExplorerRow {
            san: String::new(),
            pn: pn_dn.map(|x| x.0),
            dn: pn_dn.map(|x| x.1),
            pn_h: pn_dn.map(|x| text::format_proof_number(Some(x.0))),
            dn_h: pn_dn.map(|x| text::format_proof_number(Some(x.1))),
            est_bits,
            est_guess,
            line_no,
            claim,
            css: move_css(r.status, r.score, win),
            backed: r.backed_plies != 0,
            backed_light: r.walked && r.backed_plies != 0,
            own_search: text::own_search(r.point, r.nodes_invested),
            mate_str: r.mate.map(|m| if m > 0 { format!("M{m}") } else { format!("-M{}", -m) }),
            searched_h: r.searched_nodes.map(text::budget_label),
            pending_state: pending.first(),
            pending: pending.first().map(text::pending_mark),
            in_flight: pending.in_flight(),
            claim_kind,
            claim_mark: claim_kind.map(text::claim_mark),
            blocked: blocked_ids.as_ref().is_some_and(|b| b.contains(&r.id)),
            returning,
            row: r,
        });
    }

    let known: HashSet<&str> = rows.iter().map(|r| r.row.uci.as_str()).collect();
    let mut offtree: Vec<OffTreeMove> = Vec::new();
    for u in legal.iter().filter(|u| !known.contains(u.as_str())) {
        let key = av2_chess::apply_move(&p.fen, u).map(|f| av2_chess::key_of(&f)).ok();
        let blocked = match (&blocked_ids, &key) {
            (Some(b), Some(k)) => g.lookup(&k.fingerprint()).is_some_and(|cid| b.contains(&cid)),
            _ => false,
        };
        offtree.push(OffTreeMove { uci: u.clone(), san: String::new(), key: key.map(|k| k.to_hex()).unwrap_or_default(), blocked });
    }

    let best = (!p.core.best_move.is_none()).then(|| p.core.best_move.to_uci());
    let mut wanted: Vec<&str> = rows.iter().map(|r| r.row.uci.as_str()).collect();
    wanted.extend(offtree.iter().map(|o| o.uci.as_str()));
    if let Some(b) = &best {
        wanted.push(b);
    }
    let named = sans(&p.fen, &wanted, if legal.is_empty() { None } else { Some(&legal) });
    for r in &mut rows {
        r.san = named.get(&r.row.uci).cloned().unwrap_or_else(|| r.row.uci.clone());
    }
    for o in &mut offtree {
        o.san = named.get(&o.uci).cloned().unwrap_or_else(|| o.uci.clone());
    }
    let blocked_ucis: HashSet<String> = rows
        .iter()
        .filter(|r| r.blocked)
        .map(|r| r.row.uci.clone())
        .chain(offtree.iter().filter(|o| o.blocked).map(|o| o.uci.clone()))
        .collect();
    let playable: Vec<(String, String)> = legal
        .iter()
        .filter(|u| !blocked_ucis.contains(*u))
        .map(|u| (u.clone(), named.get(u).cloned().unwrap_or_else(|| u.clone())))
        .collect();

    let arrow = if terminal {
        None
    } else {
        // Only the materialised rows carry `blocked` in v1's `moves`.
        let base_rows: Vec<MoveRow> = rows.iter().map(|r| r.row.clone()).collect();
        let blocked_rows: Vec<&str> = rows.iter().filter(|r| r.blocked).map(|r| r.row.uci.as_str()).collect();
        arrow_move_with(&base_rows, &p, &blocked_rows)
    };

    let open = p.core.status() == Status::Unknown;
    let known_eval = if open { p.best_known_eval() } else { None };
    let eval_stm = known_eval.map(|v| to_mover(v, white));
    let eval_backed = known_eval.is_some() && known_eval != p.eval() && open;
    let eval_walked = eval_stm.is_some() && walked_value(&p);
    let header = Header {
        eval_stm,
        eval_stm_str: eval_stm.map(|v| format!("{v:+}cp")),
        point_stm: p.eval().map(|v| to_mover(v, white)),
        eval_backed,
        eval_backed_plies: p.core.backed_plies as u32,
        eval_walked,
        eval_backed_light: eval_backed && eval_walked,
        header_move: header_move(&p).map(|m| m.to_uci()),
    };
    let line_note = line_note(&rows, arrow.as_deref(), eval_stm, route.is_some());
    let moves_summary = moves_summary(&rows);
    let node_story = text::node_story(p.ext.nodes_invested, p.ext.visits as u64);
    ExplorerTable {
        best_move_san: best.as_ref().map(|b| named.get(b).cloned().unwrap_or_else(|| b.clone())),
        header,
        rows,
        offtree,
        legal,
        playable,
        arrow,
        line_note,
        moves_summary,
        node_story,
        pos: p,
    }
}
