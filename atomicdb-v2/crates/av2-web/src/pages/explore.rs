//! The explorer: v1 `explore/<key>/` (explore.html) and the home page's
//! board.  Same DOM as v1, same classes, same texts, so `atomicdb.css` and
//! the kept v1 scripts (`explore.js`) apply unchanged.
//!
//! Ported: the line box, the opening name, the value crumb and the
//! transpositions, the two public proposals (name, campaign), the board
//! (island), the request row and live line (island), the verdict and the
//! winning line, the play-a-line row, the FEN box, the stats, the raw
//! engine output and the move table with the off-tree moves.
//! Not yet: the signed-in parts (depth slider, multi-select bar, queue
//! bump/withdraw, receipts, pending suggestion), provenance and the
//! returning-line chips.

use super::{Page, json_script};
use crate::format::*;
use crate::islands::board::{Board, BoardData};
use crate::islands::request::{BigButton, RequestProps, RequestRow};
use crate::pages::shell::{Meta, play_param};
use crate::read::*;
use leptos::prelude::*;

/// Name-suggestion and campaign form limits (v1 constants).
const SUGGEST_NAME_MAX: u32 = 80;
const SUGGEST_COMMENT_MAX: u32 = 280;
/// The length of an opening's description (`av2_server::descriptions`).
const DESCRIPTION_MIN: u32 = 10;
const DESCRIPTION_MAX: u32 = 400;
const CAMPAIGN_TITLE_MAX: u32 = 64;
const CAMPAIGN_NAME_MAX: u32 = 64;

/// The proof column switch (Settings, "Proof column"): pn / dn by default;
/// with `data-proofcol="est"` the entropy column, right after it, takes its
/// place.  The "pn" checkbox of "Explorer columns" hides whichever of the
/// two is shown.  `atomicdb.css` hides pn / dn by position (4), depth is
/// hidden by class here (`.depthcol`).  How a move was solved (math_god,
/// 31-Dec-2026) is off until its box is ticked (`data-howcol`).
pub const EST_COL_CSS: &str = ".movecols table tr > .estcol{display:none}:root[data-hidecols~=\"depth\"] .movecols table tr > .depthcol{display:none}:root[data-proofcol=\"est\"] .movecols table tr > :nth-child(4){display:none}:root[data-proofcol=\"est\"]:not([data-hidecols~=\"pn\"]) .movecols table tr > .estcol{display:table-cell}.movecols table tr > .howcol{display:none}:root[data-howcol] .movecols table tr > .howcol{display:table-cell}";

/// The entropy column header's note (as the other columns' notes).
pub const EST_PROOF_NOTE: &str = "Entropy, shown as log10 of the estimated number of positions in the finished proof of the win from here (6.00 = a million positions): the minimum over every White move that has a value, summed over Black's replies (every legal one); \u{221e} when there is no winning estimate. A move nobody has explored yet counts at the estimate from its own eval (40 - 3.6 ln e + 0.25 n bits at +e cp with n pieces, 0 from +9900; \u{221e} at or below 0); a Black reply nobody has searched yet uses the last line of its parent's MultiPV analysis (else its parent's eval). A position whose moves have no value yet is priced from its own eval. A value in italics with a ~ comes from an eval rather than from the moves below. Queued moves don't change it.";

/// The tooltip of a cell that shows an estimate ("~"): a value from an
/// eval (the move's, the child's own, or the defender's fallback).
pub const EST_GUESS_TITLE: &str = "Estimate from this move's eval (40 - 3.6 ln e + 0.25 n bits at +e cp with n pieces for the active campaign's side, 0 from +9900); not yet explored below, it counts toward the parent like any other value.";

/// The entropy column's cell tooltip: positions of a proof, not engine nodes.
pub const EST_PROOF_TITLE: &str = "log10 of the estimated number of positions in the finished proof, for the active campaign's side: H x log10(2), from a rough entropy H (log2 of that number) (a move whose score is +e cp counts 40 - 3.6 ln e + 0.25 n bits with n pieces on the board (0 from +9900), a score at or below 0 is infinite; the attacker takes its cheapest move, an unexplored one at the estimate from its own eval; the defender adds up its unresolved replies, one nobody has searched yet estimated from the last line of its parent's MultiPV analysis, else its parent's value; a position none of whose moves has a value yet is priced from its own eval; queued moves change nothing). The table stays ordered by value, so the cheapest move need not be the top one. An estimate: it orders nothing and closes nothing.";

fn stm_name(white: bool) -> &'static str {
    if white { "White" } else { "Black" }
}

/// v1 `_move_css`.
pub fn move_css(status: Status, score: Option<i32>, win: Status) -> &'static str {
    match status {
        Status::Draw => "draw",
        Status::Unknown => {
            let e = score.unwrap_or(0).unsigned_abs();
            if e >= 500 {
                "hot"
            } else if e >= 200 {
                "warm"
            } else {
                "cold"
            }
        }
        s if s == win => "won",
        _ => "lost",
    }
}

/// The tooltip of a MINIMAX closure: what its trust label means
/// (`format::shown_trust`); `None` after any other closure.
fn trust_tip(closure: Option<&str>, trust: Option<&str>) -> Option<String> {
    shown_trust(closure, trust).map(trust_title)
}

/// v1 `wdl.row_wdl`.
pub fn row_wdl(r: &ChildRow, win: Status) -> Option<Wdl> {
    let closure = r.closure.clone().unwrap_or_default();
    if r.repetition {
        return Some(Wdl::new(0, 100, 0, true, "repetition draw"));
    }
    match r.status {
        Status::Draw => Some(Wdl::new(0, 100, 0, true, &format!("proven draw ({closure})"))),
        Status::Unknown => r.score.map(Wdl::estimate),
        s if s == win => Some(Wdl::new(100, 0, 0, true, &format!("proven win ({closure})"))),
        _ => Some(Wdl::new(0, 0, 100, true, &format!("proven loss ({closure})"))),
    }
}

/// What a solved move says in the place of an eval ([`solved_text`]), and how
/// it was solved for the tooltip.
fn solved_words(r: &ChildRow) -> (String, String) {
    let closure = r.closure.as_deref();
    let mut title = format!("solved: {}", closure_words(closure.unwrap_or_default()));
    if r.mate_plies.is_none() && r.status != Status::Draw {
        title = format!("{title}; {}", undistanced_str(closure == Some("TB"), true).1);
    }
    if let Some(tip) = trust_tip(closure, r.trust.as_deref()) {
        title = format!("{title}. {tip}");
    }
    (solved_text(r.status, r.mate_plies), title)
}

/// The eval of the best open move of the table, for the side to move.
fn best_open(rows: &[ChildRow]) -> Option<i32> {
    rows.iter().filter(|r| r.status == Status::Unknown && !r.repetition).filter_map(|r| r.score).max()
}

/// The length of a move's bar against the best open move, in percent (Max,
/// 29-Dec-2026): the best has a full one, and every [`HALF_BAR_CP`] behind it
/// halve it.  A won move has a full one, a lost one none.
fn best_bar(r: &ChildRow, win: Status, best: Option<i32>) -> u32 {
    let score = match r.status {
        Status::Unknown if !r.repetition => r.score,
        s if s == win => return 100,
        Status::WhiteWin | Status::BlackWin => return 0,
        _ => Some(0),
    };
    let behind = best.zip(score).map_or(0, |(b, s)| (b - s).max(0));
    (100.0 * 0.5f64.powf(f64::from(behind) / HALF_BAR_CP)).round() as u32
}
const HALF_BAR_CP: f64 = 300.0;

fn wdl_view(w: Wdl, stm: &'static str, bar: u32) -> impl IntoView {
    let class = if w.proven { "wdl" } else { "wdl wdl-est" };
    view! {
        <span class=class data-stm=stm style=format!("--bar:{bar}%") role="img" title=w.title.clone() aria-label=w.title>
            {(w.w > 0).then(|| view! { <span class="wdl-w" style=format!("width:{}%", w.w)></span> })}
            {(w.d > 0).then(|| view! { <span class="wdl-d" style=format!("width:{}%", w.d)></span> })}
            {(w.l > 0).then(|| view! { <span class="wdl-l" style=format!("width:{}%", w.l)></span> })}
        </span>
    }
}

fn backed_title(b: Backed, own: Option<(i32, u64)>) -> String {
    let mut t = if b.light {
        "value carried up a line a visitor walked. No engine search supports it yet; verification is queued automatically".to_string()
    } else {
        format!("negamax of what the subtree already knows, {} {} below", b.plies, plies_word(b.plies))
    };
    t.push_str(". Click to jump to the position this value comes from");
    if let Some((cp, nodes)) = own {
        t.push_str(&format!(" \u{b7} own search: {cp:+} @ {} nodes", human(nodes)));
    }
    t
}

/// The eval cell of a move with no value: `none`, or what the last search
/// here says of it, "no better than its last line", pale and with a sign
/// (math_god, 23-Dec-2026).  "<" for the side to move; the Pawns setting
/// shows White's side, so ">" with Black to move.
fn no_eval(uci: &str, limit: Option<&crate::read::Limit>, stm: &'static str, none: &'static str) -> AnyView {
    let Some(l) = limit.filter(|l| !l.lines.iter().any(|m| m == uci)) else {
        return view! { <span class="dim" data-fold="">{none}</span> }.into_any();
    };
    let lost = lost_limit(l.cp, stm);
    let title = if lost.is_some() { LOST_LIMIT_TITLE } else { LIMIT_TITLE };
    let (text, white) = lost.map_or_else(|| (format!("<{}", l.cp), None), |(own, white)| (own, Some(white)));
    view! {
        <span class="dim eval-limit" style="opacity:.75" data-fold="" title=title>
            <span class="ev" data-cp=l.cp.to_string() data-stm=stm data-orig=text.clone() data-limit="" data-white=white>{text.clone()}</span>
        </span>
    }
    .into_any()
}

/// The score bands of `av2_rules::bands` (the page builds without that
/// crate; a test of `store_site.rs` compares them).
pub(crate) const MATE_BASE: i32 = 10_000;
pub(crate) const TB_LOW: i32 = 9_250;
pub(crate) const TB_TOP: i32 = 9_500;

/// The label of a limit that is a mate or a tablebase loss, for the side to
/// move and from White's side: "-M10?" when the last line is mate in 10
/// (math_god, 26-Dec-2026).  The "?" says that nothing is proven.
fn lost_limit(cp: i32, stm: &str) -> Option<(String, String)> {
    let label = match -cp {
        m if m > TB_TOP => format!("M{}?", MATE_BASE - m),
        m if m >= TB_LOW => "TB win?".to_string(),
        _ => return None,
    };
    let own = format!("-{label}");
    let white = if stm == "b" { label } else { own.clone() };
    Some((own, white))
}

/// What only a quick look saw (jean_heibig and Max, 29-Dec-2026): its eval,
/// darker than the others, or its mate with the "?" of a mate that is not
/// proven yet.  The depth column says how short the look was.
fn look_eval(cp: i32, stm: &'static str) -> AnyView {
    if cp.abs() <= TB_TOP {
        let own = cp.to_string();
        return view! {
            <span class="dim eval-look" title="a quick look of a few thousand nodes; nobody has searched this move yet">
                <span class="ev" data-cp=own.clone() data-stm=stm data-orig=own.clone()>{own.clone()}</span>
            </span>
        }
        .into_any();
    }
    let sign = |wins: bool| if wins { "" } else { "-" };
    let mate = format!("M{}?", MATE_BASE - cp.abs());
    let own = format!("{}{mate}", sign(cp > 0));
    let white = format!("{}{mate}", sign((cp > 0) == (stm == "w")));
    view! {
        <span class="dim eval-look" title="a quick look saw this mate; it is not proven yet">
            <span class="ev" data-cp=cp.to_string() data-stm=stm data-orig=own.clone() data-limit="" data-white=white>{own.clone()}</span>
        </span>
    }
    .into_any()
}

/// The tooltip of a [`lost_limit`].
const LOST_LIMIT_TITLE: &str = "no eval yet. In the last search of this position the last of the best lines already loses for the side to move, and every other move is not better than that line. This comes from the engine and is not proven";

/// The tooltip of [`no_eval`]'s limit.
const LIMIT_TITLE: &str = "no eval yet. The last search of this position shows only its best lines, and it says that every other move is not better than the last of them for the side to move. This is that limit, not an eval of the move";

fn eval_cell(
    r: &ChildRow,
    win: Status,
    stm: &'static str,
    child_play: &str,
    limit: Option<&crate::read::Limit>,
    best: Option<i32>,
    marks: AnyView,
) -> impl IntoView + use<> {
    let wdl = row_wdl(r, win).map(|w| wdl_view(w, stm, best_bar(r, win, best)));
    let value = match (r.status.is_closed(), r.score) {
        (true, _) => {
            let (words, title) = solved_words(r);
            view! { <strong class="ev-proven" title=title>{words}</strong> }.into_any()
        }
        (false, Some(s)) => {
            let ev = view! { <span class="ev" data-cp=s.to_string() data-stm=stm data-orig=s.to_string()>{s.to_string()}</span> };
            match &r.claim {
                Some(c) => {
                    view! { <em class="dim eval-claim" style="font-style:italic" title=c.clone()>{r.shallow.then_some("~")}{ev}</em> }
                        .into_any()
                }
                None => ev.into_any(),
            }
        }
        (false, None) => match r.look {
            Some(cp) => look_eval(cp, stm),
            None => no_eval(&r.uci, limit, stm, "not analysed"),
        },
    };
    let has_value = r.status.is_closed() || r.score.is_some();
    let backed = r.backed.filter(|_| has_value).map(|b| {
        let class = if b.light { "backed-mark light" } else { "backed-mark" };
        let label = format!("{} {}", if b.light { "walked" } else { "backed" }, b.plies);
        let aria = format!("jump to the position this value comes from, {} {} below", b.plies, plies_word(b.plies));
        let href = format!("/atomicdb/backed-source/{}/?play={}", r.key, child_play);
        view! { <a class=class href=href aria-label=aria title=backed_title(b, r.own_search)>{label}</a> }
    });
    let borrowed = (r.borrowed && has_value).then(|| {
        view! { <span class="backed-mark light eval-borrowed" title="this number was written by a search of another parent of this position">"borrowed"</span> }
    });
    // math_god's word for it (23-Dec-2026).
    let leftover = r.held.filter(|_| has_value).map(|h| {
        view! { <span class="backed-mark light leftover-mark" title=leftover_title(h)>"leftover"</span> }
    });
    let line_chip = has_value.then(|| line_chip(r)).flatten();
    view! { <td class="evcell"><span class="evc">{wdl}<span class="evmarks">{backed}{leftover}{borrowed}{line_chip}{marks}</span><span class="evval">{value}</span></span></td> }
}

/// A search that ended below this many nodes says little of the moves it did
/// not solve: it stopped at a mate (midbored, 27-Dec-2026).
const SHALLOW_NODES: u64 = 1_000_000;

/// Marks the row whose number comes from a line of a very short last search.
fn mark_shallow(mut r: ChildRow, lines: &[crate::read::RawLine]) -> ChildRow {
    let Some(claim) = r.claim.clone() else { return r };
    let number = |raw: &str, word: &str| raw.split(' ').skip_while(|w| *w != word).nth(1).and_then(|n| n.parse::<u64>().ok());
    let line = lines.iter().filter(|l| !l.prior).find(|l| {
        l.raw.split(" pv ").nth(1).and_then(|pv| pv.split(' ').next()) == Some(r.uci.as_str())
            && crate::read::line_score(&l.raw).map(|v| l.counts(v)) == r.score.map(i64::from)
    });
    if let Some(raw) = line.map(|l| l.raw.as_str())
        && let (Some(nodes), Some(depth)) = (number(raw, "nodes"), number(raw, "depth"))
        && nodes < SHALLOW_NODES
    {
        r.shallow = true;
        r.claim = Some(format!("a rough guess: the search that gave it ended after only {nodes} nodes, at depth {depth}. {claim}"));
    }
    r
}

