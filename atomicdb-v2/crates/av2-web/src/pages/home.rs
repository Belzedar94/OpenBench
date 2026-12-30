//! The home page (vote of 30-Dec-2026, after "show, not tell" of Max and
//! seaside_cliff): the start position on a board to play on, its moves with
//! their evals beside it, the openings people talk about, one line each for
//! today, the solved openings and the people, and a number for every page.

use super::milestones::mini_board;
use super::{Page, json_script};
use crate::format::{human, pawns_white, proof_number, result_words, solved_text, thousands};
use crate::pages::shell::{Meta, START_EXPLORE_URL};
use crate::read::*;
use leptos::prelude::*;

/// Small boards in the list of openings.
const OPENINGS: usize = 4;

const START_FEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";

/// The page of a position, by the moves that lead to it.
fn page_of(key: &str, play: &str) -> String {
    let query = if play.is_empty() { String::new() } else { format!("?play={}", crate::format::query_value(play)) };
    format!("/atomicdb/explore/{key}/{query}")
}

/// An eval in pawns; `atomicdbEval` (shell.rs) turns it into centipawns for
/// those who chose them.
fn eval(cp: i32) -> impl IntoView {
    view! { <span class="ev" data-cp=cp.to_string() data-stm="w" data-orig=cp.to_string()>{pawns_white(cp)}</span> }
}

/// An open position's eval, or the result of a solved one.
fn opening_value(o: &MainOpening) -> AnyView {
    match (o.status, o.value) {
        (Status::Unknown, Some(v)) => eval(v).into_any(),
        (Status::Unknown, None) => "\u{2014}".into_any(),
        (s, _) => result_words(s.v1()).to_string().into_any(),
    }
}

/// The same of a move of the start position (home-board.js writes the ones
/// that follow, in the same words).
fn node_value(n: &HomeNode) -> AnyView {
    let mate = |sign: &str, words: &str| n.mate.map_or_else(|| words.to_string(), |m| format!("{sign}M{m}"));
    match n.won.as_str() {
        "white" => mate("+", "White wins").into_any(),
        "black" => mate("\u{2212}", "Black wins").into_any(),
        "draw" => "Draw".into_any(),
        _ => n.cp.map_or_else(|| "\u{2014}".into_any(), |v| eval(v).into_any()),
    }
}

/// The moves of the start position, the best for White first.
fn moves(start: &HomeNode) -> impl IntoView + use<> {
    let worth = |n: &HomeNode| {
        let mate = n.mate.map_or(999, |m| m.min(999)) as i32;
        match n.won.as_str() {
            "white" => Some(1_000_000 - mate),
            "black" => Some(mate - 1_000_000),
            "draw" => Some(0),
            _ => n.cp,
        }
    };
    let mut kids: Vec<&HomeNode> = start.kids.iter().collect();
    kids.sort_by_key(|n| std::cmp::Reverse(worth(n)));
    kids.into_iter()
        .map(|n| {
            view! {
                <a class="home-move" href=page_of(&n.key, &n.uci) data-line=n.uci.clone()>
                    <strong data-uci=n.uci.clone()>{n.san.clone()}</strong><span title=n.name.clone()>{n.name.clone()}</span><b>{node_value(n)}</b>
                </a>
            }
        })
        .collect_view()
}

fn opening(o: &MainOpening) -> impl IntoView + use<> {
    view! {
        <li><a href=page_of(&o.key, &o.play) title=o.line.clone()>
            {mini_board(&o.fen)}
            <strong>{o.name.clone()}</strong>
            <span>{opening_value(o)}</span>
        </a></li>
    }
}

