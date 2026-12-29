//! The home page (Max and seaside_cliff, 27-Dec-2026: "show, not tell", one
//! screen): White's best opening so far with its board, the next ones, the
//! hardest solved openings, and a tile for every other page with its number.

use super::Page;
use super::milestones::mini_board;
use crate::format::{human, pawns_white, proof_number, thousands};
use crate::pages::shell::{Meta, START_EXPLORE_URL};
use crate::read::*;
use leptos::prelude::*;

/// Openings beside the best one.
const OTHERS: usize = 4;

fn play_query(play: &str) -> String {
    if play.is_empty() { String::new() } else { format!("?play={}", crate::format::query_value(play)) }
}

/// An open position's eval, or the result of a solved one.
fn opening_value(o: &MainOpening) -> AnyView {
    match (o.status, o.value) {
        (Status::Unknown, Some(v)) => {
            view! { <span class="ev" data-cp=v.to_string() data-stm="w" data-orig=v.to_string()>{v.to_string()}</span> }.into_any()
        }
        (Status::Unknown, None) => "\u{2014}".into_any(),
        (s, _) => crate::format::result_words(s.v1()).to_string().into_any(),
    }
}

fn main_opening(o: &MainOpening) -> impl IntoView + use<> {
    let css = match o.status {
        Status::Unknown => "home-opening",
        Status::WhiteWin => "home-opening won",
        Status::BlackWin => "home-opening lost",
        Status::Draw => "home-opening draw",
    };
    view! {
        <li><a class=css href=format!("/atomicdb/explore/{}/{}", o.key, play_query(&o.play))>
            {mini_board(&o.fen)}
            <strong>{o.name.clone()}</strong>
            <span class="home-opening-ev">{opening_value(o)}</span>
        </a></li>
    }
}