/// The raw engine output under the table, each pass under the net it ran
/// with (math_god, 28-Dec-2026).
fn raw_output(lines: &[crate::read::RawLine]) -> Option<impl IntoView + use<>> {
    let mut divider_done = false;
    let mut named = None;
    let raw_lines = lines
        .iter()
        .map(|l| {
            let divider = (l.prior && !std::mem::replace(&mut divider_done, true))
                .then(|| view! { <div class="rawline rawdivider">"\u{b7} earlier wider pass \u{b7}"</div> });
            let net = crate::nets::heading(l.net.as_deref(), l.divided).filter(|_| named.replace(l.prior) != Some(l.prior));
            let net = net.map(|n| view! { <div class="rawline rawnet">{n}</div> });
            let class = if l.prior { "rawline rawprior" } else { "rawline" };
            view! { {divider}{net}<div class=class>{l.raw.clone()}</div> }
        })
        .collect_view();
    (!lines.is_empty()).then(|| {
        view! { <details class="under-text"><summary>"raw engine output (last analysis)"</summary><div class="raw">{raw_lines}</div></details> }
    })
}

/// What the "leftover" mark of a move says.
fn leftover_title(h: crate::read::Held) -> String {
    let missing = if h.replies == 1 { "1 reply has".to_string() } else { format!("{} replies have", h.replies) };
    let best = match h.best {
        // `best` is for the side to move there; the row is the other side's.
        Some(b) => format!("The best reply known gives {}", cp_signed(-b)),
        None => "All replies known lose".to_string(),
    };
    format!(
        "{missing} no eval yet after this move, so the value comes from its own search. {best}. Search the missing replies to settle it"
    )
}

/// `on your line` on a move back to a position the visitor came by (a mark,
/// its value is the stored one: jean and math_god, 24-Dec-2026), and v1's
/// chips of a loop through this position: `repetition`, or `returns` with
/// where the line comes back and who leaves it.
fn line_chip(r: &ChildRow) -> Option<AnyView> {
    let lv = r.line_value.map(|v| v.to_string()).unwrap_or_else(|| "None".into());
    if r.blocked {
        return Some(view! { " "<span class="backed-mark on-your-line" title="this move goes back to a position you already played on this line">"on your line"</span> }.into_any());
    }
    if r.repetition {
        return Some(view! { " "<span class="backed-mark" title="the value of this move comes back to this very position, so the line repeats. A repetition is worth a draw: here the move is worth no more than 0, whatever its own page claims">"repetition"</span> }.into_any());
    }
    if !r.returns {
        return None;
    }
    let title = match &r.returning {
        Some(ret) => {
            let worth = match &ret.exit {
                Some((side, san, pawns)) => {
                    format!("{side}'s best way to avoid going back is {san} ({pawns} for {side}), so here the move is worth {lv}")
                }
                None => format!("It is worth the best way out of that loop: {lv} here"),
            };
            format!(
                "this move does not repeat by itself: the line comes back to a position already played after {}. {worth}, whatever its own page claims",
                ret.full_san
            )
        }
        None => format!(
            "on this line the move comes back to a position already played, so it is worth the best way out of that loop: {lv} here, whatever its own page claims"
        ),
    };
    let words = r.returning.clone().map(|ret| {
        view! {
            <span class="returns-wide">{format!("\u{a0}after {}", ret.lead)}<span data-uci=ret.short_uci>{ret.short_san}</span></span>
            <span class="returns-narrow">{format!("\u{a0}in {}", ret.plies)}</span>
        }
    });
    Some(view! { " "<span class="backed-mark line-returns" title=title>"returns"{words}</span> }.into_any())
}

/// Which rows of the move table can be ticked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ticks {
    /// None: an anonymous visitor, or the game ended here.
    None,
    /// An open position.
    Open,
    /// A solved position: only with "Tick moves: Always" in the browser's
    /// settings (seaside_cliff, 23-Dec-2026).
    Setting,
}

/// The chip cell; with the multi-select, a row that can be requested is its
/// checkbox, coloured like its chip, inside the chip's span (v1).  On a
/// solved position (`Ticks::Setting`) the chip only names its move, and
/// `multiselect.js` makes the box in a browser with the setting on.
fn chip_cell(css: &'static str, ticks: Ticks, pick: Option<(&str, &str, bool)>) -> AnyView {
    match pick.filter(|_| ticks != Ticks::None) {
        Some((uci, san, unexplored)) if ticks == Ticks::Setting => view! {
            <td><span class=format!("chip {css}") data-tick=uci.to_string() data-move=san.to_string() data-new=unexplored.then_some("")></span></td>
        }
        .into_any(),
        Some((uci, san, unexplored)) => view! {
            <td><span class=format!("chip {css} ms-host")><label class="ms-pick">
                <input type="checkbox" class=format!("ms-box {css}") data-ms=uci.to_string() data-unanalysed=unexplored.then_some("")
                    aria-label=format!("Select {san}") autocomplete="off"/>
            </label></span></td>
        }
        .into_any(),
        None => view! { <td><span class=format!("chip {css}")></span></td> }.into_any(),
    }
}

/// Who wins after a solved move that loses for the side that plays it: such
/// moves stand together at the end of the table (explore.js).
fn lost_to(status: Status, win: Status) -> Option<&'static str> {
    match status {
        Status::WhiteWin if win != status => Some("White"),
        Status::BlackWin if win != status => Some("Black"),
        _ => None,
    }
}

fn tree_row(
    r: ChildRow,
    win: Status,
    stm: &'static str,
    route: &[String],
    ticks: Ticks,
    limit: Option<&crate::read::Limit>,
    best: Option<i32>,
    here: &str,
) -> impl IntoView + use<> {
    let css = move_css(r.status, r.score, win);
    let chip = chip_cell(css, ticks, (!r.blocked && r.status == Status::Unknown).then_some((r.uci.as_str(), r.san.as_str(), r.unexplored)));
    let mut child_route = route.to_vec();
    child_route.push(r.uci.clone());
    let child_play = play_param(&child_route);
    let url = if r.outside {
        crate::islands::board::goto_url(here, &r.uci, &route.join(","))
    } else {
        format!("/atomicdb/explore/{}/?play={}", r.key, child_play)
    };
    let pending = r.pending.clone().map(|p| {
        let style = (p.label == "queued").then_some("border-style:dashed");
        view! { " "<span class="backed-mark pending-mark" data-pending=p.label.clone() title=p.tip style=style>{p.label.clone()}</span> }
    });
    let claim_mark = r.claim_mark.clone().map(|(label, tip)| {
        view! { <span class="backed-mark light claim-mark" title=tip>{label}</span> }
    });
    let proof = r.proof.map(|(pn, dn)| format!("{} / {}", proof_number(Some(pn)), proof_number(Some(dn)))).unwrap_or_default();
    // An estimate (solver PLAN section 3): it orders and closes nothing.
    // No entropy next to a quick look: the number would not come from it, and
    // twenty of those rows would show the same one (Max, 29-Dec-2026).
    let looked = r.look.is_some() && r.score.is_none() && !r.status.is_closed();
    let est_bits = r.est_bits.filter(|_| !looked);
    let est = est_bits.map(est_proof_log10).unwrap_or_else(|| "-".to_string());
    let est_title = est_bits.map(|h| {
        if h.is_finite() {
            format!("{EST_PROOF_TITLE} \u{b7} precisely: log10 nodes {:.3}, entropy {h:.3} bits", est_proof_log10_exact(h))
        } else {
            format!("{EST_PROOF_TITLE} \u{b7} no proof expected from here (eval at or below 0, a draw or a loss)")
        }
    });
    // jean / bmanbj, 3-Dec: a value from an eval rather than from the moves
    // below shows apart ("~", muted italic); it counts like any other.
    let guess = if r.est_estimate { est_bits.filter(|h| h.is_finite()) } else { None };
    let (est, est_title, est_class, est_style) = match guess {
        Some(h) => (
            format!("~{}", est_proof_log10(h)),
            Some(format!("{EST_GUESS_TITLE} \u{b7} precisely: log10 nodes {:.3}, entropy {h:.3} bits", est_proof_log10_exact(h))),
            "dim estproof estcol est-guess",
            Some("font-style:italic;opacity:.7"),
        ),
        None => (est, est_title, "dim estproof estcol", None),
    };
    // The client-side "sort by entropy" reads this (shell.rs).
    // The client-side sort compares the true entropy (the bits), ties by
    // the score; the cell's title gives the precise value (jean, 2-Dec).
    // An estimate sorts with the finite values, by its number.
    let est_attr = est_bits.map(|h| if h.is_finite() { format!("{h}") } else { "inf".to_string() });
    let guess_attr = guess.map(|_| "1");
    let score_attr = r.score.map(|s| s.to_string());
    let (depth, depth_title) = match r.searched_nodes {
        Some(n) => (budget_label(n), Some(format!("searched to {} nodes \u{b7} visits {}", budget_label(n), r.visits))),
        None if looked => ("10k".to_string(), Some("only a quick look of 10,000 nodes".to_string())),
        None => ("-".to_string(), r.unexplored.then(|| "no engine has searched this position itself yet".to_string())),
    };
    let how = r.status.is_closed().then(|| closure_words(r.closure.as_deref().unwrap_or_default()).to_string());
    let enters = r.enters_opening.clone();
    let link_title = enters.as_ref().map(|o| format!("Enters {o}"));
    let san_title = (r.san != r.uci).then(|| r.uci.clone());
    let marks = view! { {pending}{claim_mark} }.into_any();
    let eval = eval_cell(&r, win, stm, &child_play, limit, best, marks);
    // v1: a move back onto the route keeps its row but no link (`blocked`).
    let move_link = if r.blocked {
        view! { <strong data-uci=r.uci.clone() title=san_title>{r.san.clone()}</strong> }.into_any()
    } else {
        view! { <a href=url title=link_title><strong data-uci=r.uci.clone() title=san_title>{r.san.clone()}</strong></a> }.into_any()
    };
    view! {
        <tr data-est=est_attr data-est-guess=guess_attr data-score=score_attr data-lost=lost_to(r.status, win)>
            {chip}
            <td>
                {move_link}
                {enters.map(|o| view! { " "<span class="opening-enters">{o}</span> })}
            </td>
            {eval}
            <td class="dim proofnums">{proof}</td>
            <td class=est_class style=est_style title=est_title>{est}</td>
            <td class="dim depthcol" title=depth_title>{depth}</td>
            <td class="dim howcol">{how}</td>
        </tr>
    }
}

fn offtree_row(
    m: LegalMove,
    key: &str,
    play: &str,
    ticks: Ticks,
    stm: &'static str,
    limit: Option<&crate::read::Limit>,
) -> impl IntoView + use<> {
    let url = crate::islands::board::goto_url(key, &m.uci, play);
    let san_title = (m.san != m.uci).then(|| m.uci.clone());
    // A reply not in the tree counts as unanalysed (v1 `data-unanalysed`).
    let chip = chip_cell("cold", ticks, Some((m.uci.as_str(), m.san.as_str(), true)));
    let eval = no_eval(&m.uci, limit, stm, "not in tree");
    view! {
        <tr>
            {chip}
            <td><a href=url><strong data-uci=m.uci.clone() title=san_title>{m.san}</strong></a></td>
            <td class="evcell"><span class="evc"><span class="evval">{eval}</span></span></td>
            <td class="dim proofnums"></td>
            <td class="dim estproof estcol"></td>
            <td class="dim depthcol">"-"</td>
            <td class="dim howcol"></td>
        </tr>
    }
}

fn col_head(label: &'static str, col: &'static str, title: Option<&'static str>) -> impl IntoView {
    col_head_class(label, col, title, None)
}

fn col_head_class(label: &'static str, col: &'static str, title: Option<&'static str>, class: Option<&'static str>) -> impl IntoView {
    let aria = format!("About the {label} column");
    let tip = format!("What the {label} column means");
    view! {
        <th class=class title=title>{label}" "<a class="col-info" href=format!("/atomicdb/docs/reading/#col-{col}") style="text-decoration:none;font-weight:normal" aria-label=aria title=tip>"\u{24d8}"</a></th>
    }
}

/// The start position's key.
const START_KEY: &str = "b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879";

/// Where the line under the board starts, for the J key (explore.js);
/// `None` when the move order is not known.
fn line_start(e: &ExplorerView) -> Option<String> {
    let key = if e.line_from_root { Some(START_KEY) } else { e.line_top_key.as_deref() };
    key.map(|k| format!("/atomicdb/explore/{k}/"))
}

/// The game in one line under the board, between "one move back" and "the
/// best move" (vote of 30-Dec-2026).  `ahead`: where the best move leads,
/// also on a solved position.
fn line_strip(e: &ExplorerView, ahead: Option<String>) -> impl IntoView + use<> {
    let back = match e.line.len() {
        0 => None,
        1 => line_start(e),
        n => Some(e.line[n - 2].url.clone()),
    };
    let go = |url: Option<String>, word: &'static str, sign: &'static str| match url {
        Some(u) => view! { <a class="line-go" href=u title=word aria-label=word>{sign}</a> }.into_any(),
        None => view! { <span class="line-go" aria-hidden="true">{sign}</span> }.into_any(),
    };
    view! {
        <div class="line-strip">
            {go(back, "One move back", "\u{2039}")}
            {line_box(e)}
            {go(ahead, "Play the best move", "\u{203a}")}
        </div>
    }
}

fn line_box(e: &ExplorerView) -> impl IntoView + use<> {
    let n = e.line.len();
    let more = (!e.line_from_root).then(|| {
        let top = e.line_top_key.clone().unwrap_or_default();
        view! { <a class="line-more" href=format!("/atomicdb/explore/{top}/") title="Earlier moves: open the position this line starts from" aria-label="Earlier moves">"\u{2026}"</a>" " }
    });
    let none = e.line.is_empty().then(|| {
        let words = if e.line_from_root { "No moves yet" } else { "Move order unknown" };
        view! { <span class="dim">{words}</span> }
    });
    let more = more.filter(|_| !e.line.is_empty());
    let steps = e
        .line
        .iter()
        .enumerate()
        .map(|(i, st)| {
            let last = i + 1 == n;
            let num = (!st.num.is_empty()).then(|| view! { <span class="dim">{st.num.clone()}</span>" " });
            view! {
                <a href=st.url.clone() class=last.then_some("cur")>{num}<span data-uci=st.uci.clone()>{st.san.clone()}</span></a>
                {(!last).then_some(" ")}
            }
        })
        .collect_view();
    view! { <div class="linebox">{more}{steps}{none}</div> }
}

/// The page's title: the opening's name.
fn opening_title(e: &ExplorerView) -> AnyView {
    let Some(o) = &e.opening else {
        if let Some(n) = e.notes.as_ref().filter(|n| !n.ending.is_empty()) {
            return view! { <h2 id="opening-name">{n.ending.clone()}<small>{n.tags.join(", ")}</small></h2> }.into_any();
        }
        let words = if e.line.is_empty() && e.line_from_root { "Starting position" } else { "Position" };
        return view! { <h2 id="opening-name">{words}</h2> }.into_any();
    };
    let previously = o.catalog_name.as_ref().map(|c| format!(" \u{b7} previously \u{201c}{c}\u{201d}")).unwrap_or_default();
    let name = match (&o.url, &o.position_key) {
        // An inherited name (v1 `opening_url`): the position it belongs to.
        (Some(url), _) => {
            let title = format!("Open the position this name belongs to{previously}");
            view! { <a href=url.clone() title=title>{o.name.clone()}</a> }.into_any()
        }
        (None, Some(k)) => {
            let title = format!("This opening on the start position and openings page: its value now, best and worst{previously}");
            view! { <a href=format!("/atomicdb/roots/#op-{k}") title=title>{o.name.clone()}</a> }.into_any()
        }
        (None, None) => o.name.clone().into_any(),
    };
    view! { <h2 id="opening-name">{name}</h2> }.into_any()
}

/// Under the title, in small: the opening's reference line and who named it.
fn opening_by(e: &ExplorerView) -> Option<impl IntoView + use<>> {
    let o = e.opening.as_ref()?;
    let by = o.community.then(|| o.named_by.clone()).flatten().map(|by| {
        let title = format!("A community name, proposed by {by}");
        view! { <span class="opening-credit" title=title>{format!("named by {by}")}</span> }
    });
    let line = o.reference_line_san.clone();
    let sep = (by.is_some() && line.is_some()).then_some(" \u{b7} ");
    (by.is_some() || line.is_some()).then(|| view! { <p class="opening-by">{line}{sep}{by}</p> })
}

