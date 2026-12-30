//! The start position and its first moves on the openings page: one chart of
//! 30 days with a line each, the start position's the thick one, and a plain
//! row for each move (Max, 30-Dec-2026).  All the lines are grey, the best
//! six lighter and with their names at the end; the one under the pointer, or
//! of the row under it, is lit (`first-moves.js`).

use super::roots::{GRAPH_DAYS, solved_h, url, week_words};
use super::{help, root_chart::fmt};
use crate::read::{RootRow, RootsView};
use leptos::prelude::*;

const W: f64 = 1000.0;
const H: f64 = 340.0;
/// A verdict: no eval to draw a scale from.
const VERDICT: i32 = 10_000;
/// The lines with a name, and the least room between two names, 0 to 1.
const NAMED: usize = 6;
const NAME_ROOM: f64 = 0.046;

/// The days of a line, today's with the value of now; a move that did not
/// change is flat.
fn days(r: &RootRow) -> Vec<(u32, i32)> {
    let mut days: Vec<(u32, i32)> = r.days.iter().filter(|d| d.0 > 0).map(|&(ago, v)| (ago.min(GRAPH_DAYS), v)).collect();
    if let Some(v) = r.value {
        days.push((if days.is_empty() { GRAPH_DAYS } else { 0 }, v));
    }
    days
}

/// The lowest and the highest value drawn, with some room.
fn scale<'a>(rows: impl Iterator<Item = &'a RootRow>) -> Option<(i32, i32)> {
    let all: Vec<i32> = rows.flat_map(days).map(|d| d.1).filter(|v| v.abs() < VERDICT).collect();
    let (lo, hi) = (*all.iter().min()?, *all.iter().max()?);
    let room = ((hi - lo) / 20).max(25);
    Some((lo - room, hi + room))
}

/// The values marked at the side: whole pawns, at most six of them.
fn ticks(lo: i32, hi: i32) -> Vec<i32> {
    let step = [100, 200, 500, 1_000, 2_000, 5_000].into_iter().find(|s| (hi - lo) / s < 6).unwrap_or(10_000);
    (lo.div_euclid(step) + 1..=hi.div_euclid(step)).map(|i| i * step).collect()
}

/// Where a day starts, 0 to 1; today has a day's width too.
fn left(ago: f64) -> f64 {
    let days = f64::from(GRAPH_DAYS);
    (days - ago.clamp(0.0, days)) / (days + 1.0)
}

fn top((lo, hi): (i32, i32), v: i32) -> f64 {
    f64::from(hi - v.clamp(lo, hi)) / f64::from(hi - lo)
}

fn path(days: &[(u32, i32)], scale: (i32, i32)) -> String {
    let mut d = String::new();
    for &(ago, v) in days {
        let (x, y) = (fmt(W * left(f64::from(ago))), fmt(H * top(scale, v)));
        d.push_str(&if d.is_empty() { format!("M{x} {y}") } else { format!("H{x}V{y}") });
    }
    d + &format!("H{W}")
}

/// Where the names of the best lines stand: `(move, name, top)`, at the end
/// of the line; those that would touch stand around the middle of theirs.
fn names(moves: &[&RootRow], s: (i32, i32)) -> Vec<(usize, String, f64)> {
    let mut best: Vec<(usize, i32)> = moves.iter().enumerate().filter_map(|(i, r)| Some((i, r.value?))).collect();
    best.sort_by_key(|&(i, v)| (-v, i));
    best.truncate(NAMED);
    // Groups of names that touch: where the first one stands, and how many.
    let mut groups: Vec<(f64, usize)> = Vec::new();
    for &(_, v) in &best {
        let mut g = (top(s, v), 1);
        while let Some(&(at, n)) = groups.last().filter(|&&(at, n)| at + n as f64 * NAME_ROOM > g.0) {
            groups.pop();
            // The middle of the lines of both, each less its place in the group.
            let all = (n + g.1) as f64;
            g = ((at * n as f64 + (g.0 - n as f64 * NAME_ROOM) * g.1 as f64) / all, n + g.1);
        }
        groups.push(g);
    }
    let mut tops: Vec<f64> = groups.iter().flat_map(|&(at, n)| (0..n).map(move |i| at + i as f64 * NAME_ROOM)).collect();
    // None beyond the edges of the chart.
    let (mut above, mut below) = (0.0, 1.0);
    for t in tops.iter_mut() {
        *t = t.max(above);
        above = *t + NAME_ROOM;
    }
    for t in tops.iter_mut().rev() {
        *t = t.min(below);
        below = *t - NAME_ROOM;
    }
    let name = |i: usize| moves[i].label.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ' ')).to_string();
    best.iter().zip(tops).map(|(&(i, _), t)| (i, name(i), t)).collect()
}

