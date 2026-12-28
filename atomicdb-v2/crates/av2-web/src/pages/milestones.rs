//! `milestones/`: the named openings that are solved, each with its board,
//! the start position's record, and the latest solved positions by line
//! (seaside_cliff and Max, 27-Dec-2026: the old page was v1's list of the
//! last 50 events, about a minute of work).

use super::{Page, html, root_chart};
use crate::format::{last_moves, verdict_mate};
use crate::pages::shell::Meta;
use crate::read::*;
use crate::time::civil;
use leptos::prelude::*;

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `26 Dec 2026`.
fn day(ts: i64) -> String {
    let (y, m, d, ..) = civil(ts);
    format!("{d} {} {y}", MONTHS[(m - 1) as usize])
}

/// The pieces of a FEN as `(row, column, image name)`, both from 1, White at
/// the bottom.
fn pieces(fen: &str) -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    for (row, rank) in fen.split(' ').next().unwrap_or_default().split('/').enumerate() {
        let mut col = 1;
        for c in rank.chars() {
            match c.to_digit(10) {
                Some(n) => col += n,
                None => {
                    let side = if c.is_ascii_uppercase() { 'w' } else { 'b' };
                    out.push((row as u32 + 1, col, format!("{side}{}", c.to_ascii_uppercase())));
                    col += 1;
                }
            }
        }
    }
    out
}

pub(super) fn mini_board(fen: &str) -> impl IntoView + use<> {
    let men = pieces(fen)
        .into_iter()
        .map(|(row, col, name)| {
            view! { <img src=format!("/static/atomicdb/pieces/{name}.svg") alt="" loading="lazy" style=format!("grid-area:{row}/{col}")/> }
        })
        .collect_view();
    view! { <span class="mini-board" aria-hidden="true">{men}</span> }
}

/// `(words, class)` of a solved result.
fn result(status: Option<Status>) -> (&'static str, &'static str) {
    match status {
        Some(Status::WhiteWin) => ("White wins", "won"),
        Some(Status::BlackWin) => ("Black wins", "lost"),
        _ => ("Draw", "draw"),
    }
}

/// The last moves a card shows, on one line; the whole line is its title.
const CARD_MOVES: usize = 3;

/// A solved opening: its board, its name, how it ended and when; with
/// `moves`, also the end of its line (Max, 28-Dec-2026).
pub(super) fn card(r: &RootRow, moves: bool) -> impl IntoView + use<> {
    let (words, css) = result(r.status);
    let verdict = r.mate.map_or_else(|| words.to_string(), |m| format!("{words} \u{b7} {}", verdict_mate(m)));
    let line = super::roots::moves(r);
    let shown = (moves && !line.is_empty()).then(|| view! { <span class="solved-moves">{last_moves(&line, CARD_MOVES)}</span> });
    view! {
        <li><a class="solved-card" href=super::roots::url(r) title=line>
            {r.fen.as_deref().map(mini_board)}
            <span class="solved-name">{r.label.clone()}</span>
            <span class=format!("solved-result {css}")>{verdict}</span>
            {r.solved_at.map(|t| view! { <span class="solved-day dim">{day(t)}</span> })}
            {shown}
        </a></li>
    }
}

/// Shorter mates wait behind a button (Max, 27-Dec-2026), in plies: under M10.
const SHORT_MATE: u32 = 19;

/// The solved openings, the short mates behind "Show all".
fn cards(solved: &[RootRow]) -> impl IntoView + use<> {
    let (short, long): (Vec<&RootRow>, Vec<&RootRow>) = solved.iter().partition(|r| r.mate.is_some_and(|m| m < SHORT_MATE));
    let all = long.is_empty();
    let list = |rows: &[&RootRow]| view! { <ul class="solved-cards">{rows.iter().map(|r| card(r, true)).collect_view()}</ul> };
    let n = short.len();
    view! {
        {(!all).then(|| list(&long))}
        {(!short.is_empty()).then(|| view! {
            <details class="solved-short" open=all>
                <summary>{format!("Show all ({n} mate{} shorter than M10)", if n == 1 { "" } else { "s" })}</summary>
                {list(&short)}
            </details>
        })}
    }
}

/// The plies a line of the latest list is grouped by.
const GROUP_PLIES: usize = 4;