/// The FEN box's icons (v1 explore.html).  Constants, not literals: the view
/// macro writes a literal `inner_html="..."` out as an attribute named
/// `inner_html`, which left the buttons empty (torom, 1-Dec-2026).
const FEN_COPY_ICONS: &str = r#"<svg aria-hidden="true" class="ico-copy" height="16" viewBox="0 0 24 24" width="16"><rect height="11" rx="2" width="11" x="9" y="9"></rect><path d="M5 15V5a2 2 0 0 1 2-2h10"></path></svg><svg aria-hidden="true" class="ico-done" height="16" viewBox="0 0 24 24" width="16"><path d="M5 12.5l4.5 4.5L19 7.5"></path></svg>"#;
const LICHESS_ICON: &str = r#"<svg aria-hidden="true" height="16" viewBox="0 0 24 24" width="16"><path d="M14 4h6v6"></path><path d="M20 4l-9 9"></path><path d="M18 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4"></path></svg><span class="fen-icon-word">lichess</span>"#;

/// v1 `views.SUGGESTION_MESSAGES`: the notice of the suggestion box after
/// `suggest/<key>/` (`?suggested=`).
pub fn suggestion_message(outcome: &str) -> Option<&'static str> {
    Some(match outcome {
        "ok" => "Thanks: your name is queued for review.",
        "duplicate" => "You already have a pending suggestion for this position.",
        "updated" => "Thanks: your pending suggestion is updated.",
        "rate-limited" => "Daily suggestion limit reached, try again tomorrow.",
        "invalid" => "A name is 2 to 80 characters of ordinary text.",
        "unchanged" => "That is already the name this position shows.",
        "hide-ok" => "Thanks: your request to leave this position unnamed is queued for review.",
        "hide-why" => "To leave this position unnamed, say why in the comment.",
        "hide-unnamed" => "This position has no name of its own to hide.",
        "line-invalid" => "The line has to be the moves from the start position to this one, in SAN or UCI, without repeating a position.",
        _ => return None,
    })
}

/// The notice after `describe/<key>/` (`?described=`), and whether it was
/// taken.
fn described_message(outcome: &str) -> Option<(&'static str, bool)> {
    Some(match outcome {
        "ok" => ("Thanks: your description is queued for review.", true),
        "updated" => ("Thanks: your waiting description is updated.", true),
        "invalid" => ("A description has 10 to 400 characters.", false),
        "bad-link" => ("The link has to be an address that starts with https://", false),
        "unnamed" => ("Only an opening with a name of its own can have a description.", false),
        "unchanged" => ("That is already the description of this opening.", false),
        "duplicate" => ("You already have a description waiting for review here.", false),
        "rate-limited" => ("Daily limit reached, try again tomorrow.", false),
        _ => return None,
    })
}

/// What the link of a description says: the site, and what a Lichess
/// address opens.
fn link_label(link: &str) -> String {
    let rest = link.strip_prefix("https://").unwrap_or(link);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.strip_prefix("www.").unwrap_or(host);
    let first = path.split(['/', '?', '#']).next().unwrap_or("");
    let game = (first.len() == 8 || first.len() == 12) && first.chars().all(|c| c.is_ascii_alphanumeric());
    match (host, first) {
        ("lichess.org", "study") => "Study on lichess.org".into(),
        ("lichess.org", _) if game => "Game on lichess.org".into(),
        _ => host.to_string(),
    }
}

/// The description of the opening, under its name.
fn opening_about(d: &OpeningDescription) -> impl IntoView + use<> {
    let link = (!d.link.is_empty()).then(|| {
        view! { " "<a href=d.link.clone() rel="nofollow ugc noopener" target="_blank">{link_label(&d.link)}</a> }
    });
    view! { <p class="opening-about">{d.text.clone()}{link}</p> }
}

/// "Suggest a description" (seaside_cliff, 29-Dec-2026): on a position with
/// a name of its own, a text and an optional link for the approvers.  The
/// visitor's own waiting text comes back in the form, else the one shown.
fn describe_box(e: &ExplorerView, play: &str, waiting: Option<OpeningDescription>, described: &str) -> Option<AnyView> {
    let name = e.opening.as_ref().filter(|o| o.url.is_none())?.name.clone();
    let refused = described_message(described).filter(|(_, ok)| !ok).map(|(m, _)| m);
    let is_waiting = waiting.is_some();
    let d = waiting.or_else(|| e.description.clone()).unwrap_or_default();
    Some(
        view! {
            <details class="suggest-name" open=refused.is_some()>
                <summary title="Write a short text about this opening">"Suggest a description"</summary>
                {refused.map(|m| view! { <p class="suggest-status">{m}</p> })}
                {is_waiting.then(|| view! { <p class="suggest-current dim">"Your description is still waiting for review. Sending again replaces it."</p> })}
                <form method="post" action=format!("/atomicdb/describe/{}/", e.pos.key)>
                    <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                    <input type="hidden" name="play" value=play.to_string()/>
                    <label class="about-text"><span>{format!("Description of {name}")}<span data-count="">{format!("{} / {DESCRIPTION_MAX}", d.text.chars().count())}</span></span>
                        <textarea name="text" rows="3" required minlength=DESCRIPTION_MIN.to_string() maxlength=DESCRIPTION_MAX.to_string()
                            placeholder="Where the name comes from, the main ideas, who played it first">{d.text.clone()}</textarea></label>
                    <label><input name="link" type="url" pattern="https://.+" title="An address that starts with https://" maxlength="300" value=d.link.clone()
                        aria-label="Link to a game or a study (optional)" placeholder="Link to a game or a study (optional)" autocomplete="off"/></label>
                    <button class="reqbtn">"Send"</button>
                </form>
            </details>
        }
        .into_any(),
    )
}

/// The "\u{22ef}" menu beside the title: what few visitors need, each one
/// opening its panel in the menu.
fn pos_tools(
    e: &ExplorerView,
    play: &str,
    pending: Option<(String, String, String)>,
    waiting: Option<OpeningDescription>,
    answers: Answers<'_>,
) -> impl IntoView + use<> {
    let suggested = answers.suggested;
    // v1 `suggest_message` / `suggest_ok`: the box opens on a refusal.
    let suggest_message = suggestion_message(suggested);
    let suggest_ok = matches!(suggested, "ok" | "hide-ok" | "updated");
    let open_box = suggest_message.is_some() && !suggest_ok;
    let open_menu = open_box || described_message(answers.described).is_some_and(|(_, ok)| !ok);
    let p = &e.pos;
    let n = e.parents.len();
    let transpositions = (n > 1).then(|| {
        let links = e
            .parents
            .iter()
            .enumerate()
            .map(|(i, par)| {
                let uci_attr = (par.san != par.uci).then(|| par.uci.clone());
                view! {
                    <a href=format!("/atomicdb/explore/{}/", par.key) title=uci_attr.clone() data-uci=uci_attr>{par.san.clone()}</a>
                    {(i + 1 < n).then_some(" \u{b7} ")}
                }
            })
            .collect_view();
        view! {
            <details class="suggest-name transpositions">
                <summary title="The moves that lead here from other positions">{format!("Other ways here ({n})")}</summary>
                <p>{links}</p>
            </details>
        }
    });
    // v1 `suggest_current_name` (`_named_right_here`): the position's own
    // name only, never one inherited from up the route (which has a `url`).
    let current = e.opening.as_ref().filter(|o| o.url.is_none()).map(|o| o.name.clone());
    let has_name = current.is_some();
    // v1 `suggest_pending`: the account's own pending suggestion prefills
    // the form, and sending again replaces it.
    let (p_name, p_comment, p_line) = match &pending {
        Some((n, c, l)) => (Some(n.clone()), Some(c.clone()), Some(l.clone())),
        None => (None, None, None),
    };
    let is_pending = pending.is_some();
    let suggest = view! {
        <details class="suggest-name" open=open_box>
            {if is_pending {
                view! { <summary title="Edit your pending suggestion for this position">"Edit your pending suggestion"</summary> }.into_any()
            } else {
                view! {
                    <summary title=if has_name { "Suggest a correction to this name" } else { "Suggest a name for this position" }>
                        {if has_name { "Suggest correction" } else { "Suggest name" }}
                    </summary>
                }.into_any()
            }}
            {suggest_message.filter(|_| !suggest_ok).map(|m| view! { <p class="suggest-status">{m}</p> })}
            {is_pending.then(|| view! { <p class="suggest-current dim">"Your suggestion is still waiting for review. Sending again replaces it."</p> })}
            {current.clone().map(|c| view! {
                <p class="suggest-current dim">"Current name: "<strong>{c}</strong>". To ask for no name, leave it empty and say why."</p>
            })}
            <form method="post" action=format!("/atomicdb/suggest/{}/", p.key)>
                <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                <input type="hidden" name="play" value=play.to_string()/>
                <input type="hidden" name="opening" value=""/>
                <label>"Name"<input name="name" maxlength=SUGGEST_NAME_MAX.to_string() required=!has_name value=p_name.or_else(|| current.clone()).unwrap_or_default()
                    placeholder=if has_name { "empty: this position should have no name" } else { "e.g. Belfast Gambit" } spellcheck="false" autocomplete="off"/></label>
                <label>"Reference or comment "<span class="dim">{if has_name { "(required for an empty name)" } else { "(optional)" }}</span>
                    <input name="comment" maxlength=SUGGEST_COMMENT_MAX.to_string() value=p_comment
                        placeholder=if has_name { "where the name comes from, or why it should go" } else { "where the name comes from" } autocomplete="off"/></label>
                <label>"Move order "<span class="dim">{if has_name { "(optional: the moves from the start position, SAN or UCI)" } else { "(optional: empty takes the moves you came by)" }}</span>
                    <input name="line" maxlength="2000" placeholder="e.g. 1. Nf3 f6 2. Nc3" value=p_line spellcheck="false" autocomplete="off"/></label>
                <button class="reqbtn">{if is_pending { "Update suggestion" } else { "Send for review" }}</button>
                <span class="dim">"No account needed. An approver reviews it first."</span>
            </form>
        </details>
    };
    let campaign = view! {
        <details class="suggest-name">
            <summary title="Propose this line as an exploration campaign">"Propose campaign"</summary>
            <form method="post" action="/atomicdb/campaign/propose/">
                <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                <input type="hidden" name="key" value=p.key.clone()/>
                <input type="hidden" name="back" value="1"/>
                <label>"Title "<span class="dim">"(optional)"</span>
                    <input name="title" maxlength=CAMPAIGN_TITLE_MAX.to_string() placeholder="e.g. Knight tour into e3, or leave blank for the moves" autocomplete="off"/></label>
                <label>"Your name "<span class="dim">"(optional)"</span>
                    <input name="name" maxlength=CAMPAIGN_NAME_MAX.to_string() placeholder="who is putting it up" autocomplete="off"/></label>
                <button class="reqbtn">"Propose this line"</button>
                <span class="dim">"No account needed. The automatic queue works on the most voted line."</span>
            </form>
        </details>
    };
    let describe = describe_box(e, play, waiting, answers.described);
    view! {
        <details class="pos-more" open=open_menu>
            <summary class="reqbtn" title="More for this position" aria-label="More for this position">"\u{22ef}"</summary>
            <div class="pos-tools" data-line-start=line_start(e)>
                {suggest}{describe}{campaign}{transpositions}
                <a class="pos-tab" href=format!("/atomicdb/lite/?key={}", p.key) title="This position without JavaScript, for e-readers">"Lite view"</a>
            </div>
        </details>
    }
}

/// The thank-you for a name or a description: its box is closed.
fn thanks(answers: Answers<'_>) -> Option<impl IntoView + use<>> {
    let named = suggestion_message(answers.suggested).filter(|_| matches!(answers.suggested, "ok" | "hide-ok" | "updated"));
    let m = named.or_else(|| described_message(answers.described).filter(|(_, ok)| *ok).map(|(m, _)| m))?;
    Some(view! { <p class="suggest-status ok">{m}</p> })
}

/// White's share of the bar beside the board, in percent: how often White
/// wins from the eval, all or none of it on a solved position.
fn white_share(p: &PositionView) -> u32 {
    match (p.status, p.score) {
        (Status::WhiteWin, _) => 100,
        (Status::BlackWin, _) => 0,
        (Status::Unknown, Some(s)) => {
            let w = Wdl::estimate(s);
            let mover = (w.w + w.d / 2).min(100);
            if p.white_to_move() { mover } else { 100 - mover }
        }
        _ => 50,
    }
}

/// The top of the moves' panel: the position's value and the line it
/// comes from.
fn hero(e: &ExplorerView, play: &str) -> impl IntoView + use<> {
    let p = &e.pos;
    if p.status.is_closed() {
        return view! { <div class="pos-head">{verdict(e)}{won_line(e, play)}</div> }.into_any();
    }
    let stm = if p.white_to_move() { "w" } else { "b" };
    let value = match p.score {
        Some(s) => {
            let text = cp_signed(s);
            view! { <strong class="ev" data-cp=s.to_string() data-stm=stm data-orig=text.clone()>{text.clone()}</strong> }.into_any()
        }
        None => view! { <span class="pos-state" title="No engine has searched this position yet. Request analysis to get a value">"Not searched yet"</span> }
            .into_any(),
    };
    let from = match p.backed.filter(|_| p.score.is_some()) {
        Some(b) => {
            let class = if b.light { "backed-mark light" } else { "backed-mark" };
            let label = format!("{} {}", if b.light { "walked" } else { "backed" }, b.plies);
            let aria = format!("jump to the position this value comes from, {} {} below", b.plies, plies_word(b.plies));
            Some(view! { <a class=class href=format!("/atomicdb/backed-source/{}/?play={play}", p.key) aria-label=aria title=backed_title(b, None)>{label}</a> }.into_any())
        }
        None if p.walked && p.score.is_some() => Some(
            view! { <span class="backed-mark light" title="The value comes from a line that passes through here, not from a search of this position">"walked"</span> }
                .into_any(),
        ),
        None => None,
    };
    let line = (!e.best_line.is_empty()).then(|| {
        let steps = e
            .best_line
            .iter()
            .map(|s| {
                let num = (!s.num.is_empty()).then(|| format!("{} ", s.num));
                view! { <a href=s.url.clone()>{num}<span data-uci=s.uci.clone()>{s.san.clone()}</span></a>" " }
            })
            .collect_view();
        view! { <div class="best-line"><span class="dim">"Best line"</span><p>{steps}</p></div> }
    });
    let title = format!("the value of this position for the side to move ({})", stm_name(p.white_to_move()));
    view! { <div class="pos-head"><div class="pos-eval" title=title>{value}{from}</div>{line}</div> }.into_any()
}

/// Why the eval is not the best move's (math_god, 23-Dec-2026): above the
/// request row, whose "Request N unanalysed" is what settles it.  "Moves"
/// and the side to move, for a page with White to move too (cz_eclipsia,
/// 29-Dec-2026).
fn held_note(p: &PositionView) -> Option<impl IntoView + use<>> {
    let h = p.held?;
    let stm = if p.white_to_move() { "w" } else { "b" };
    let ev = |s: i32| {
        let text = cp_signed(s);
        view! { <strong class="ev" data-cp=s.to_string() data-stm=stm data-orig=text.clone()>{text.clone()}</strong> }
    };
    let moves = if h.replies == 1 { "1 move has".to_string() } else { format!("{} moves have", h.replies) };
    let why = format!("{moves} no eval yet and could be that good for {}.", if p.white_to_move() { "White" } else { "Black" });
    let best = match h.best {
        Some(b) => view! { "The best move known gives "{ev(b)}"." }.into_any(),
        None => view! { "All moves known lose." }.into_any(),
    };
    Some(view! {
        <p class="dim held-note under-text">
            "The eval stays at "{p.score.map(ev)}" because "{why}" "{best}" "
            <a href="/atomicdb/docs/backing/#held">"Why?"</a>
        </p>
    })
}