/// `days` for the script: `30:1284,24:1299`.
fn words(days: &[(u32, i32)]) -> String {
    days.iter().map(|(ago, v)| format!("{ago}:{v}")).collect::<Vec<_>>().join(",")
}

fn pawns(v: i32) -> String {
    match v / 100 {
        0 => "0".into(),
        p if p > 0 => format!("+{p}"),
        p => format!("\u{2212}{}", -p),
    }
}

pub fn view(v: &RootsView) -> impl IntoView + use<> {
    let start = v.positions.first().cloned().unwrap_or_default();
    // A move with the replies that have a value of their own beside it.
    let mut moves: Vec<(RootRow, Vec<RootRow>)> = Vec::new();
    for r in v.positions.iter().skip(1) {
        match moves.last_mut() {
            Some(m) if r.route.len() >= 2 => m.1.push(r.clone()),
            _ => moves.push((r.clone(), Vec::new())),
        }
    }
    let chart = scale(v.positions.first().into_iter().chain(moves.iter().map(|m| &m.0))).map(|s| {
        let percent = |x: f64| format!("{}%", fmt(100.0 * x));
        let tick_values = ticks(s.0, s.1);
        let labels = tick_values.iter().map(|&t| view! { <span style=format!("top:{}", percent(top(s, t)))>{pawns(t)}</span> }).collect_view();
        let grid = tick_values
            .iter()
            .map(|&t| {
                let y = fmt(H * top(s, t));
                view! { <line class="rc-grid" x1="0" x2=W y1=y.clone() y2=y vector-effect="non-scaling-stroke"></line> }
            })
            .collect_view();
        let marks: Vec<(f64, String)> = v.chart.iter().flat_map(|c| {
            let ago = move |at: i64| (c.end.div_euclid(86_400) - at.div_euclid(86_400)) as f64;
            c.marks.iter().map(move |(at, words)| (ago(*at), words.clone())).filter(|m| m.0 > 0.0 && m.0 < f64::from(GRAPH_DAYS))
        }).collect();
        let mark_lines = marks.iter().map(|m| {
            let x = fmt(W * left(m.0));
            view! { <line class="rc-mark" x1=x.clone() x2=x y1="0" y2=H vector-effect="non-scaling-stroke"></line> }
        }).collect_view();
        let mark_words = marks.iter().map(|(ago, words)| {
            let x = left(*ago);
            let side = if x < 0.7 { format!("left:{}", percent(x)) } else { format!("right:{}", percent(1.0 - x)) };
            view! { <span class="moves-mark" style=side>{words.clone()}</span> }
        }).collect_view();
        let rows: Vec<&RootRow> = moves.iter().map(|m| &m.0).collect();
        let named = names(&rows, s);
        let lines = moves.iter().map(|(r, _)| (r, days(r))).enumerate().filter(|(_, (_, d))| !d.is_empty()).map(|(i, (r, d))| {
            let class = if named.iter().any(|n| n.0 == i) { "mv top" } else { "mv" };
            view! { <path class=class d=path(&d, s) data-mv=i data-name=r.label.clone() data-days=words(&d)></path> }
        }).collect_view();
        let ends = named
            .iter()
            .map(|(i, name, t)| view! { <span class="moves-name" data-mv=*i style=format!("top:{}", percent(*t)) aria-hidden="true">{name.clone()}</span> })
            .collect_view();
        view! {
            <div class="moves-chart">
                <div class="moves-plot" id="moves-plot">
                    <div class="moves-ticks dim" aria-hidden="true">{labels}</div>
                    <svg viewBox=format!("0 0 {W} {H}") preserveAspectRatio="none" role="img" aria-label="The value of the start position and of each first move over the last 30 days" data-days=GRAPH_DAYS data-lo=s.0 data-hi=s.1>
                        {grid}
                        {mark_lines}
                        <path class="mv-start" d=path(&days(&start), s)></path>
                        {lines}
                    </svg>
                    {mark_words}
                    {ends}
                    <i class="moves-dot" hidden=true></i>
                    <i class="moves-dot" hidden=true></i>
                    <span class="moves-tip" hidden=true></span>
                </div>
                <div class="moves-foot dim" aria-hidden="true"><span>"30 days ago"</span><span>"today"</span></div>
            </div>
        }
    });
    let row = |i: usize, r: &RootRow, replies: &[RootRow]| {
        let (week, css) = week_words(r);
        let replies = replies
            .iter()
            .map(|a| {
                let name = a.label.rsplit(' ').next().unwrap_or_default().to_string();
                view! { <a href=url(a) title=a.label.clone()>{name}" "{solved_h(a.value, a.status, a.mate)}</a> }
            })
            .collect_view();
        let any = (!replies.is_empty()).then(|| view! { <span class="moves-replies">{replies}</span> });
        view! {
            <tr data-mv=i>
                <td><a href=url(r)>{r.label.clone()}</a>{any}</td>
                <td class="n">{solved_h(r.value, r.status, r.mate)}</td>
                <td class="n"><span class=css>{week}</span></td>
            </tr>
        }
    };
    let half = moves.len().div_ceil(2);
    let tables = moves
        .chunks(half.max(1))
        .enumerate()
        .map(|(t, part)| {
            let rows = part.iter().enumerate().map(|(i, (r, replies))| row(t * half + i, r, replies)).collect_view();
            view! {
                <table class="lb-table"><tbody>
                    <tr><th>"Move"</th><th class="n">"Now"</th><th class="n">"7 days"</th></tr>
                    {rows}
                </tbody></table>
            }
        })
        .collect_view();
    let (week, css) = week_words(&start);
    let now = solved_h(start.value, start.status, start.mate);
    view! {
        <section id="first-moves">
        <div class="moves-head">
            <div class="with-help">
                <h2>"Start position"</h2>
                {help("About these values", view! {
                    <p>"In pawns, from White's side. M30 is mate in 30."</p>
                    <p>"The thick line is the start position, the others are the first moves. The two dots are the highest and the lowest value of the 30 days."</p>
                })}
            </div>
            <a class="moves-now" href=url(&start)>{now}</a>
            <span><span class=css>{week}</span>" "<span class="dim">"in 7 days"</span></span>
        </div>
        {chart}
        <div class="moves-lists">{tables}</div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Max, 30-Dec-2026: the best six lines have their names at the end.
    #[test]
    fn the_names_at_the_end_of_the_lines_do_not_touch() {
        let row = |label: &str, value: Option<i32>| RootRow { label: label.into(), value, ..Default::default() };
        let rows = [
            row("1.Nf3", Some(1_082)),
            row("1.Nh3", Some(592)),
            row("1.a4", None),
            row("1.e4", Some(303)),
            row("1.e3", Some(398)),
            row("1.d4", Some(396)),
            row("1.Nc3", Some(230)),
            row("1.f3", Some(-40)),
        ];
        let refs: Vec<&RootRow> = rows.iter().collect();
        let got = names(&refs, (0, 1_100));
        assert_eq!(got.iter().map(|n| n.1.as_str()).collect::<Vec<_>>(), ["Nf3", "Nh3", "e3", "d4", "e4", "Nc3"]);
        assert_eq!(got.iter().map(|n| n.0).collect::<Vec<_>>(), [0, 1, 4, 5, 3, 6]);
        assert!(got.windows(2).all(|w| w[1].2 - w[0].2 >= NAME_ROOM - 1e-9), "{got:?}");
        assert!((got[0].2 - top((0, 1_100), 1_082)).abs() < 1e-9, "at the end of its line");
        // e3 and d4 end at the same place: one name above it, one below it.
        let end = |v| top((0, 1_100), v);
        assert!(got[2].2 < end(398) && got[3].2 > end(396) && (got[2].2 + got[3].2 - end(398) - end(396)).abs() < 1e-9, "{got:?}");
        // All at the bottom: they go up from the edge.
        let low: Vec<RootRow> = (0..6).map(|i| row("1.a3", Some(i))).collect();
        let got = names(&low.iter().collect::<Vec<_>>(), (0, 1_100));
        assert!(got.iter().all(|n| (0.0..=1.0).contains(&n.2)) && got.windows(2).all(|w| w[1].2 - w[0].2 >= NAME_ROOM - 1e-9), "{got:?}");
    }
    use crate::read::{RootChartData, Status};

    fn row(label: &str, route: &[&str], value: i32, days: &[(u32, i32)]) -> RootRow {
        RootRow {
            label: label.into(),
            key: label.replace(' ', ""),
            route: route.iter().map(|m| m.to_string()).collect(),
            value: Some(value),
            status: Some(Status::Unknown),
            days: days.to_vec(),
            ..Default::default()
        }
    }

    /// The start position is the thick line and the number on top, a reply
    /// stands beside its move, and each move has a line and a row.
    #[test]
    fn a_line_and_a_row_for_each_move() {
        let v = RootsView {
            positions: vec![
                row("Start position", &[], 1_000, &[(30, 900), (3, 1_000)]),
                row("1. Nf3", &["g1f3"], 1_000, &[(40, 900), (3, 1_000)]),
                row("1... f6", &["g1f3", "f7f6"], 1_000, &[]),
                row("1. c4", &["c2c4"], -1_000, &[]),
                // Nobody has searched it: a row without a line.
                RootRow { value: None, ..row("1. a3", &["a2a3"], 0, &[]) },
                row("1. e4", &["e2e4"], 10_000, &[(9, 700), (1, 10_000)]),
            ],
            chart: Some(RootChartData {
                end: 40 * 86_400 + 60,
                marks: vec![(37 * 86_400, "new net".into()), (9, "old".into())],
                ..Default::default()
            }),
            ..Default::default()
        };
        let html = view(&v).to_html().replace("<!>", "");
        // The scale is -10 to +10 pawns with a twentieth more on each side.
        assert!(html.contains("data-lo=\"-1100\" data-hi=\"1100\""), "{html}");
        // Three lines, each with its name at the end.
        assert_eq!((html.matches("class=\"mv top\"").count(), html.matches("class=\"mv\"").count()), (3, 0));
        assert_eq!(html.matches("class=\"moves-name\"").count(), 3);
        assert!(html.contains("%;\">Nf3</span>"), "{html}");
        assert!(html.contains("d=\"M0 30.9H871V15.5H967.7V15.5H1000\" class=\"mv-start\""), "{html}");
        assert!(html.contains("data-name=\"1. Nf3\" data-days=\"30:900,3:1000,0:1000\""), "{html}");
        assert!(html.contains("data-name=\"1. c4\" data-days=\"30:-1000\""), "a flat line: {html}");
        assert!(html.contains("1. Nf3</a><span class=\"moves-replies\"><a href=\"/atomicdb/explore/1...f6/?play=g1f3,f7f6\" title=\"1... f6\">f6 +10.00</a>"), "{html}");
        assert_eq!((html.matches("<tr data-mv").count(), html.matches(">Move<").count()), (4, 2));
        // Three days ago, on the side with more room; the other is too old.
        assert!(html.contains("style=\"right:12.9%;\">new net<") && !html.contains("old"), "{html}");
        assert!(html.contains(">+10<") && html.contains(">0<") && html.contains(">\u{2212}10<"), "{html}");
    }

    #[test]
    fn whole_pawns_at_the_side() {
        assert_eq!(ticks(-966, 1_431), [-500, 0, 500, 1_000]);
        assert_eq!(ticks(-30, 180), [0, 100]);
    }
}