/// A numbered line cut after [`GROUP_PLIES`] plies, and the rest of it.
fn split_line(full: &str) -> (String, String) {
    let tokens: Vec<&str> = full.split_whitespace().collect();
    let is_number = |t: &str| t.ends_with('.') && t.trim_end_matches('.').chars().all(|c| c.is_ascii_digit());
    let mut plies = 0;
    let cut = tokens
        .iter()
        .position(|t| {
            if plies == GROUP_PLIES {
                return true;
            }
            plies += usize::from(!is_number(t));
            false
        })
        .unwrap_or(tokens.len());
    (tokens[..cut].join(" "), tokens[cut..].join(" "))
}

/// The latest solved positions, grouped by how their line starts, in the
/// order the first of each group came.
fn groups(events: Vec<Milestone>) -> Vec<(String, Vec<(Milestone, String)>)> {
    let mut out: Vec<(String, Vec<(Milestone, String)>)> = Vec::new();
    for e in events {
        let (head, rest) = split_line(e.full.as_deref().filter(|f| *f != "\u{2026}").unwrap_or_default());
        match out.iter_mut().find(|(h, _)| *h == head) {
            Some((_, rows)) => rows.push((e, rest)),
            None => out.push((head, vec![(e, rest)])),
        }
    }
    out
}

fn latest(events: Vec<Milestone>) -> impl IntoView {
    let (solved, campaigns): (Vec<_>, Vec<_>) = events.into_iter().partition(|e| e.key.is_some());
    let campaigns = campaigns
        .into_iter()
        .map(|e| view! { <p class="solved-campaign"><strong>{e.text}</strong>" "<span class="dim">{day(e.ts)}</span></p> })
        .collect_view();
    let groups = groups(solved)
        .into_iter()
        .map(|(head, rows)| {
            let n = rows.len();
            let count = |w: &str| rows.iter().filter(|(e, _)| e.text == w).count();
            let bar = [("White wins", "won"), ("Draw", "draw"), ("Black wins", "lost")]
                .into_iter()
                .filter(|(w, _)| count(w) > 0)
                .map(|(w, css)| view! { <span class=format!("solved-count {css}")>{format!("{} {w}", count(w))}</span> })
                .collect_view();
            let rows = rows
                .iter()
                .map(|(e, rest)| {
                    let line = if rest.is_empty() { "this position".to_string() } else { rest.clone() };
                    let how = e.how.clone().map(|(words, code)| view! { <span class="dim" title=format!("closed via {code}")>{words}</span> });
                    view! { <li><a href=format!("/atomicdb/explore/{}/", e.key.clone().unwrap_or_default())>{line}</a>{how}</li> }
                })
                .collect_view();
            let head = if head.is_empty() { "Other positions".to_string() } else { head };
            view! {
                <details class="solved-group">
                    <summary><span class="solved-head">{head}</span><span class="solved-counts" title=format!("{n} positions")>{bar}</span></summary>
                    <ul>{rows}</ul>
                </details>
            }
        })
        .collect_view();
    view! { {campaigns}<div class="solved-groups">{groups}</div> }
}