/// The words stand here only (cz_eclipsia, 30-Dec-2026): a move and every
/// other result is `+M5`.
fn verdict(e: &ExplorerView) -> Option<impl IntoView + use<>> {
    let p = &e.pos;
    if !p.status.is_closed() {
        return None;
    }
    let win = Status::win_for(p.white_to_move());
    let css = move_css(p.status, p.score, win);
    let closure = closure_text(p.closure.as_deref(), p.trust.as_deref());
    let title = match trust_tip(p.closure.as_deref(), p.trust.as_deref()) {
        Some(t) => format!("practical verdict, closed via {closure}. {t}"),
        None => format!("practical verdict, closed via {closure}"),
    };
    let who = result_words(p.status.v1());
    let mate = p.mate_in.map(|m| format!(" \u{b7} {}", crate::format::verdict_mate(m))).unwrap_or_default();
    Some(view! { <div class=format!("verdict {css}")><span title=title>{format!("{who}{mate} \u{b7} {closure}")}</span></div> })
}

fn won_line(e: &ExplorerView, play: &str) -> Option<AnyView> {
    let p = &e.pos;
    if !p.won_line.is_empty() {
        let uci = p.won_line.join(" ");
        let n = p.won_line.len() as u32;
        let shown = if p.won_line_san.is_empty() { uci.clone() } else { p.won_line_san.clone() };
        let attrs = (!p.won_line_san.is_empty()).then(|| uci.clone());
        return Some(
            view! {
                <div class="best-line"><span class="dim">"Winning line "</span>
                    <a class="backed-mark" href=format!("/atomicdb/proven-line-end/{}/?play={play}", p.key)
                        aria-label=format!("jump to the last position of this winning line, {n} {} below", plies_word(n))
                        title=format!("Follow this line to its end and land on the position it finishes at, {n} {} below", plies_word(n))>{format!("end of line \u{b7}{n}")}</a>
                    <p><span title=attrs.clone() data-uci=attrs>{shown}</span></p>
                </div>
            }
            .into_any(),
        );
    }
    if p.status.is_closed() && p.closure.as_deref() == Some("MATE_PV") {
        return Some(
            view! { <div class="best-line"><span class="dim">"closed before line recording was added; the mate was verified move by move at closure time"</span></div> }.into_any(),
        );
    }
    None
}

/// "Download the proof" (math_god, 25-Dec-2026), also of the proof above that
/// the position is part of.
fn proof_link(e: &ExplorerView) -> Option<impl IntoView + use<>> {
    let above = e.proof_above.as_ref().filter(|_| e.proof_file.is_none());
    let f = e.proof_file.or(above.map(|a| a.file))?;
    let key = above.map_or(&e.pos.key, |a| &a.key);
    let from = above.map(|a| {
        let url = e.line.iter().find(|s| s.key == a.key).map_or_else(|| format!("/atomicdb/explore/{}/", a.key), |s| s.url.clone());
        view! { "of the position "<a href=url>{format!("{} {} up", a.plies, plies_word(a.plies))}</a>", " }
    });
    let open = f.opens.then(|| {
        view! {
            <button type="button" class="reqbtn" id="proofopen" data-key=key.clone()
                title="Shows the mate of every move the proof has, also of those that are not in the tree">"Open the proof"</button>" "
        }
    });
    let size = match f.bytes {
        0 => String::new(),
        b if b < 100_000 => format!("{:.1} kB", b as f64 / 1e3),
        b => format!("{:.1} MB", b as f64 / 1e6),
    };
    // One line below the board: the count is on the proof's own page.
    let covers = (f.positions > 0 && above.is_none()).then(|| format!("{} positions", crate::format::thousands(f.positions)));
    let about = [covers, (!size.is_empty()).then_some(size)].into_iter().flatten().collect::<Vec<_>>().join(", ");
    Some(view! {
        <p class="reqrow" id="proofget">
            <a class="reqbtn" href=format!("/atomicdb/api/proof?key={key}") download=""
                title="The provari proof, as it was uploaded (.pvr). You can check it on your own computer with provari">"Download the proof"</a>" "
            {open}
            <span class="dim" style="font-size:.8rem">{from}{about}</span>
        </p>
    })
}

#[derive(serde::Serialize)]
struct PlayRow<'a> {
    uci: &'a str,
    key: &'a str,
    url: String,
    score: Option<i32>,
}

#[derive(serde::Serialize)]
struct PlayLine<'a> {
    /// The arrow's move goes back to a position of the line: the walk stops.
    repeats: bool,
    key: &'a str,
    open: bool,
    best: Option<&'a str>,
    rows: Vec<PlayRow<'a>>,
}

fn fen_box(fen: &str) -> impl IntoView + use<> {
    view! {
        <form class="fenbox fenbox-here" method="post" action="/atomicdb/fen/">
            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
            <input name="fen" value=fen.to_string() spellcheck="false" autocomplete="off"
                aria-label="FEN of this position. Edit it, or paste another FEN or a PGN, to go there"
                title="Edit this FEN, or paste another FEN or a PGN, to go there"/>
            <button class="reqbtn">"Go"</button>
            <button type="button" class="reqbtn ghost fen-icon fen-copy" id="fen-copy" aria-label="Copy this FEN" title="Copy this FEN"
                inner_html=FEN_COPY_ICONS>
            </button>
            <a class="reqbtn ghost fen-icon fen-lichess" id="fen-lichess" href=lichess_analysis(fen) target="_blank" rel="noopener"
                aria-label="Open this position on lichess" title="Open this position on the lichess atomic analysis board"
                inner_html=LICHESS_ICON>
            </a>
        </form>
    }
}

/// The signed-in visitor's part of an explorer page.
#[derive(Clone, Debug, Default)]
pub struct Viewer {
    pub v: ViewerExplorer,
    pub name: String,
    pub staff: bool,
    /// The receipt of a queue button (`views._queue_receipt`) and the task
    /// its Undo puts back.
    pub receipt: Option<(String, Option<String>)>,
}

/// Render the explorer of one position reached by `route`, as an anonymous
/// visitor sees it.
pub fn render(e: ExplorerView, route: &[String]) -> Page {
    Owner::new().with(|| render_inner(e, route, None, Answers::default()))
}

/// The same page for a signed-in visitor.
pub fn render_for(e: ExplorerView, route: &[String], viewer: Option<&Viewer>) -> Page {
    Owner::new().with(|| render_inner(e, route, viewer, Answers::default()))
}

/// What the forms above the board answered: `?suggested=` (a name) and
/// `?described=` (a description), the redirects of `suggest/<key>/` and
/// `describe/<key>/`.
#[derive(Clone, Copy, Default)]
pub struct Answers<'a> {
    pub suggested: &'a str,
    pub described: &'a str,
}

/// The page with those answers.
pub fn render_full(e: ExplorerView, route: &[String], viewer: Option<&Viewer>, answers: Answers<'_>) -> Page {
    Owner::new().with(|| render_inner(e, route, viewer, answers))
}

/// Which request row the explorer offers on a position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestOffer {
    Nothing,
    /// The whole row: "Request <budget>", "Request N unanalysed", "Verify PV".
    Full,
    /// Only "Request N unanalysed" (seaside_cliff, 2-Dec-2026).
    UnexploredOnly,
}

/// The request row of a position with `unexplored` unsearched replies.
///
/// An open position has the whole row.  So has a win proven with no mate
/// distance (owner, 1-Dec-2026: a tablebase line, or a closure standing on
/// one), so a proven mate line can still measure it.  A position proven
/// lost for its side to move offers a signed-in visitor only "Request N
/// unanalysed" (seaside_cliff, 2-Dec-2026): it searches the defences no
/// engine has looked at, so each gets its own mate distance, for picking a
/// practical defence or studying how the mate goes; the position itself is
/// never searched again.
/// The tooltip of the "Improve mate distance" button.
pub const IMPROVE_TITLE: &str = "Queues one more engine search of this solved position. It finds a forced mate line and its distance, or a shorter one than the current distance; a proven line replaces the distance, the result never changes. This uses the volunteers' fleet time: use it where a mate distance matters.";

/// Where the "Improve mate distance" button shows (owner, 1-Dec-2026): a
/// proven win, not terminal, not a tablebase closure (the tables' own answer,
/// with nothing to search), with a mate distance a search could shorten or
/// with none yet (Eclipsia, 3-Dec-2026: a MINIMAX win standing on tablebase
/// children, which a proven mate line can give a distance).  Not on a mate on
/// the next move, which nothing can shorten (celierra, 29-Dec-2026).
pub fn improvable(p: &PositionView) -> bool {
    matches!(p.status, Status::WhiteWin | Status::BlackWin)
        && p.mate_in.is_none_or(|m| m > 2)
        && !matches!(p.closure.as_deref(), Some("TERMINAL") | Some("TB"))
}

pub fn request_offer(p: &PositionView, unexplored: u32, signed_in: bool) -> RequestOffer {
    let terminal = p.closure.as_deref() == Some("TERMINAL");
    let unmeasured = matches!(p.status, Status::WhiteWin | Status::BlackWin) && p.mate_in.is_none() && !terminal;
    if p.status == Status::Unknown || unmeasured {
        return RequestOffer::Full;
    }
    let lost_to_move = p.status == Status::win_for(!p.white_to_move());
    if lost_to_move && !terminal && unexplored > 0 && signed_in {
        return RequestOffer::UnexploredOnly;
    }
    RequestOffer::Nothing
}

/// What the big button of an open position searches: with Black to move
/// every open reply, since a win has to answer them all, and with White to
/// move the three best moves (vote of 30-Dec-2026).  None with White to move
/// while no move has a value: "Search" comes first there.
///
/// It says how many moves and how deep (Max, cz_eclipsia; yes of
/// jean_heibig, 1-Jan-2027): the new ones first, at `first` nodes, then those
/// with less than 64M, then those with less than 128M.  Deeper searches are
/// picked on purpose, in the table: until then a click on three moves with
/// 128M was three searches of 512M.
fn main_pick(white: bool, rows: &[ChildRow], offtree: &[LegalMove], first: u64) -> Option<BigButton> {
    use super::viewer::{LADDER, MULTI_REQUEST_CAP, short_nodes};
    const TOP: usize = 3;
    let open: Vec<_> = rows.iter().filter(|r| r.status == Status::Unknown && !r.blocked && !r.outside).collect();
    if white && !open.iter().any(|r| r.score.is_some()) {
        return None;
    }
    // Each move with its deepest search (none: new) and whether one waits.
    let searched = |r: &ChildRow| (!r.unexplored).then(|| r.searched_nodes.unwrap_or(0));
    let mut moves: Vec<(&str, Option<u64>, bool)> = open.iter().map(|r| (r.uci.as_str(), searched(r), r.pending.is_some())).collect();
    moves.extend(offtree.iter().map(|m| (m.uci.as_str(), None, false)));
    let n = moves.len();
    if n == 0 {
        return None;
    }
    if white {
        moves.truncate(TOP);
    }
    let free = |want: &dyn Fn(Option<u64>) -> bool| -> Vec<String> {
        moves.iter().filter(|(_, s, waits)| !waits && want(*s)).map(|(m, ..)| m.to_string()).collect()
    };
    // A search of 64M can end a little short of it.
    let below = |rung: u64| move |s: Option<u64>| s.is_some_and(|s| s < rung / 100 * 98);
    let (new, small, half) = (free(&|s| s.is_none()), free(&below(LADDER[0])), free(&below(LADDER[1])));
    let (picked, nodes, is_new) = match (new.is_empty(), small.is_empty()) {
        (false, _) => (new, first, true),
        (true, false) => (small, LADDER[0], false),
        (true, true) => (half, LADDER[1], false),
    };
    let cap = MULTI_REQUEST_CAP as usize;
    let (kind, what) = if is_new {
        (" new", "Queues the first engine search of each of these moves, from the top of the table".to_string())
    } else {
        ("", format!("Each of these moves has a smaller search. Queues one of {} nodes for each", short_nodes(nodes)))
    };
    let words = match picked.len() {
        0 if moves.iter().any(|m| m.2) => "In the queue".to_string(),
        0 if n > moves.len() => format!("Top {} searched", moves.len()),
        0 => "All searched".into(),
        1 => format!("Search 1{kind} move \u{b7} {}", short_nodes(nodes)),
        k if k > cap => format!("Search {cap} of {k}{kind} moves \u{b7} {}", short_nodes(nodes)),
        k => format!("Search {k}{kind} moves \u{b7} {}", short_nodes(nodes)),
    };
    let title = if picked.is_empty() { "For a deeper search, tick moves in the table and pick the size".into() } else { what };
    let nodes = if is_new || picked.is_empty() { 0 } else { nodes };
    let moves = picked.into_iter().take(cap).collect();
    Some(BigButton { words, title, moves, nodes })
}

/// The pieces on the board of a FEN.
fn men(fen: &str) -> u32 {
    fen.split(' ').next().unwrap_or_default().chars().filter(char::is_ascii_alphabetic).count() as u32
}