fn icon(d: &'static str) -> impl IntoView {
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d=d fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

/// A number and the page it comes from.
fn number(href: &'static str, value: Option<String>, words: &'static str, title: Option<String>) -> impl IntoView {
    view! { <a href=href title=title><strong>{value.unwrap_or_else(|| "\u{2014}".into())}</strong><span>{words}</span></a> }
}

/// Nodes in two digits: five people fit in one line.
fn short(n: u64) -> String {
    let (f, unit) = match n {
        0..1_000_000_000 => return human(n),
        1_000_000_000..1_000_000_000_000 => (n as f64 / 1e9, "B"),
        _ => (n as f64 / 1e12, "T"),
    };
    if f < 9.95 { format!("{f:.1}{unit}") } else { format!("{f:.0}{unit}") }
}

fn shares(rows: &[Share]) -> String {
    rows.iter().map(|r| format!("{} {:.1}% ({})", r.source, r.pct, r.count)).collect::<Vec<_>>().join(" \u{b7} ")
}

/// Today's line (Max, 28-Dec-2026): a press shows its opening on the board.
fn today(t: &TodayNews) -> impl IntoView + use<> {
    let o = &t.opening;
    let (what, words) = match (o.status, o.value) {
        (Status::Unknown, Some(v)) => ("Today", format!("{} \u{2192} {}", pawns_white(t.before), pawns_white(v))),
        (s, _) => ("Solved today", solved_text(s, t.mate)),
    };
    let line = (!o.play.is_empty()).then(|| o.play.clone());
    view! {
        <p class="home-line">
            <span>{what}</span>
            <span><span><a href=page_of(&o.key, &o.play) data-line=line title=o.line.clone()>{o.name.clone()}</a>" "{words}</span></span>
        </p>
    }
}

pub fn render(h: HomeView) -> Page {
    let body = super::html(move || {
        let start = h.start.clone().unwrap_or_else(|| HomeNode { fen: START_FEN.into(), ..Default::default() });
        let data = serde_json::to_string(&start).unwrap_or_default();
        let best = h.main_lines.first().map(|o| {
            view! { <a class="reqbtn" href=page_of(&o.key, &o.play) data-line=o.play.clone() title=o.line.clone()>"White's best opening"</a> }
        });
        let board = view! {
            <section class="home-play">
                <div class="home-title">
                    <h1><a class="home-name" href=START_EXPLORE_URL>"Start position"</a></h1>
                    <strong class="home-value">{start.cp.map(eval)}</strong>
                </div>
                <a class="home-best" href=START_EXPLORE_URL aria-label="Start position">{mini_board(&start.fen)}</a>
                <div class="home-go">
                    <a class="reqbtn home-analyze" href=START_EXPLORE_URL>"Analyze"</a>
                    {best}
                    <form class="fenbox" method="post" action="/atomicdb/fen/">
                        <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                        <input name="fen" placeholder="Opening, FEN or PGN" aria-label="Go to an opening name, a FEN or a PGN" spellcheck="false" autocomplete="off"/>
                        <button class="reqbtn">"Go"</button>
                    </form>
                </div>
                <script type="application/json" id="home-start" inner_html=json_script(&data)></script>
            </section>
        };
        let (n_solved, n_named) = h.openings_count;
        let openings = (!h.main_lines.is_empty()).then(|| {
            view! {
                <div class="home-head"><h2>"Openings"</h2><a href="/atomicdb/roots/">"All openings"</a></div>
                <ul class="home-openings">{h.main_lines.iter().take(OPENINGS).map(opening).collect_view()}</ul>
            }
        });
        let solved = (!h.solved_openings.is_empty()).then(|| {
            let rows = h.solved_openings.iter().map(|r| {
                let status = r.status.unwrap_or_default();
                view! { <span><a href=super::roots::url(r) title=super::roots::moves(r)>{r.label.clone()}</a>" "{solved_text(status, r.mate)}</span> }
            });
            view! {
                <p class="home-line">
                    <a href="/atomicdb/milestones/" title="Solved openings, the longest mates first">{format!("Solved {n_solved} of {n_named}")}</a>
                    <span>{rows.collect_view()}</span>
                </p>
            }
        });
        // math_god, 28-Dec-2026: a short list below the boards.
        let people = (!h.top.is_empty()).then(|| {
            let rows = h.top.iter().map(|r| {
                let href = format!("/atomicdb/user/{}/", crate::format::query_value(&r.user));
                view! { <span><a href=href>{r.user.clone()}</a>" "{short(r.nodes)}</span> }
            });
            view! {
                <p class="home-line">
                    <a href="/atomicdb/contributors/" title="The most nodes in the last 24 hours">"Top in 24 hours"</a>
                    <span>{rows.collect_view()}</span>
                </p>
            }
        });
        let counted = h.counters_at.as_ref().map(|at| format!("Counted at {at} UTC"));
        let numbers = view! {
            <nav class="home-numbers" aria-label="Pages">
                {number("/atomicdb/milestones/", h.closed.map(human), "solved", counted.clone())}
                {number("/atomicdb/map/", h.total.map(human), "positions", counted.clone())}
                {number("/atomicdb/contributors/", h.nodes.map(human), "nodes", h.analyses.map(|n| format!("{} analyses", human(n))))}
                {number("/atomicdb/workers/", h.workers.map(|w| w.to_string()), "workers", h.nps.map(|n| format!("{} nodes / s", human(n))))}
                {number("/atomicdb/queue/", h.requested.map(thousands), "requests", Some("Requests waiting".into()))}
                {number("/atomicdb/campaigns/", Some(h.campaigns_proposed_total.to_string()), "campaigns", Some("Campaigns to vote on".into()))}
            </nav>
        };
        let side = view! {
            <section class="home-panel">
                <div class="home-head">
                    <h2>"Moves"</h2><span class="home-where"></span>
                    <span class="home-hint">"Play a move on the board"</span>
                    <span class="home-steps" hidden>
                        <button type="button" title="Start position" aria-label="Start position">{icon("M18 6l-7 6 7 6M7 6v12")}</button>
                        <button type="button" title="One move back" aria-label="One move back">{icon("M15 6l-7 6 7 6")}</button>
                        <button type="button" title="One move on" aria-label="One move on">{icon("M9 6l7 6-7 6")}</button>
                    </span>
                </div>
                <div class="home-list">{moves(&start)}</div>
                {openings}
                <div class="home-lines">{h.today.as_ref().map(today)}{solved}{people}</div>
                {numbers}
            </section>
        };
        // v1 `has_frontier` (the snapshot measured the AND frontier),
        // `has_human_close` and `has_attribution` (some closure labelled).
        let has_frontier = h.health.as_ref().is_some_and(|x| x.and_nodes > 0);
        let has_close = h.health.as_ref().is_some_and(|x| x.human_close.is_some());
        let root = h.root_pn.map(|pn| {
            view! { <div class="pkpis dim">{format!("Campaign root: proof number {}, disproof number {}", proof_number(Some(pn)), proof_number(h.root_dn))}</div> }
        });
        let more = (has_frontier || h.attribution.is_some() || root.is_some()).then(|| {
            let hl = h.health.as_ref().filter(|_| has_frontier || has_close).map(|x| {
                let close = x.human_close.as_ref().map(|c| view! { " \u{b7} positions a visitor asked for close in "<b>{c.clone()}</b>{format!(" (median of {})", x.human_close_samples)} });
                let frontier = has_frontier.then(|| view! {
                    " \u{b7} median disproof number on the AND frontier: "<b>{proof_number(x.dn_median)}</b>
                    {format!(" over {} open obligations, of which {} ({:.1}%) sit at or below dn {}, one unanswered question from falling over \u{b7} ", human(x.and_nodes), human(x.thin), x.thin_pct, x.dn_floor)}
                    <b>{x.saturated}</b>{format!(" open node{} ", if x.saturated == 1 { "" } else { "s" })}
                    <span title="UNSOLVED positions with an impossible pair of proof numbers: a saturated disproof number next to a finite proof number. Sane recurrences cannot produce it (a saturated dn means proved, and proved means pn = 0), so it is the fingerprint of a value that fed back through a repetition cycle. Zero is the healthy reading. Saturation on its own is NOT counted here: it is usually a proved node still owed its closure, or a line honestly refuted.">"on impossible numbers"</span>
                });
                view! {
                    <div class="pkpis dim">
                        "Proof health"{frontier}
                        {close}
                        {format!(" \u{b7} measured at {} UTC", x.at)}
                    </div>
                }
            });
            let at = h.attribution.as_ref().map(|a| {
                view! {
                    <div class="pkpis dim">
                        {format!(
                            "Closures by source, last 24h ({} of {} labelled): {} \u{b7} last 7d ({} of {}): {}. Older closures carry no source and are not counted.",
                            a.stamped_24h, a.total_24h, shares(&a.rows_24h), a.stamped_7d, a.total_7d, shares(&a.rows_7d)
                        )}
                    </div>
                }
            });
            view! { <details class="proof-health"><summary class="dim">"More numbers"</summary><div class="progress">{root}{hl}{at}</div></details> }
        });
        view! {
            <div class="home-cols">{board}{side}</div>
            {more}
        }
    });
    Page {
        meta: Meta {
            suggestions_link: true,
            title: "AtomicDB, the Atomic Chess conquest map".into(),
            canonical: Some("/atomicdb/".into()),
            ..Default::default()
        },
        main_class: "home-page",
        body,
        scripts: vec!["home-board.js"],
    }
}