pub fn render(roots: RootsView, events: Vec<Milestone>, sort: &str) -> Page {
    let by_mate = sort == "mate";
    let body = html(move || {
        let total = roots.openings.len();
        let mut solved: Vec<RootRow> = roots.openings.iter().filter(|r| r.status.is_some_and(Status::is_closed)).cloned().collect();
        if by_mate {
            longest_mate_first(&mut solved);
        } else {
            solved.sort_by_key(|r| (std::cmp::Reverse(r.solved_at), r.label.to_lowercase()));
        }
        let tab = |on: bool, href: &'static str, words: &'static str| view! { <a href=href aria-current=on.then_some("true")>{words}</a> };
        let n = solved.len();
        let cards = cards(&solved);
        let chart = roots.chart.as_ref().and_then(root_chart::measure).map(root_chart::view);
        let list =
            if events.is_empty() { view! { <p class="dim">"Nothing solved yet."</p> }.into_any() } else { latest(events).into_any() };
        view! {
            <h2 class="page-title">"Milestones"</h2>
            {(n > 0).then(|| view! {
                <section class="solved-openings">
                    <h3>"Solved openings "<span class="dim">{format!("{n} of {total}")}</span></h3>
                    <nav class="page-tabs" aria-label="Order">
                        {tab(!by_mate, "/atomicdb/milestones/", "Newest")}
                        {tab(by_mate, "/atomicdb/milestones/?sort=mate", "Longest mate")}
                    </nav>
                    {cards}
                </section>
            })}
            {chart}
            <section class="solved-latest"><h3>"Solved just now"</h3>{list}</section>
        }
    });
    Page {
        meta: Meta { title: "Milestones \u{b7} AtomicDB".into(), suggestions_link: true, ..Default::default() },
        main_class: "",
        body,
        scripts: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fen_places_its_pieces() {
        let p = pieces("r3k3/8/8/8/8/8/8/4K2R w K - 0 1");
        assert_eq!(p, vec![(1, 1, "bR".into()), (1, 5, "bK".into()), (8, 5, "wK".into()), (8, 8, "wR".into())]);
    }

    #[test]
    fn short_mates_wait_behind_a_button() {
        let row = |mate| RootRow { label: format!("m{mate}"), status: Some(Status::WhiteWin), mate: Some(mate), ..Default::default() };
        let page = cards(&[row(1), row(18), row(19), row(77)]).to_html();
        let (front, back) = page.split_once("<details").unwrap();
        assert!(front.contains("m19") && front.contains("m77") && !front.contains("m18"), "{front}");
        assert!(back.contains("Show all (2 mates shorter than M10)") && back.contains("m1<") && back.contains("m18"), "{back}");
    }

    #[test]
    fn a_card_shows_the_end_of_its_line() {
        let row = RootRow { label: "A".into(), line_san: "1. Nf3 f6 2. Nc3 c6 3. Nd5".into(), ..Default::default() };
        let page = card(&row, true).to_html();
        assert!(page.contains(">\u{2026} 2. Nc3 c6 3. Nd5</span>"), "{page}");
        assert!(page.contains("title=\"1. Nf3 f6 2. Nc3 c6 3. Nd5\""), "{page}");
        assert!(!card(&row, false).to_html().contains("solved-moves"));
    }

    #[test]
    fn a_line_splits_after_two_moves() {
        assert_eq!(split_line("1. e4 d6 2. d4 f6 3. Nf3"), ("1. e4 d6 2. d4 f6".into(), "3. Nf3".into()));
        assert_eq!(split_line("1. e4"), ("1. e4".into(), String::new()));
        assert_eq!(split_line(""), (String::new(), String::new()));
    }

    #[test]
    fn the_page_shows_solved_openings_and_groups_the_latest() {
        let row = |label: &str, status, at| RootRow {
            key: "a".repeat(64),
            label: label.into(),
            status: Some(status),
            mate: Some(45),
            solved_at: Some(at),
            fen: Some("4k3/8/8/8/8/8/8/4K3 w - - 0 1".into()),
            ..Default::default()
        };
        let roots = RootsView {
            openings: vec![
                row("Old", Status::WhiteWin, 1_795_000_000),
                row("New", Status::BlackWin, 1_796_000_000),
                row("Open", Status::Unknown, 0),
            ],
            ..Default::default()
        };
        let e = |full: &str, text: &str| Milestone {
            text: text.into(),
            how: Some(("mate found".into(), "MATE_PV".into())),
            full: Some(full.into()),
            key: Some("b".repeat(64)),
            ..Default::default()
        };
        let mut quick = roots.clone();
        quick.openings[1].mate = Some(3);
        let body = render(quick, vec![], "mate").body;
        assert!(body.find(">Old<").unwrap() < body.find(">New<").unwrap(), "the longest mate first");
        let body = render(
            roots,
            vec![e("1. e4 d6 2. d4 f6 3. Nf3", "White wins"), e("1. e4 d6 2. d4 f6", "White wins"), e("1. g4 Nf6", "Black wins")],
            "",
        )
        .body;
        assert!(body.contains("2 of 3"), "{body}");
        assert!(body.find(">New<").unwrap() < body.find(">Old<").unwrap(), "newest first");
        assert!(body.contains("Black wins \u{b7} M23") && !body.contains(">Open<"));
        assert_eq!(body.matches("<details").count(), 2);
        assert!(body.contains("2 White wins") && body.contains("closed via MATE_PV"));
    }
}