fn render_inner(e: ExplorerView, route: &[String], viewer: Option<&Viewer>, answers: Answers<'_>) -> Page {
    let p = e.pos.clone();
    let white = p.white_to_move();
    let stm: &'static str = if white { "w" } else { "b" };
    let win = Status::win_for(white);
    let open = p.status == Status::Unknown;
    let play = play_param(route);
    let route_str = route.join(",");
    let in_tree: std::collections::HashSet<&str> = e.rows.iter().map(|r| r.uci.as_str()).collect();
    let offtree: Vec<LegalMove> = e.legal.iter().filter(|m| !in_tree.contains(m.uci.as_str())).cloned().collect();
    let terminal = p.closure.as_deref() == Some("TERMINAL");

    let title = match &e.opening {
        Some(o) => format!("{} \u{b7} AtomicDB explorer", o.name),
        None => "AtomicDB explorer".to_string(),
    };
    let mut description = match &e.opening {
        Some(o) => format!("{}, an Atomic Chess opening", o.name),
        None => "An Atomic Chess position".to_string(),
    };
    match p.status {
        Status::WhiteWin => description.push_str(": White wins"),
        Status::BlackWin => description.push_str(": Black wins"),
        Status::Draw => description.push_str(": a draw"),
        Status::Unknown => {
            if let Some(s) = p.score {
                description.push_str(&format!(", eval {} for {}", cp_signed(s), stm_name(white)));
            }
        }
    }
    description.push_str(", in AtomicDB's opening tree, with engine analysis and every move from here.");

    let playline = PlayLine {
        repeats: e.rows.iter().any(|r| r.blocked && Some(r.uci.as_str()) == p.best_move.as_deref()),
        key: &p.key,
        open,
        best: p.best_move.as_deref(),
        rows: e
            .rows
            .iter()
            .filter(|r| !r.blocked && !r.outside)
            .map(|r| {
                let mut rr = route.to_vec();
                rr.push(r.uci.clone());
                PlayRow { uci: &r.uci, key: &r.key, url: format!("/atomicdb/explore/{}/?play={}", r.key, play_param(&rr)), score: r.score }
            })
            .collect(),
    };
    let ahead = playline.rows.iter().find(|r| Some(r.uci) == playline.best).map(|r| r.url.clone());
    let ahead = ahead.or_else(|| e.best_line.first().map(|s| s.url.clone()));
    let playline_json = serde_json::to_string(&playline).unwrap_or_default();

    // Signed in, the moves that are not in the tree yet count too: the click
    // adds them (seaside_cliff, 26-Dec-2026).
    let unexplored = e.request.unexplored_count + if viewer.is_some() { offtree.len() as u32 } else { 0 };
    let offer = request_offer(&p, unexplored, viewer.is_some());
    // In the request row, or by itself where there is none.
    let proof_row = viewer.is_some() && !terminal;
    let request = (offer != RequestOffer::Nothing).then(|| {
        let props = RequestProps {
            key: p.key.clone(),
            fen: p.fen.clone(),
            visits: p.visits,
            status: p.status.v1().to_string(),
            exhausted: e.request.frontier_exhausted,
            due_label: e.request.due_label.clone(),
            due_nodes: 0,
            subtree_cap: e.request.subtree_cap,
            unexplored,
            pv_verify: !e.request.pv_verify_lines.is_empty(),
            pv_lines: e.request.pv_verify_lines.clone(),
            pv_losses: e.request.pv_verify_losses.clone(),
            live: e.live.as_ref().map(|l| (l.text.clone(), l.chip.clone())),
            depth: viewer.and_then(|v| super::viewer::depth_props(&v.v, open, e.request.subtree_cap)),
            unexplored_only: offer == RequestOffer::UnexploredOnly,
            unanalysed_limit: viewer.and_then(|v| v.v.unanalysed),
            // "Add all replies" (jean_heibig, 22-Dec-2026): a proof needs
            // every Black reply, so it is offered with Black to move.
            add_missing: if white || !open || viewer.is_none() { 0 } else { offtree.len() },
            proof: proof_row,
            sweep: open && viewer.is_some() && line_sweeps(),
            all: viewer.filter(|_| open).and_then(|v| main_pick(white, &e.rows, &offtree, super::viewer::first_size(&v.v, men(&p.fen)))),
        };
        view! { <RequestRow props=props/> }
    });
    // Where a queue button comes back to: this page, with its route.
    let back = if play.is_empty() { format!("/atomicdb/explore/{}/", p.key) } else { format!("/atomicdb/explore/{}/?play={play}", p.key) };
    let own_row = viewer.filter(|_| open).and_then(|v| v.v.own.as_ref()).map(|own| super::viewer::own_request_row(own, &back));
    let follow = viewer.map(|v| super::viewer::follow_button(&p.key, &play, &back, v.v.following));
    let receipt = viewer.and_then(|v| v.receipt.as_ref()).map(|(text, undo)| super::viewer::receipt(text, undo.as_deref(), &back));
    // The "improve distance" request (owner, 1-Dec-2026): on a win that
    // already has a mate distance, a signed-in visitor may ask for one more
    // search looking for a faster forced mate; on a win with no distance yet
    // (Eclipsia, 3-Dec-2026), for a forced mate line that gives it one
    // ([`improvable`]).  The writer honours it only
    // with its switch on (`--improve-distance`); off, the answer is
    // "already solved".
    let improve = viewer.filter(|_| improvable(&p)).map(|v| {
        // The size: a search here does not stop at a mate (celierra,
        // 29-Dec-2026, got 512M without knowing it).
        let size = if v.v.improve > 0 { format!("{} nodes", human(v.v.improve)) } else { "uses fleet time".into() };
        view! {
            <form class="reqrow improve-distance" method="post" action=format!("/atomicdb/request/{}/", p.key)>
                <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                <input type="hidden" name="improve" value="1"/>
                <input type="hidden" name="back" value=back.clone()/>
                <button type="submit" class="reqbtn" title=IMPROVE_TITLE>"Improve mate distance"</button>
                " "<span class="dim">{size}</span>
            </form>
        }
    });
    // v1 `multi_request`: a signed-in visitor on an open position; on a
    // solved one the browser's setting decides.
    let ticks = match (viewer.is_some(), open) {
        (true, true) => Ticks::Open,
        (true, false) if !terminal => Ticks::Setting,
        _ => Ticks::None,
    };
    let multi_bar = (ticks != Ticks::None).then(|| super::viewer::multi_bar(&p.key, &p.fen, viewer.map(|v| &v.v), !open));

    let stats_title = "searched = an engine looked at that move itself \u{b7} from lines only = the value was seeded from an engine line through here, and every pass seeds the top moves it reports, so they pile up over passes \u{b7} queued = analysis already requested and waiting";
    let summary = (!p.moves_summary.is_empty()).then(|| {
        view! { " \u{b7} "<span class="moves-summary" title=stats_title>{format!("moves {}", p.moves_summary)}</span> }
    });
    let raw = raw_output(&p.analysis);

    // bmanbj: "sort by entropy" from the side to move: the attacker wants
    // the cheapest proof first, the defender the hardest (no estimate first).
    let entropy_sort = if e.entropy_attacker == Some(false) { "desc" } else { "asc" };
    let best = best_open(&e.rows);
    let rows_view = if terminal {
        view! { <tr><td colspan="7" class="dim">"Terminal position: the game ended here."</td></tr> }.into_any()
    } else {
        let tree = e
            .rows
            .iter()
            .cloned()
            .map(|r| mark_shallow(r, &p.analysis))
            .map(|r| tree_row(r, win, stm, route, ticks, p.limit.as_ref(), best, &p.key))
            .collect_view();
        let off = offtree.into_iter().map(|m| offtree_row(m, &p.key, &route_str, ticks, stm, p.limit.as_ref())).collect_view();
        view! { {tree}{off} }.into_any()
    };

    let notes = e.notes.as_ref();
    let map_play = route_str.clone();
    // A bar in every row says nothing when all of them are as long.
    let bars: Vec<u32> =
        e.rows.iter().filter(|r| r.status == Status::Unknown && r.score.is_some()).map(|r| best_bar(r, win, best)).collect();
    let flat = bars.iter().all(|&b| b >= 97);
    let board_props = BoardData {
        key: p.key.clone(),
        fen: p.fen.clone(),
        turn: (if white { "white" } else { "black" }).to_string(),
        best_move: p.best_move.clone().unwrap_or_default(),
        play: route_str.clone(),
        legal: e.legal.iter().map(|m| m.uci.clone()).collect(),
    };
    let body = view! {
        <div class="cols">
            <div class="board-col">
                <div class="name-row">
                    {opening_title(&e)}
                    {follow}
                    {pos_tools(&e, &play, viewer.and_then(|v| v.v.suggestion.clone()), viewer.and_then(|v| v.v.description.clone()), answers)}
                </div>
                {thanks(answers)}
                {opening_by(&e)}
                {e.description.as_ref().map(opening_about)}
                {notes.filter(|_| e.opening.is_some()).and_then(super::notes::kind)}
                <div class="board-keep">
                    <div class="board-row">
                        <span class="evalbar" aria-hidden="true"><span style=format!("height:{}%", white_share(&p))></span></span>
                        <Board props=board_props/>
                    </div>
                    {line_strip(&e, ahead)}
                </div>
                <noscript><p class="dim">"Enable JavaScript for the interactive board; legal moves remain available in the move table."</p></noscript>
                <div class="pos-actions">
                    {request}
                    <div class="reqrow playrow" id="playrow" hidden=true>
                        <button type="button" class="reqbtn" id="play-best" title="Step forward along the best stored move at each position, the move the arrow shows">"Best line"</button>
                        <button type="button" class="reqbtn ghost" id="play-random" title="Step forward along a random stored move at each position, among those within 30cp of the best">"Random line"</button>
                        <button type="button" class="reqbtn" id="fen-open" aria-expanded="false" aria-controls="fen-here">"FEN"</button>
                        <span class="keys-hint">{super::help("Keyboard shortcuts", view! {
                            <p><kbd data-key-of="before">"\u{2190}"</kbd>" "<kbd data-key-of="after">"\u{2192}"</kbd>" back and forward"</p>
                            <p><kbd data-key-of="back">"J"</kbd>" one move back"</p>
                            <p><kbd data-key-of="best">"L"</kbd>" play the arrow's move"</p>
                            <p><kbd data-key-of="down">"K"</kbd>" "<kbd data-key-of="up">"I"</kbd>" arrow down and up the table"</p>
                            <p><kbd data-key-of="source">"G"</kbd>" go to where the eval of the arrow's move comes from"</p>
                            <p><kbd data-key-of="flip">"F"</kbd>" flip the board"</p>
                            {open.then(|| view! {
                                <p><kbd data-key-of="request">"Q"</kbd>" search this position"</p>
                                <p><kbd data-key-of="unanalysed">"U"</kbd>" request unanalysed"</p>
                                <p><kbd data-key-of="verify">"V"</kbd>" verify PV"</p>
                                <p><kbd data-key-of="sweep">"S"</kbd>" open the line sweep"</p>
                            })}
                            <p><kbd>"Esc"</kbd>" stop the line"</p>
                            <p><button type="button" id="keysedit" data-keysedit>"change keys"</button></p>
                        })}</span>
                        <span class="reqnote" id="playnote" hidden=true></span>
                    </div>
                    <div class="fen-here" id="fen-here">{fen_box(&p.fen)}</div>
                </div>
                {notes.and_then(|n| super::notes::ask(n, &p.key, &back, viewer.map(|v| v.name.as_str())))}
                {own_row}
                {receipt}
                {(prove_here().is_some() || search_on_page().is_some()).then(|| {
                    let offer = |web| search_offer(&p, web, &e.request.due_label, e.request.frontier_exhausted, viewer.is_some());
                    browser_line(&p, prove_here(), search_on_page().and_then(offer), viewer.is_some(), prove_next())
                })}
                {open.then(|| view! { <p class="dim under-text pos-small" id="cascade" hidden=true></p> })}
                {proof_link(&e)}
                {improve}
                <script type="application/json" id="atomicdb-playline" inner_html=json_script(&playline_json)></script>
                {(proof_row && offer == RequestOffer::Nothing).then(|| crate::islands::request::proof_box(&p.fen))}
                <p class="dim under-text pos-small">
                    {format!("visits {} \u{b7} nodes {} \u{b7} {}", p.visits, human(p.nodes_invested), seconds(p.time_invested))}{summary}
                </p>
                {raw}
            </div>
            <div class="moves-panel">
                {hero(&e, &play)}
                {notes.and_then(super::notes::levels)}
                {held_note(&p)}
                <h2 class="visually-hidden" id="moves-heading">"Moves"</h2>
                <style inner_html=EST_COL_CSS></style>
                {(!terminal).then(|| view! {
                    <div class="moves-tabs" role="group" aria-label="Moves or map">
                        <button type="button" data-movestab="list" aria-pressed="true">"Moves"</button>
                        <button type="button" data-movestab="map" aria-pressed="false">"Map"</button>
                    </div>
                    <div class="cq" data-conquest=p.key.clone() data-play=map_play></div>
                })}
                <div class="table-scroll movecols">
                    <table class=flat.then_some("flat-bars") aria-labelledby="moves-heading" data-entropy-sort=entropy_sort data-open=open.then_some("1")>
                        <tbody>
                            <tr>
                                <th></th>
                                <th>"move"</th>
                                {col_head("eval", "eval", None)}
                                {col_head("pn / dn", "pndn", Some("Estimated proof / disproof effort for the active campaign. Not a probability."))}
                                {col_head_class("entropy", "estproof", Some(EST_PROOF_NOTE), Some("estcol"))}
                                {col_head_class("depth", "depth", Some("The node budget of the deepest search each move's position has had, a dash where none has yet. Hover a cell for its visits."), Some("depthcol"))}
                                {col_head_class("solved by", "how", Some("How each solved move was solved: a proof, a mate an engine found, its own moves, or a tablebase."), Some("howcol"))}
                            </tr>
                            {rows_view}
                        </tbody>
                    </table>
                </div>
                {multi_bar}
                {notes.and_then(|n| super::notes::list(n, &p.key, &back, viewer.map(|v| (v.name.as_str(), v.staff))))}
            </div>
        </div>
    };
    Page {
        meta: Meta {
            title,
            description: Some(description),
            canonical: Some(format!("/atomicdb/explore/{}/", p.key)),
            islands: true,
            ..Default::default()
        },
        main_class: "pos-page",
        body: body.to_html(),
        // multiselect.js for every signed-in visitor, not only on an open
        // position: the in-place navigation (explore-nav.js) can move from a
        // closed position to an open one, whose bar must then come to life.
        // On a page without a bar it does nothing.  proof-upload.js and
        // line-sweep.js the same.
        scripts: {
            let mut s = if viewer.is_some() {
                vec!["explore.js", "explore-nav.js", "multiselect.js", "proof-upload.js", "line-sweep.js", "conquest.js"]
            } else {
                vec!["explore.js", "explore-nav.js", "conquest.js"]
            };
            // For everybody, on every page: the next one may have a proof.
            s.push("proof-open.js");
            if search_on_page().is_some() && viewer.is_some() {
                s.push("search-here.js");
            }
            if prove_here().is_some() || search_on_page().is_some() {
                s.push("prove-here.js");
            }
            // With the notes on, the next position may take one.
            if super::notes::on() {
                s.push("notes.js");
            }
            // After the others: it takes the page as they left it.
            if super::shell::phone_app() != super::shell::PhoneApp::Off {
                s.push("phone.js");
            }
            s
        },
    }
}

/// A program that the position page may run in the browser (jean_heibig and
/// Max, 29-Dec-2026): where its build is served, and the megabytes a first
/// visit downloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InBrowser {
    pub base: String,
    pub megabytes: u32,
}

impl InBrowser {
    /// `/atomicdb/engines/provari-web/0.10.0/ 70`.
    fn parse(v: &str) -> Option<InBrowser> {
        let (base, mb) = v.trim().split_once(' ')?;
        let ours = base.starts_with("/atomicdb/") && base.ends_with('/') && !base.contains("..");
        ours.then_some(())?;
        Some(InBrowser { base: base.into(), megabytes: mb.trim().parse().ok()? })
    }

    fn switch(name: &str) -> Option<InBrowser> {
        std::env::var(name).ok().and_then(|v| InBrowser::parse(&v))
    }
}

/// provari, "Prove here" (`AV2_PROVE_HERE`): the server's own switch, read once.
pub fn prove_here() -> Option<&'static InBrowser> {
    static ON: std::sync::OnceLock<Option<InBrowser>> = std::sync::OnceLock::new();
    ON.get_or_init(|| InBrowser::switch("AV2_PROVE_HERE")).as_ref()
}

/// The workers' engine, "Search here" (`AV2_SEARCH_HERE`).
pub fn search_here() -> Option<&'static InBrowser> {
    static ON: std::sync::OnceLock<Option<InBrowser>> = std::sync::OnceLock::new();
    ON.get_or_init(|| InBrowser::switch("AV2_SEARCH_HERE")).as_ref()
}

/// "Search here" stands on the position page too (`AV2_SEARCH_ON_PAGE=1`).  Off
/// until the admins say yes to one more button there (30-Dec-2026); the worker
/// of the page "Run a worker" does not need it.
fn search_on_page() -> Option<&'static InBrowser> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    search_here().filter(|_| switched_on(&ON, "AV2_SEARCH_ON_PAGE"))
}

fn switched_on(once: &std::sync::OnceLock<bool>, name: &str) -> bool {
    *once.get_or_init(|| std::env::var(name).is_ok_and(|v| v == "1"))
}

/// After a proof the line offers the next shown win (`AV2_PROVE_NEXT=1`, for a
/// site that hands them out: `AV2_PROVE_WINS`, av2-server's `api/wins.rs`).
/// Its own switch, for the same reason as `AV2_SEARCH_ON_PAGE`.
pub fn prove_next() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    switched_on(&ON, "AV2_PROVE_NEXT")
}

/// The engine and the size of its search, where "Search here" is offered:
/// signed in, on an open position whose own search comes next (after the 2B
/// one a request searches the lines below).  With six men or fewer the engine
/// needs the tables, which a browser does not have.
fn search_offer<'a>(p: &PositionView, web: &'a InBrowser, due: &'a str, exhausted: bool, signed: bool) -> Option<(&'a InBrowser, &'a str)> {
    let men = p.fen.split(' ').next().unwrap_or("").chars().filter(char::is_ascii_alphabetic).count();
    let own = !exhausted && !due.is_empty() && due != crate::format::budget_label(super::viewer::SUBTREE_REQUEST_NODES);
    (signed && p.status == Status::Unknown && own && men > 6).then_some((web, due))
}

/// The line under the buttons for what runs in the browser: empty and hidden,
/// prove-here.js fills it.  It is there on a solved position too, where it
/// only says how the search of another one goes.
fn browser_line(
    p: &PositionView,
    prove: Option<&InBrowser>,
    engine: Option<(&InBrowser, &str)>,
    signed: bool,
    next: bool,
) -> impl IntoView + use<> {
    // The side the eval prefers, White when it prefers none.
    let black = p.score.is_some_and(|s| (s < 0) == p.white_to_move() && s != 0);
    view! {
        <div class="provehere" id="provehere" hidden=true
            data-key=p.key.clone() data-fen=p.fen.clone() data-open=(p.status == Status::Unknown).then_some("1")
            data-attacker=if black { "black" } else { "white" } data-signed=signed.then_some("1")
            data-base=prove.map(|w| w.base.clone()) data-mb=prove.map(|w| w.megabytes.to_string())
            data-engine=engine.map(|(w, _)| w.base.clone()) data-emb=engine.map(|(w, _)| w.megabytes.to_string())
            data-search=engine.map(|(_, depth)| depth.to_string()) data-next=(signed && next).then_some("1")></div>
    }
}