fn icon(d: &'static str) -> impl IntoView {
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d=d fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

/// A page of the site with its number.
fn tile(href: &'static str, page: &'static str, value: Option<String>, words: String) -> impl IntoView {
    view! { <a class="home-tile" href=href><span>{page}</span><strong>{value}</strong><span class="dim">{words}</span></a> }
}

fn shares(rows: &[Share]) -> String {
    rows.iter().map(|r| format!("{} {:.1}% ({})", r.source, r.pct, r.count)).collect::<Vec<_>>().join(" \u{b7} ")
}

/// The big board: home-board.js puts a board to play on in its place (Max,
/// 29-Dec-2026).
fn best_board(o: &MainOpening, hidden: bool) -> impl IntoView + use<> {
    let href = format!("/atomicdb/explore/{}/{}", o.key, play_query(&o.play));
    view! {
        <a class="home-best" href=href aria-label=o.name.clone() data-fen=o.fen.clone() data-play=o.play.clone() hidden=hidden>{mini_board(&o.fen)}</a>
    }
}

/// Today's line under the big board (Max, 28-Dec-2026).  One press shows its
/// opening on the board, the next one brings the best opening back.
fn today(t: &TodayNews) -> impl IntoView + use<> {
    let o = &t.opening;
    let words = match (o.status, o.value) {
        (Status::Unknown, Some(v)) => format!("{} \u{2192} {}", pawns_white(t.before), pawns_white(v)),
        (s, _) => match t.mate {
            Some(m) => format!("{} \u{b7} {}", crate::format::result_words(s.v1()), crate::format::verdict_mate(m)),
            None => crate::format::result_words(s.v1()).to_string(),
        },
    };
    let what = if o.status == Status::Unknown { "Today: " } else { "Solved today: " };
    view! {
        <button type="button" class="home-today" aria-pressed="false" title=format!("{}. Press to see it on the board", o.line)>
            <span class="dim">{what}</span><strong>{o.name.clone()}</strong>" "{words}
        </button>
    }
}

pub fn render(h: HomeView) -> Page {
    let at = h.counters_at.clone().unwrap_or_default();
    let body = super::html(move || {
        let (n_solved, n_named) = h.openings_count;
        let hero = h.main_lines.first().cloned().map(|o| {
            let shown = h.today.as_ref().filter(|t| !t.opening.fen.is_empty());
            let others = h.main_lines.iter().skip(1).take(OTHERS).map(main_opening).collect_view();
            view! {
                <div class="home-top">
                    <div>
                        {best_board(&o, false)}
                        {shown.map(|t| best_board(&t.opening, true))}
                        <div class="home-under">
                            {shown.map(today)}
                            <span class="home-steps" hidden>
                                <button type="button" title="Start position" aria-label="Start position">{icon("M18 6l-7 6 7 6M7 6v12")}</button>
                                <button type="button" title="One move back" aria-label="One move back">{icon("M15 6l-7 6 7 6")}</button>
                                <button type="button" title="One move on" aria-label="One move on">{icon("M9 6l7 6-7 6")}</button>
                            </span>
                        </div>
                    </div>
                    <div>
                        <p class="home-number"><strong><a href=format!("/atomicdb/explore/{}/{}", o.key, play_query(&o.play))>{o.name.clone()}</a>" "{opening_value(&o)}</strong>
                            <span class="dim">{format!("White's best opening so far: {}", o.line)}</span></p>
                        <div class="home-go">
                            <a class="home-analyze" href=START_EXPLORE_URL>"Analyze"</a>
                            <form class="fenbox" method="post" action="/atomicdb/fen/">
                                <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                                <input name="fen" placeholder="Opening name, FEN or PGN" aria-label="Go to an opening name, a FEN or a PGN" spellcheck="false" autocomplete="off"/>
                                <button class="reqbtn">"Go"</button>
                            </form>
                        </div>
                        <section class="home-moves" hidden></section>
                        <div class="home-others">
                            <h2>"Other openings "<a href="/atomicdb/roots/">"all openings"</a></h2>
                            <ul class="home-openings">{others}</ul>
                        </div>
                    </div>
                </div>
            }
        });
        let counted = (!at.is_empty()).then(|| format!("Counted at {at} UTC"));
        let analyses = h.analyses.map_or_else(|| "engine nodes".into(), |n| format!("nodes, {} analyses", human(n)));
        let tiles = view! {
            <nav class="home-tiles" aria-label="Pages" title=counted>
                {tile("/atomicdb/milestones/", "Milestones", h.closed.map(human), "positions solved".into())}
                {tile("/atomicdb/map/", "Move tree", h.total.map(human), "positions".into())}
                {tile("/atomicdb/contributors/", "Contributors", h.nodes.map(human), analyses)}
                {tile("/atomicdb/workers/", "Workers", h.workers.map(|w| w.to_string()), h.nps.map_or_else(|| "online".into(), |n| format!("{} nodes / s", human(n))))}
                {tile("/atomicdb/queue/", "Queue", h.requested.map(thousands), "requests waiting".into())}
                {tile("/atomicdb/campaigns/", "Campaigns", Some(h.campaigns_proposed_total.to_string()), "to vote on".into())}
            </nav>
        };
        let solved_openings = (!h.solved_openings.is_empty()).then(|| {
            view! {
                <section class="home-solved">
                    <h2>"Solved openings "<a href="/atomicdb/milestones/">{format!("all {n_solved} of {n_named}")}</a></h2>
                    <ul class="solved-cards">{h.solved_openings.iter().map(|r| super::milestones::card(r, false)).collect_view()}</ul>
                </section>
            }
        });
        // math_god, 28-Dec-2026: a short list below the boards.
        let top = (!h.top.is_empty()).then(|| {
            let rows = h.top.iter().map(|r| {
                let href = format!("/atomicdb/user/{}/", crate::format::query_value(&r.user));
                view! { <li><a href=href>{r.user.clone()}</a><span>{human(r.nodes)}</span></li> }
            });
            view! {
                <section class="home-people">
                    <h2>"Most nodes in 24 hours "<a href="/atomicdb/contributors/">"all contributors"</a></h2>
                    <ol>{rows.collect_view()}</ol>
                </section>
            }
        });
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
            {hero}
            {solved_openings}
            {top}
            {tiles}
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
        main_class: "",
        body,
        scripts: vec!["home-board.js"],
    }
}