/// Line sweeps are on: the server's own switch (`AV2_LINE_SWEEP=1`,
/// av2-server's `api/line_sweep.rs`), read once.
pub fn line_sweeps() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("AV2_LINE_SWEEP").is_ok_and(|v| v == "1"))
}

#[cfg(test)]
mod row_chip_tests {
    use super::*;

    #[test]
    fn a_number_of_a_very_short_search_wears_a_tilde() {
        let raw = |nodes: u64| crate::read::RawLine {
            raw: format!("info depth 4 seldepth 6 multipv 2 score cp 872 nodes {nodes} nps 1 pv d6c6 c2c4"),
            prior: false,
            net: None,
            divided: None,
        };
        let row = ChildRow { uci: "d6c6".into(), score: Some(872), claim: Some("from engine line 2".into()), ..Default::default() };
        let html = |r: ChildRow| tree_row(r, Status::BlackWin, "b", &[], Ticks::None, None, None, "k").to_html().replace("<!>", "");
        let short = html(mark_shallow(row.clone(), &[raw(1853)]));
        assert!(short.contains(">~<span data-cp=\"872\"") && short.contains("only 1853 nodes, at depth 4. from engine line 2"), "{short}");
        assert!(!html(mark_shallow(row.clone(), &[raw(128_000_000)])).contains('~'));
        // Another search's number, or a move searched itself, stays as it was.
        assert!(!mark_shallow(ChildRow { score: Some(900), ..row.clone() }, &[raw(1853)]).shallow);
        assert!(!mark_shallow(ChildRow { claim: None, ..row.clone() }, &[raw(1853)]).shallow);
        // The table shows an old net's +8.72 as +7.27.
        let old = [crate::read::RawLine { divided: Some(120), ..raw(1853) }];
        assert!(mark_shallow(ChildRow { score: Some(727), ..row.clone() }, &old).shallow && !mark_shallow(row, &old).shallow);
    }

    #[test]
    fn a_quick_look_says_how_short_it_was_and_its_mate_wears_a_question_mark() {
        let html = |look: i32, stm: &'static str| {
            let r = ChildRow { uci: "d6c6".into(), look: Some(look), est_bits: Some(20.0), est_estimate: true, ..Default::default() };
            tree_row(r, Status::WhiteWin, stm, &[], Ticks::None, None, None, "k").to_html().replace("<!>", "")
        };
        let h = html(-544, "b");
        assert!(h.contains("><span data-cp=\"-544\" data-stm=\"b\"") && !h.contains("data-fold"), "{h}");
        assert!(!h.contains('~') && h.contains(">10k</td>") && !h.contains("data-est="), "no entropy that does not know the look: {h}");
        // White mates in 5, seen from Black's side to move and from White's.
        let h = html(-9_995, "b");
        assert!(!h.contains('~') && h.contains("data-orig=\"-M5?\"") && h.contains("data-white=\"M5?\""), "{h}");
        let h = html(9_995, "w");
        assert!(h.contains("data-orig=\"M5?\"") && h.contains("data-white=\"M5?\""), "{h}");
        let h = html(9_995, "b");
        assert!(h.contains("data-orig=\"M5?\"") && h.contains("data-white=\"-M5?\""), "{h}");
    }

    #[test]
    fn the_raw_output_names_the_net_of_each_pass() {
        let line = |raw: &str, prior: bool, net: Option<&str>| crate::read::RawLine {
            raw: raw.into(),
            prior,
            net: net.map(Into::into),
            divided: None,
        };
        let html = |l: &[crate::read::RawLine]| raw_output(l).map(|v| v.to_html().replace("<!>", "")).unwrap_or_default();
        let (new, old) = (Some("atomic-a3e16ec61fc6.nnue"), Some("atomic-ft5-0p8B.nnue"));
        let h = html(&[line("one", false, new), line("two", false, new), line("three", true, old), line("four", true, old)]);
        let at = |w: &str| h.find(w).unwrap_or_else(|| panic!("{w} in {h}"));
        assert!(at("# new net (Atomic-Stockfish + atomic-a3e16ec61fc6.nnue)") < at("one") && at("two") < at("earlier wider pass"));
        assert!(at("earlier wider pass") < at("# old net (Atomic-Stockfish + atomic-ft5-0p8B.nnue)") && at("# old net") < at("three"));
        assert_eq!(h.matches("rawnet").count(), 2);
        // An engine we do not know: the lines alone.
        assert!(!html(&[line("one", false, None)]).contains("rawnet"));
        assert!(html(&[]).is_empty());
    }

    /// v1 `ReturningLineChipTests` / `_with_pending_marks` markup: the
    /// returning chip says where the line comes back and who leaves it; an
    /// open claim wears its mark; a blocked row has no link.
    #[test]
    fn the_returning_chip_and_the_claim_mark() {
        let r = ChildRow {
            uci: "h6g5".into(),
            san: "Bg5".into(),
            key: "k".into(),
            score: Some(29),
            returns: true,
            line_value: Some(29),
            returning: Some(ReturningChip {
                lead: "\u{2026}".into(),
                short_san: "Bf8 Bh6 Be7".into(),
                short_uci: "e7f8 g5h6 f8e7".into(),
                full_san: "\u{2026}Bf8 Bh6 Be7".into(),
                plies: 3,
                exit: Some(("White".into(), "O-O".into(), "+0.29".into())),
            }),
            claim_mark: Some(("unconfirmed mate".into(), "a worker reported a forced mate".into())),
            ..Default::default()
        };
        let html = tree_row(r.clone(), Status::WhiteWin, "w", &[], Ticks::None, None, None, "k").to_html();
        assert!(html.contains("class=\"backed-mark line-returns\""), "{html}");
        assert!(html.contains("best way to avoid going back is O-O (+0.29 for White), so here the move is worth 29"), "{html}");
        assert!(html.contains("data-uci=\"e7f8 g5h6 f8e7\""), "{html}");
        assert!(html.contains("in 3"), "{html}");
        assert!(html.contains("claim-mark") && html.contains("unconfirmed mate"), "{html}");
        assert!(html.contains("href=\"/atomicdb/explore/k/"), "{html}");
        // A move back onto the visitor's line: its stored value, a mark, no link.
        let blocked = ChildRow { returns: false, blocked: true, score: Some(1023), ..r };
        let html = tree_row(blocked, Status::WhiteWin, "w", &[], Ticks::None, None, None, "k").to_html();
        assert!(html.contains("on your line") && html.contains("data-cp=\"1023\""), "{html}");
        assert!(!html.contains("href=\"/atomicdb/explore/k/"), "{html}");
    }

    /// midbored, 16-Dec-2026: a proven row's label is from the side to move,
    /// like the cp, and also carries its label from White's side for the
    /// Pawns setting, which turns the cp to White's side.
    #[test]
    fn proven_labels_also_carry_whites_side() {
        let r = ChildRow {
            uci: "e7e5".into(),
            san: "e5".into(),
            key: "k".into(),
            status: Status::BlackWin,
            mate_plies: Some(5),
            closure: Some("MATE_PV".into()),
            ..Default::default()
        };
        // The same words with either side to move.
        for (win, stm) in [(Status::BlackWin, "b"), (Status::WhiteWin, "w")] {
            let html = tree_row(r.clone(), win, stm, &[], Ticks::None, None, None, "k").to_html();
            assert!(html.contains("class=\"ev-proven\">\u{2212}M3</strong>"), "{html}");
        }
        // A tablebase win for White without a distance.
        let tb = ChildRow { status: Status::WhiteWin, mate_plies: None, closure: Some("TB".into()), ..r };
        let html = tree_row(tb, Status::BlackWin, "b", &[], Ticks::None, None, None, "k").to_html();
        assert!(html.contains("class=\"ev-proven\">White wins</strong>"), "{html}");
    }
}

#[cfg(test)]
mod est_proof_tests {
    use super::*;

    /// The display-only entropy column: a header with its tooltip, the
    /// row's node count with the entropy in its title, `∞` when no proof is
    /// expected, a dash without a campaign.
    #[test]
    fn the_column_shows_the_estimate() {
        let r = ChildRow {
            uci: "e2e4".into(),
            san: "e4".into(),
            key: "k".into(),
            score: Some(1_000),
            est_bits: Some(40.0),
            ..Default::default()
        };
        let html = tree_row(r.clone(), Status::WhiteWin, "w", &[], Ticks::None, None, None, "k").to_html();
        assert!(html.contains("class=\"dim estproof estcol\""), "{html}");
        assert!(html.contains(">12.04</td>"), "{html}");
        assert!(html.contains("entropy 40.000 bits"), "{html}");
        let inf = ChildRow { est_bits: Some(f64::INFINITY), ..r.clone() };
        let html = tree_row(inf, Status::WhiteWin, "w", &[], Ticks::None, None, None, "k").to_html();
        assert!(html.contains(">\u{221e}</td>") && html.contains("no proof expected"), "{html}");
        let none = ChildRow { est_bits: None, ..r.clone() };
        let html = tree_row(none, Status::WhiteWin, "w", &[], Ticks::None, None, None, "k").to_html();
        assert!(html.contains("class=\"dim estproof estcol\">-</td>"), "{html}");
        // jean / bmanbj, 3-Dec: a value from an eval shows apart (~, muted
        // italic, its own tooltip) and sorts with the finite values by its
        // number.
        let guess = ChildRow { est_bits: Some(40.0), est_estimate: true, unexplored: true, ..r.clone() };
        let html = tree_row(guess, Status::WhiteWin, "w", &[], Ticks::None, None, None, "k").to_html();
        assert!(html.contains("est-guess") && html.contains("font-style:italic"), "{html}");
        assert!(html.contains(">~12.04</td>"), "{html}");
        assert!(html.contains("Estimate from this move's eval") && html.contains("counts toward the parent like any other"), "{html}");
        assert!(html.contains("data-est=\"40\"") && html.contains("data-est-guess=\"1\""), "{html}");
        // An infinite value is never shown as an estimate.
        let inf_guess = ChildRow { est_bits: Some(f64::INFINITY), est_estimate: true, ..r };
        let html = tree_row(inf_guess, Status::WhiteWin, "w", &[], Ticks::None, None, None, "k").to_html();
        assert!(!html.contains("est-guess") && !html.contains("data-est-guess") && html.contains("data-est=\"inf\""), "{html}");

        let pos2 = || PositionView { key: "a".repeat(64), fen: "4k3/8/8/8/8/8/8/R3K3 w - - 0 1".into(), ..Default::default() };
        let pos = pos2();
        let rows = vec![ChildRow { uci: "a1a8".into(), key: "k".into(), est_bits: Some(30.0), ..Default::default() }];
        let page = render_for(ExplorerView { pos: pos.clone(), rows: rows.clone(), ..Default::default() }, &[], None).body;
        // bmanbj: by entropy, the attacker sorts ascending, the defender
        // descending (the client-side sort reads the table's attribute).
        assert!(page.contains("data-entropy-sort=\"asc\""), "{page}");
        // The best move goes back to the line: nothing to follow, and why.
        assert!(page.contains("\"repeats\":false"), "{page}");
        let back = vec![ChildRow { blocked: true, ..rows[0].clone() }];
        let looped = PositionView { best_move: Some("a1a8".into()), ..pos.clone() };
        let looped = render_for(ExplorerView { pos: looped, rows: back, ..Default::default() }, &[], None).body;
        assert!(looped.contains("\"repeats\":true") && looped.contains("\"rows\":[]"), "{looped}");
        let defender = render_for(ExplorerView { pos, rows, entropy_attacker: Some(false), ..Default::default() }, &[], None).body;
        assert!(defender.contains("data-entropy-sort=\"desc\""), "{defender}");
        assert!(
            page.contains("entropy") && page.contains("#col-estproof") && page.contains("aria-label=\"About the entropy column\""),
            "{page}"
        );
        // jean: the entropy column sits in pn / dn's place, between eval
        // and depth, in the header as in the rows.
        let at = |s: &str| page.find(s).unwrap_or_else(|| panic!("{s} in {page}"));
        assert!(at("#col-pndn") < at("#col-estproof") && at("#col-estproof") < at("#col-depth"), "{page}");
        assert!(
            at("class=\"dim proofnums\"") < at("class=\"dim estproof estcol\"")
                && at("class=\"dim estproof estcol\"") < at("class=\"dim depthcol\""),
            "{page}"
        );
        assert!(page.contains("summed over Black's replies") && page.contains("positions in the finished proof"), "{page}");
        assert!(page.contains("data-est=\"30\""), "the sort compares the true entropy: {page}");
        // bmanbj / jean: two moves that show the same entropy (12.04) sort by
        // their true entropy; the title gives it precisely.  Each row also
        // carries its score, so by value equal scores sort by entropy.
        let near = |uci: &str, bits: f64, score: i32| ChildRow {
            uci: uci.into(),
            key: uci.into(),
            est_bits: Some(bits),
            score: Some(score),
            ..Default::default()
        };
        let tied = render_for(
            ExplorerView { pos: pos2(), rows: vec![near("a1a8", 40.0, 300), near("a1a7", 40.01, 250)], ..Default::default() },
            &[],
            None,
        )
        .body;
        assert_eq!(tied.matches(">12.04</td>").count(), 2, "both show 12.04: {tied}");
        assert!(tied.contains("data-est=\"40\"") && tied.contains("data-est=\"40.01\""), "{tied}");
        assert!(
            tied.contains("log10 nodes 12.041, entropy 40.000 bits") && tied.contains("log10 nodes 12.044, entropy 40.010 bits"),
            "{tied}"
        );
        assert!(tied.contains("data-score=\"300\"") && tied.contains("data-score=\"250\""), "{tied}");
        assert!(page.contains(">9.03</td>"), "{page}");
        // Hidden by default: pn / dn keeps the place unless Settings switch it.
        assert!(page.contains(".movecols table tr > .estcol{display:none}") && page.contains("data-proofcol"), "{page}");
        // depth is the 7th cell now: hidden by class, not by atomicdb.css's 6th-column rule.
        assert!(page.contains("[data-hidecols~=\"depth\"] .movecols table tr > .depthcol{display:none}"), "{page}");
    }

    /// math_god, 31-Dec-2026: how a move was solved, in a column of its own
    /// that is off until Settings switch it on.
    #[test]
    fn the_solved_by_column() {
        let row = |uci: &str, status, closure: &str| ChildRow {
            uci: uci.into(),
            key: uci.into(),
            status,
            closure: Some(closure.into()),
            ..Default::default()
        };
        let rows = vec![row("a1a8", Status::WhiteWin, "SOLVE"), row("a1a7", Status::BlackWin, "TB"), row("a1a6", Status::Unknown, "")];
        let pos = PositionView { key: "a".repeat(64), fen: "4k3/8/8/8/8/8/8/R3K3 w - - 0 1".into(), ..Default::default() };
        let page = render_for(ExplorerView { pos, rows, ..Default::default() }, &[], None).body.replace("<!>", "");
        for (words, n) in [("proof", 1), ("tablebase", 1), ("", 1)] {
            assert_eq!(page.matches(&format!("<td class=\"dim howcol\">{words}</td>")).count(), n, "{words}: {page}");
        }
        assert!(page.contains("> .howcol{display:none}:root[data-howcol]") && page.contains("#col-how"), "{page}");
    }
}

#[cfg(test)]
mod lost_to_move_tests {
    use super::*;

    /// Black to move, White mates in 12: lost for the side to move.
    #[test]
    fn a_held_eval_is_explained() {
        let mut e = ExplorerView {
            pos: PositionView {
                key: "a".repeat(64),
                fen: "4k3/8/8/8/8/8/8/R3K3 b - - 0 1".into(),
                score: Some(-1261),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(!render(e.clone(), &[]).body.contains("held-note"));
        e.pos.held = Some(crate::read::Held { replies: 27, best: Some(-1283) });
        let html = render(e.clone(), &[]).body;
        assert!(
            html.contains("27 moves have")
                && html.contains("that good for Black")
                && html.contains("data-cp=\"-1283\"")
                && html.contains("/atomicdb/docs/backing/#held"),
            "{html}"
        );
        e.pos.held = Some(crate::read::Held { replies: 1, best: None });
        let html = render(e.clone(), &[]).body;
        assert!(html.contains("1 move has") && html.contains("All moves known lose"), "{html}");
        // White to move.
        e.pos.fen = e.pos.fen.replace(" b ", " w ");
        (e.pos.score, e.pos.held) = (Some(1375), Some(crate::read::Held { replies: 9, best: Some(1370) }));
        let html = render(e, &[]).body;
        assert!(html.contains("9 moves have") && html.contains("that good for White") && html.contains("data-cp=\"1370\""), "{html}");
    }

    /// A move with no eval shows the limit of the last search, on both kinds
    /// of row; a move that heads a line and a page with no limit do not.
    #[test]
    fn a_move_with_no_eval_shows_its_limit() {
        let row = |uci: &str, score| ChildRow { uci: uci.into(), san: uci.into(), key: "b".repeat(64), score, ..Default::default() };
        let mv = |uci: &str| LegalMove { uci: uci.into(), san: uci.into() };
        let mut e = ExplorerView {
            pos: PositionView {
                key: "a".repeat(64),
                fen: "4k3/8/8/8/8/8/8/R3K3 b - - 0 1".into(),
                score: Some(-1261),
                limit: Some(crate::read::Limit { cp: -1261, lines: vec!["e8d8".into(), "e8f8".into()] }),
                ..Default::default()
            },
            rows: vec![row("e8d8", Some(-1283)), row("e8f8", None), row("e8d7", None)],
            legal: ["e8d8", "e8f8", "e8d7", "e8e7"].map(mv).into(),
            ..Default::default()
        };
        let html = render(e.clone(), &[]).body;
        assert_eq!(html.matches("data-limit").count(), 2, "e8d7 and e8e7: {html}");
        assert_eq!(html.matches("not analysed").count(), 1, "e8f8 heads a line: {html}");
        // The last line is mate in 10 against the side to move.
        e.pos.limit = Some(crate::read::Limit { cp: -9990, lines: vec!["e8d8".into()] });
        let html = render(e.clone(), &[]).body;
        assert_eq!(html.matches("data-orig=\"-M10?\" data-limit=\"\" data-white=\"M10?\"").count(), 3, "{html}");
        assert_eq!(lost_limit(-9999, "w"), Some(("-M1?".into(), "-M1?".into())));
        assert_eq!(lost_limit(-9490, "b"), Some(("-TB win?".into(), "TB win?".into())));
        assert_eq!(lost_limit(-9100, "w"), None);
        e.pos.limit = None;
        let html = render(e, &[]).body;
        assert!(!html.contains("data-limit") && html.matches("not analysed").count() == 2, "{html}");
    }

    /// Poll of 25-Dec-2026: with Black to move, "Add all replies" and
    /// "Search" stand side by side.
    #[test]
    fn two_buttons_with_black_to_move() {
        let view = |side: &str, rows: Vec<ChildRow>| ExplorerView {
            pos: PositionView { key: "a".repeat(64), fen: format!("4k3/8/8/8/8/8/8/R3K3 {side} - - 0 1"), ..Default::default() },
            rows,
            legal: ["e8d8", "e8f8", "e8d7"].map(|m| LegalMove { uci: m.into(), san: m.into() }).into(),
            request: RequestState { due_label: "128M".into(), ..Default::default() },
            ..Default::default()
        };
        let row = |m: &str| ChildRow { uci: m.into(), key: m.into(), ..Default::default() };
        let html = render_for(view("b", vec![row("e8d8")]), &[], Some(&signed_in())).body;
        // The big button first (vote of 30-Dec-2026): every open reply, the
        // new ones before the one with a search.
        let at = |w: &str| html.find(w).unwrap_or_else(|| panic!("{w} in {html}"));
        let big = ">Search 2 new moves \u{b7} 64M<";
        assert!(at("data-moves=\"e8f8,e8d7\"") < at(big) && at(big) < at(">Search 128M<"));
        assert!(
            at(">Search 128M<") < at("id=\"msmainnote\"") && at("id=\"msmainnote\"") < at("class=\"act-more\""),
            "the answer under it: {html}"
        );
        assert!(at(">Search 128M<") < at(">Add all replies (2 missing)<") && at(">Add all replies") < at("id=\"proofup\""));
        assert_eq!(html.matches("reqbtn main").count(), 1, "one big button: {html}");
        assert_eq!(html.matches("id=\"proofup\"").count(), 1);
        assert_eq!(html.matches("id=\"msadd\"").count(), 1);
        let full = ["e8d8", "e8f8", "e8d7"].map(row).into();
        let html = render_for(view("b", full), &[], Some(&signed_in())).body;
        assert!(!html.contains("id=\"msadd\"") && html.contains("Search 128M"), "nothing missing: {html}");
        let html = render(view("b", vec![]), &[]).body;
        assert!(!html.contains("id=\"msadd\"") && !html.contains("msmain\"") && html.contains("Search 128M"), "signed out: {html}");
        let html = render_for(view("w", vec![]), &[], Some(&signed_in())).body;
        assert!(!html.contains("id=\"msadd\"") && !html.contains("id=\"msmain\"") && html.contains("Search 128M"), "no value yet: {html}");
        let html = render_for(view("w", vec![ChildRow { score: Some(210), ..row("e8d8") }]), &[], Some(&signed_in())).body;
        assert!(!html.contains("id=\"msadd\"") && html.contains(">Search 2 new moves \u{b7} 64M<"), "White to move: {html}");
    }

    #[test]
    fn the_big_button_says_what_it_searches() {
        const M: u64 = 1_000_000;
        // `m3:64` has a search of 64M, `m3` none, `m3+` waits for one.
        let rows = |list: &str| -> Vec<ChildRow> {
            let row = |w: &str| {
                let (uci, nodes) = w.split_once(':').map_or((w, None), |(u, n)| (u, n.trim_end_matches('+').parse::<u64>().ok()));
                let pending = w.ends_with('+').then(|| Pending { label: "queued".into(), tip: String::new() });
                let (unexplored, searched_nodes) = (nodes.is_none(), nodes.map(|n| n * M + 17));
                ChildRow {
                    uci: uci.trim_end_matches('+').into(),
                    score: Some(300),
                    unexplored,
                    searched_nodes,
                    pending,
                    ..Default::default()
                }
            };
            list.split_whitespace().map(row).collect()
        };
        let off = |n: usize| -> Vec<LegalMove> { (0..n).map(|i| LegalMove { uci: format!("x{i}"), san: format!("x{i}") }).collect() };
        let pick = |white: bool, list: &str, outside: usize| {
            main_pick(white, &rows(list), &off(outside), 64 * M).map(|b| (b.words, b.moves.join(" "), b.nodes / M)).unwrap_or_default()
        };
        let is = |words: &str, moves: &str, nodes: u64| (words.replace('|', "\u{b7}"), moves.to_string(), nodes);
        // Black to move: every reply, new ones first, and never above 128M.
        assert_eq!(pick(false, "a b:64 c:128", 1), is("Search 2 new moves | 64M", "a x0", 0));
        assert_eq!(pick(false, "a:8 b:64 c:128 d:8", 0), is("Search 2 moves | 64M", "a d", 64));
        assert_eq!(pick(false, "b:64 c:128", 0), is("Search 1 move | 128M", "b", 128));
        assert_eq!(pick(false, "b:128 c:512", 0), is("All searched", "", 0));
        // What waits already is not asked for again.
        assert_eq!(pick(false, "a+ b c:64", 0), is("Search 1 new move | 64M", "b", 0));
        assert_eq!(pick(false, "a+ c:128", 0), is("In the queue", "", 0));
        // White to move: the best three.
        assert_eq!(pick(true, "a:128 b c d e", 9), is("Search 2 new moves | 64M", "b c", 0));
        assert_eq!(pick(true, "a:64 b:128 c:64 d", 9), is("Search 2 moves | 128M", "a c", 128));
        assert_eq!(pick(true, "a:128 b:128 c:512 d", 9), is("Top 3 searched", "", 0));
        assert_eq!(pick(true, "a:128 b:128", 0), is("All searched", "", 0));
        assert_eq!(pick(true, "", 20), Default::default(), "no move has a value yet: the position itself comes first");
        // At most 64 in one click.
        let many = pick(false, "a b", 67);
        assert_eq!((many.0.as_str(), many.1.split(' ').count()), ("Search 64 of 69 new moves \u{b7} 64M", 64));
        // Solved moves and a move back onto the line are not asked for.
        let mut mixed = rows("a b c");
        (mixed[0].status, mixed[1].blocked) = (Status::WhiteWin, true);
        assert_eq!(main_pick(false, &mixed, &[], 8 * M).unwrap().words, "Search 1 new move \u{b7} 8M");
        assert_eq!(main_pick(false, &mixed[..2], &[], 64 * M), None);
        assert_eq!((men("4k3/8/8/8/8/8/8/R3K3 w - - 0 1"), men("")), (3, 0));
    }

    /// A draw is good for Black, so it stays among the open moves.
    #[test]
    fn only_moves_that_lose_go_to_the_end() {
        assert_eq!(lost_to(Status::WhiteWin, Status::BlackWin), Some("White"));
        assert_eq!(lost_to(Status::BlackWin, Status::WhiteWin), Some("Black"));
        for s in [Status::Draw, Status::Unknown, Status::BlackWin] {
            assert_eq!(lost_to(s, Status::BlackWin), None);
        }
    }

    #[test]
    fn the_value_the_line_and_the_bar() {
        let step =
            |num: &str, san: &str| LineStep { num: num.into(), san: san.into(), uci: "a1a2".into(), key: "k".into(), url: "/u/".into() };
        let e = ExplorerView {
            pos: PositionView {
                key: "a".repeat(64),
                fen: "4k3/8/8/8/8/8/8/R3K3 b - - 0 1".into(),
                score: Some(-1101),
                backed: Some(Backed { plies: 10, light: false }),
                ..Default::default()
            },
            line: vec![step("1.", "Nf3"), step("", "f6")],
            best_line: vec![step("2...", "Ng4"), step("3.", "f3")],
            line_from_root: true,
            ..Default::default()
        };
        assert!(white_share(&e.pos) >= 97, "White is winning: {}", white_share(&e.pos));
        let html = render(e.clone(), &[]).body.replace("<!>", "");
        assert!(html.contains("data-cp=\"-1101\" data-stm=\"b\"") && html.contains(">backed 10</a>"), "{html}");
        assert!(html.contains("2... <span data-uci=\"a1a2\">Ng4</span></a> <a href=\"/u/\">3. "), "{html}");
        assert!(html.contains("title=\"One move back\"") && html.contains("title=\"Play the best move\""), "{html}");
        // Solved: the bar is all White's, and there is no best line.
        let mut won = e;
        (won.pos.status, won.pos.closure) = (Status::WhiteWin, Some("MINIMAX".into()));
        assert_eq!(white_share(&won.pos), 100);
        assert!(!render(won.clone(), &[]).body.contains(">Best line</span>"));
        // The sign after the line still plays the move that wins.
        won.best_line = vec![];
        won.pos.best_move = Some("e8d8".into());
        won.rows = vec![ChildRow { uci: "e8d8".into(), san: "Kd8".into(), key: "d8".into(), ..Default::default() }];
        let html = render(won, &["g1f3".to_string(), "f7f6".to_string()]).body;
        assert!(html.contains("href=\"/atomicdb/explore/d8/?play=g1f3%2Cf7f6%2Ce8d8\" title=\"Play the best move\""), "{html}");
    }

    /// Max, 28-Dec-2026: no state column, the result in the place of the
    /// eval.
    #[test]
    fn a_solved_move_says_who_wins_where_the_eval_is() {
        let row = |status, mate_plies, closure: &str| ChildRow { status, mate_plies, closure: Some(closure.into()), ..Default::default() };
        assert_eq!(solved_words(&row(Status::WhiteWin, Some(23), "MATE_PV")), ("+M12".into(), "solved: mate found".into()));
        let (words, title) = solved_words(&row(Status::BlackWin, None, "TB"));
        assert_eq!(words, "Black wins");
        assert!(title.starts_with("solved: tablebase; proven by the 6-piece tablebases"), "{title}");
        assert_eq!(solved_words(&row(Status::Draw, Some(4), "MINIMAX")), ("Draw".into(), "solved: from its moves".into()));
    }

    /// Max, 29-Dec-2026: +11 and +19 have full win bars both; against the
    /// best move they differ.
    #[test]
    fn a_bar_against_the_best_move_halves_every_three_pawns() {
        let row = |cp: i32| ChildRow { score: Some(cp), ..Default::default() };
        let closed = |status| ChildRow { status, ..row(0) };
        let rows = [row(1900), row(1600), row(1100), closed(Status::WhiteWin), closed(Status::BlackWin)];
        let best = best_open(&rows);
        assert_eq!(best, Some(1900));
        assert_eq!(rows.each_ref().map(|r| best_bar(r, Status::WhiteWin, best)), [100, 50, 16, 100, 0]);
        // Black to move: scores are for the side to move.
        let rows = [row(-1900), row(-1100), closed(Status::Draw)];
        assert_eq!(rows.each_ref().map(|r| best_bar(r, Status::BlackWin, best_open(&rows))), [16, 100, 100]);
        assert_eq!(best_bar(&closed(Status::Draw), Status::WhiteWin, Some(300)), 50);
    }

    /// A description stands under the name of its own opening, and its box
    /// is offered there only.
    #[test]
    fn the_description_of_an_opening() {
        let named = |url: Option<String>, text: &str, link: &str| ExplorerView {
            opening: Some(Opening { name: "Two Knights".into(), url, ..Default::default() }),
            description: (!text.is_empty()).then(|| OpeningDescription { text: text.into(), link: link.into() }),
            ..Default::default()
        };
        let page = |e: ExplorerView, v: Option<&Viewer>, described: &str| {
            let answers = Answers { described, ..Default::default() };
            render_full(e, &[], v, answers).body
        };
        let html = page(named(None, "Both <knights> first.", "https://lichess.org/study/abcd1234/efgh5678"), None, "");
        assert!(html.contains("<p class=\"opening-about\">Both &lt;knights&gt; first."), "{html}");
        assert!(html.contains(">Study on lichess.org</a>"), "{html}");
        assert!(html.contains("<span data-count=\"\">21 / 400</span>") && html.contains("Description of Two Knights"), "{html}");
        // Below the named position, and where nothing has a name: neither.
        for e in [named(Some("/atomicdb/explore/x/".into()), "", ""), ExplorerView::default()] {
            let html = page(e, None, "");
            assert!(!html.contains("Suggest a description") && !html.contains("opening-about"), "{html}");
        }
        // The visitor's own waiting text comes back in the form.
        let mut mine = signed_in();
        mine.v.description = Some(OpeningDescription { text: "My own words.".into(), link: String::new() });
        let html = page(named(None, "Shown words.", ""), Some(&mine), "");
        assert!(html.contains(">My own words.</textarea>") && html.contains("Sending again replaces it"), "{html}");
        // A refusal opens the box, and the menu it is in; a thank-you stands
        // under the title.
        let html = page(named(None, "", ""), None, "bad-link");
        assert!(html.contains("starts with https://</p>") && html.contains("<details open"), "{html}");
        let html = page(named(None, "", ""), None, "ok");
        assert!(html.contains("queued for review.</p>") && !html.contains("<details open"), "{html}");
    }

    #[test]
    fn what_the_link_of_a_description_says() {
        for (link, says) in [
            ("https://lichess.org/study/abcd1234", "Study on lichess.org"),
            ("https://lichess.org/abcd1234", "Game on lichess.org"),
            ("https://lichess.org/abcd1234/black#12", "Game on lichess.org"),
            ("https://lichess.org/@/someone", "lichess.org"),
            ("https://www.pychess.org/abcd1234", "pychess.org"),
            ("https://lichess.org", "lichess.org"),
        ] {
            assert_eq!(link_label(link), says);
        }
    }

    fn lost(unexplored: u32) -> ExplorerView {
        let pos = PositionView {
            key: "a".repeat(64),
            fen: "4k3/8/8/8/8/8/8/R3K3 b - - 0 1".into(),
            status: Status::WhiteWin,
            closure: Some("MATE_PV".into()),
            mate_in: Some(12),
            ..Default::default()
        };
        let rows = (0..unexplored)
            .map(|i| ChildRow { uci: format!("e8d{}", 8 - i), key: format!("k{i}"), unexplored: true, ..Default::default() })
            .collect();
        ExplorerView { pos, rows, request: RequestState { unexplored_count: unexplored, ..Default::default() }, ..Default::default() }
    }

    fn signed_in() -> Viewer {
        Viewer::default()
    }

    #[test]
    fn the_line_that_proves_in_the_browser() {
        let web = InBrowser::parse("/atomicdb/engines/provari-web/0.10.0/ 70").unwrap();
        assert_eq!((web.base.as_str(), web.megabytes), ("/atomicdb/engines/provari-web/0.10.0/", 70));
        for bad in
            ["", "/atomicdb/engines/x/", "https://example.org/atomicdb/ 7", "/atomicdb/../x/ 7", "/atomicdb/x 7", "/atomicdb/x/ seven"]
        {
            assert_eq!(InBrowser::parse(bad), None, "{bad}");
        }
        // Black to move and winning, by a search of its own.
        let mut p = lost(0).pos;
        (p.status, p.score) = (Status::Unknown, Some(250));
        let html = browser_line(&p, Some(&web), None, true, true).to_html();
        assert!(html.contains("data-next=\"1\""), "{html}");
        assert!(!browser_line(&p, Some(&web), None, true, false).to_html().contains("data-next"));
        assert!(html.contains("id=\"provehere\"") && html.contains("hidden"), "{html}");
        for has in ["data-open=\"1\"", "data-attacker=\"black\"", "data-signed=\"1\"", "data-mb=\"70\""] {
            assert!(html.contains(has), "{has}: {html}");
        }
        p.score = Some(-250);
        assert!(browser_line(&p, Some(&web), None, false, false).to_html().contains("data-attacker=\"white\""));
        p.score = None;
        assert!(browser_line(&p, Some(&web), None, false, false).to_html().contains("data-attacker=\"white\""));
        // On a solved position the line only speaks of another one.
        p.status = Status::WhiteWin;
        // Only a signed-in visitor's proofs are saved.
        let html = browser_line(&p, Some(&web), None, false, true).to_html();
        assert!(!html.contains("data-next"), "{html}");
        assert!(!html.contains("data-open") && !html.contains("data-signed"), "{html}");
        // Off, the page has none of it.
        assert!(!render_for(lost(3), &[], Some(&signed_in())).body.contains("provehere"));
    }

    #[test]
    fn the_search_in_the_browser() {
        let web = InBrowser::parse("/atomicdb/engines/engine-web/1/ 98").unwrap();
        let mut p = lost(0).pos;
        p.fen = "rnbqkbnr/pppppppp/8/8/8/5N2/PPPPPPPP/RNBQKB1R b KQkq - 0 1".into();
        p.status = Status::Unknown;
        let offer = search_offer(&p, &web, "64M", false, true);
        let html = browser_line(&p, None, offer, true, false).to_html();
        for has in ["data-engine=\"/atomicdb/engines/engine-web/1/\"", "data-emb=\"98\"", "data-search=\"64M\""] {
            assert!(html.contains(has), "{has}: {html}");
        }
        assert!(!html.contains("data-base") && !html.contains("data-mb"), "{html}");
        // Signed out, or when the next request searches the lines below.
        assert_eq!(search_offer(&p, &web, "64M", false, false), None);
        assert_eq!(search_offer(&p, &web, "64M", true, true), None);
        assert_eq!(search_offer(&p, &web, "10B", false, true), None);
        assert!(search_offer(&p, &web, "2B", false, true).is_some());
        // Six men: the workers have the tables.
        p.fen = "8/8/p7/P5Pp/1P6/3k4/8/7K b - - 0 1".into();
        assert!(search_offer(&p, &web, "64M", false, true).is_some());
        p.fen = "8/8/p7/P6p/1P6/3k4/8/7K b - - 0 1".into();
        assert_eq!(search_offer(&p, &web, "64M", false, true), None);
        (p.fen, p.status) = ("8/8/p7/P5Pp/1P6/3k4/8/7K b - - 0 1".into(), Status::WhiteWin);
        assert_eq!(search_offer(&p, &web, "64M", false, true), None);
    }

    #[test]
    fn a_lost_position_offers_only_the_unanalysed_button() {
        let e = lost(3);
        assert_eq!(request_offer(&e.pos, 3, true), RequestOffer::UnexploredOnly);
        let html = render_for(e, &[], Some(&signed_in())).body;
        assert!(html.contains("id=\"allbtn\""), "{html}");
        assert!(html.contains("Request 3 unanalysed"), "{html}");
        assert!(html.contains(crate::islands::request::UNEXPLORED_ONLY_NOTE), "{html}");
        assert!(!html.contains("id=\"reqbtn\""), "no request of the solved position itself: {html}");
        assert!(!html.contains("id=\"pvbtn\""), "{html}");
        assert!(!html.contains("then verify its line"), "{html}");
    }

    #[test]
    fn no_button_without_unexplored_children_or_signed_out() {
        let e = lost(0);
        assert_eq!(request_offer(&e.pos, 0, true), RequestOffer::Nothing);
        let html = render_for(e, &[], Some(&signed_in())).body;
        assert!(!html.contains("id=\"allbtn\"") && !html.contains("id=\"reqbtn\""), "{html}");
        let e = lost(2);
        assert_eq!(request_offer(&e.pos, 2, false), RequestOffer::Nothing);
        let html = render(e, &[]).body;
        assert!(!html.contains("id=\"allbtn\""), "{html}");
    }

    #[test]
    fn no_button_on_a_won_to_move_or_terminal_position() {
        // White to move and White wins: the winner's position stays shut.
        let mut e = lost(3);
        e.pos.fen = "4k3/8/8/8/8/8/8/R3K3 w - - 0 1".into();
        assert_eq!(request_offer(&e.pos, 3, true), RequestOffer::Nothing);
        let html = render_for(e, &[], Some(&signed_in())).body;
        assert!(!html.contains("id=\"allbtn\"") && !html.contains("id=\"reqbtn\""), "{html}");
        // A terminal loss: the game is over, nothing to search.
        let mut e = lost(3);
        e.pos.closure = Some("TERMINAL".into());
        e.pos.mate_in = Some(0);
        assert_eq!(request_offer(&e.pos, 3, true), RequestOffer::Nothing);
        // A draw is not a loss.
        let mut e = lost(3);
        e.pos.status = Status::Draw;
        assert_eq!(request_offer(&e.pos, 3, true), RequestOffer::Nothing);
    }

    #[test]
    fn open_and_unmeasured_positions_keep_the_whole_row() {
        let mut e = lost(3);
        e.pos.status = Status::Unknown;
        e.pos.mate_in = None;
        assert_eq!(request_offer(&e.pos, 3, false), RequestOffer::Full);
        let html = render(e, &[]).body;
        assert!(html.contains("id=\"reqbtn\"") && html.contains("id=\"allbtn\""), "{html}");
        let mut e = lost(3);
        e.pos.mate_in = None;
        assert_eq!(request_offer(&e.pos, 3, false), RequestOffer::Full);
    }

    /// A win as Eclipsia met it (3-Dec-2026): White to move, White wins.
    fn won(closure: &str, mate_in: Option<u32>) -> ExplorerView {
        let mut e = lost(0);
        e.pos.fen = "4k3/8/8/8/8/8/8/R3K3 w - - 0 1".into();
        e.pos.closure = Some(closure.into());
        e.pos.mate_in = mate_in;
        e
    }

    /// math_god, 25-Dec-2026.
    #[test]
    fn a_position_with_an_uploaded_proof_has_the_download() {
        let mut e = won("SOLVE", Some(87));
        assert!(!render(e.clone(), &[]).body.contains("proofget"));
        e.proof_file = Some(ProofFile { bytes: 2_367_000, positions: 2_365_055, opens: false });
        let html = render(e.clone(), &[]).body;
        assert!(html.contains(&format!("href=\"/atomicdb/api/proof?key={}\"", e.pos.key)), "{html}");
        assert!(html.contains("Download the proof") && html.contains("2,365,055 positions, 2.4 MB"), "{html}");
        e.proof_file = Some(ProofFile { bytes: 1_240, positions: 0, opens: false });
        assert!(render(e, &[]).body.contains(">1.2 kB<"));
    }

    /// math_god, 31-Dec-2026: "Open the proof" only where the site can open it
    /// and has not; a move only the proof has is a link that makes it.
    #[test]
    fn an_open_proof_on_the_page() {
        let mut e = won("SOLVE", Some(15));
        e.proof_file = Some(ProofFile { bytes: 1_240, positions: 155, opens: false });
        assert!(!render(e.clone(), &[]).body.contains("id=\"proofopen\""));
        e.proof_file = Some(ProofFile { bytes: 1_240, positions: 155, opens: true });
        let html = render(e.clone(), &[]).body;
        assert!(html.contains("id=\"proofopen\"") && html.contains(">Open the proof<"), "{html}");
        e.rows = vec![ChildRow {
            uci: "a1a7".into(),
            san: "Ra7".into(),
            status: Status::WhiteWin,
            closure: Some("SOLVE".into()),
            mate_plies: Some(15),
            outside: true,
            ..Default::default()
        }];
        let html = render(e.clone(), &[]).body;
        assert!(html.contains(&format!("/atomicdb/goto/{}/a1a7/", e.pos.key)) && html.contains("Ra7") && html.contains("M8"), "{html}");
        assert!(!html.contains("/atomicdb/explore//"), "a row without a key has no page yet: {html}");
        let html = render(e.clone(), &["g1f3".into(), "f7f6".into()]).body;
        assert!(html.contains(&format!("/atomicdb/goto/{}/a1a7/?play=g1f3%2Cf7f6\"", e.pos.key)), "the way here, encoded once: {html}");
    }

    /// math_god, 29-Dec-2026: a position inside a proof says where it is.
    #[test]
    fn a_position_inside_a_proof_links_to_it() {
        let mut e = won("SOLVE", Some(51));
        let key = "ab".repeat(32);
        e.proof_above =
            Some(ProofAbove { key: key.clone(), plies: 3, file: ProofFile { bytes: 2_367_000, positions: 2_365_055, opens: false } });
        let html = render(e.clone(), &[]).body;
        assert!(html.contains(&format!("href=\"/atomicdb/api/proof?key={key}\"")), "{html}");
        assert!(html.contains(&format!("href=\"/atomicdb/explore/{key}/\"")) && html.contains("3 plies up"), "{html}");
        // Its own proof comes first.
        e.proof_file = Some(ProofFile { bytes: 1_240, positions: 0, opens: false });
        assert!(!render(e, &[]).body.contains(&key));
    }

    const IMPROVE_BUTTON: &str = "Improve mate distance";

    #[test]
    fn the_improve_button_shows_on_a_measured_win() {
        let e = won("MATE_PV", Some(9));
        assert!(improvable(&e.pos));
        let html = render_for(e, &[], Some(&signed_in())).body;
        assert!(html.contains(IMPROVE_BUTTON) && html.contains("name=\"improve\" value=\"1\""), "{html}");
        assert!(html.contains("uses fleet time"), "{html}");
        let mut v = signed_in();
        (v.v.due, v.v.improve) = (128_000_000, 512_000_000);
        let html = render_for(won("MATE_PV", Some(9)), &[], Some(&v)).body;
        assert!(html.contains("512.0M nodes"), "{html}");
        // Signed out: no button.
        let html = render(won("MATE_PV", Some(9)), &[]).body;
        assert!(!html.contains(IMPROVE_BUTTON), "{html}");
    }

    #[test]
    fn the_improve_button_shows_on_a_win_with_no_distance_yet() {
        // A MINIMAX win standing on tablebase children: no mate distance.
        let e = won("MINIMAX", None);
        assert!(improvable(&e.pos));
        let html = render_for(e, &[], Some(&signed_in())).body;
        assert!(html.contains(IMPROVE_BUTTON), "{html}");
        assert!(html.contains("finds a forced mate line and its distance, or a shorter one"), "{html}");
        // A tablebase-line witness without a distance qualifies as well.
        assert!(improvable(&won("MATE_PV", None).pos));
    }

    /// jean, 8-Dec-2026: one word per closure.  A MINIMAX closure at trust
    /// ENGINE (or any trust but ANDOR) reads `MINIMAX`, a fully proven one
    /// (ANDOR) reads `ANDOR`; both carry the trust label's meaning in the
    /// tooltip, in the header verdict and in the move row's state.  Any
    /// other closure reads as itself, without a trust tooltip.
    #[test]
    fn a_minimax_closure_reads_minimax_or_andor_with_its_trust_tooltip() {
        const ENGINE_TIP: &str = "Trust: ENGINE \u{2014} the result still depends on at least one engine line";
        const ANDOR_TIP: &str = "Trust: ANDOR \u{2014} the relevant continuations were proved exhaustively, or ended in a verified terminal or tablebase result";
        // The header.
        for (t, word, tip) in [("ENGINE", "MINIMAX", ENGINE_TIP), ("ANDOR", "ANDOR", ANDOR_TIP)] {
            let mut e = won("MINIMAX", None);
            e.pos.trust = Some(t.into());
            let html = render(e, &[]).body;
            let want = format!("<span title=\"practical verdict, closed via {word}. {tip}\">White wins \u{b7} {word}</span>");
            assert!(html.contains(&want), "{want} in {html}");
            assert!(!html.contains("trust-label") && !html.contains("MINIMAX \u{b7} "), "{html}");
        }
        let mut e = won("MATE_PV", Some(9));
        e.pos.trust = Some("ENGINE".into());
        let html = render(e, &[]).body;
        assert!(
            html.contains("<span title=\"practical verdict, closed via MATE_PV\">White wins \u{b7} M5 \u{b7} MATE_PV</span>"),
            "{html}"
        );
        // The move row says it in the tooltip of the result.
        let title = |closure: &str, trust: Option<&str>| {
            let row = ChildRow {
                status: Status::WhiteWin,
                mate_plies: Some(3),
                closure: Some(closure.into()),
                trust: trust.map(Into::into),
                ..Default::default()
            };
            solved_words(&row).1
        };
        assert_eq!(title("MINIMAX", Some("ENGINE")), format!("solved: from its moves. {ENGINE_TIP}"));
        assert_eq!(title("MINIMAX", Some("ANDOR")), format!("solved: from its moves. {ANDOR_TIP}"));
        assert_eq!(title("MATE_PV", Some("ENGINE")), "solved: mate found");
        assert_eq!(title("SOLVE", Some("ENGINE")), "solved: proof");
        // No label known (an older record).
        assert_eq!(title("MINIMAX", None), "solved: from its moves");
        // The page without JavaScript names it the same way.
        assert_eq!(closure_text(Some("MINIMAX"), Some("ENGINE")), "MINIMAX");
        assert_eq!(closure_text(Some("MINIMAX"), Some("ANDOR")), "ANDOR");
        assert_eq!(closure_text(Some("MINIMAX"), None), "MINIMAX");
        assert_eq!(closure_text(Some("MATE_PV"), Some("ANDOR")), "MATE_PV");
    }

    #[test]
    fn no_improve_button_on_a_tablebase_closure_a_terminal_win_or_an_open_position() {
        for e in [
            won("TB", None),
            won("TB", Some(7)),
            won("TERMINAL", Some(0)),
            won("TERMINAL", None),
            won("MINIMAX", Some(1)),
            won("MINIMAX", Some(2)),
        ] {
            assert!(!improvable(&e.pos), "{:?}", e.pos.closure);
            let html = render_for(e, &[], Some(&signed_in())).body;
            assert!(!html.contains(IMPROVE_BUTTON), "{html}");
        }
        let mut e = won("MINIMAX", None);
        e.pos.status = Status::Unknown;
        e.pos.closure = None;
        assert!(!improvable(&e.pos));
        let mut e = won("MINIMAX", None);
        e.pos.status = Status::Draw;
        assert!(!improvable(&e.pos));
    }
}
