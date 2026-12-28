//! v1 `roots/` (roots.html): the start position and its first moves, the
//! main line, and every named opening with its votes, values from White's
//! side in pawns.
//!
//! Not yet: the best-record chart (`_root_chart.html`, needs the progress
//! snapshots) and the main line by day.

use super::{Page, help, html};
use crate::format::pawns_white;
use crate::pages::shell::Meta;
use crate::read::*;
use leptos::prelude::*;

/// v1 `value_h`: pawns from White's side, or the verdict.
pub fn value_h(value: Option<i32>, status: Option<Status>) -> String {
    match status {
        Some(Status::WhiteWin) => "White win".into(),
        Some(Status::BlackWin) => "Black win".into(),
        Some(Status::Draw) => "Draw".into(),
        _ => value.map(pawns_white).unwrap_or_else(|| "\u{2014}".into()),
    }
}

/// [`value_h`] with the mate length of a win (`mate`, plies): `White win · M30`.
fn solved_h(value: Option<i32>, status: Option<Status>, mate: Option<u32>) -> String {
    let v = value_h(value, status);
    match (status, mate) {
        (Some(Status::WhiteWin | Status::BlackWin), Some(m)) => format!("{v} \u{b7} {}", crate::format::verdict_mate(m)),
        _ => v,
    }
}

/// Orders the wins of one side by mate length, best for White highest; a
/// win of unknown length goes below the known White wins and above the known
/// Black ones.
fn mate_rank(value: i32, mate: Option<u32>) -> f64 {
    let m = f64::from(mate.unwrap_or(u32::from(u16::MAX)));
    if value < 0 { m } else { -m }
}

/// Days the graph of a row goes back.
pub const GRAPH_DAYS: u32 = 30;

/// The value a row had `ago` days ago, from the days it changed.
fn value_at(days: &[(u32, i32)], ago: u32) -> Option<i32> {
    days.iter().rev().find(|d| d.0 >= ago).map(|d| d.1)
}

/// How far the value moved in the last 7 days, in centipawns; of a position
/// kept for less, since its first day.  `None` with no days, and for a
/// solved position (its value is a verdict).
fn week(r: &RootRow) -> Option<i32> {
    if r.status.is_some_and(Status::is_closed) {
        return None;
    }
    let then = value_at(&r.days, 7).or_else(|| r.days.first().map(|d| d.1))?;
    // A proof that was taken back is no eval to measure from.
    (then.abs() < 10_000).then(|| r.value.map(|v| v - then)).flatten()
}

const GRAPH_W: f64 = 72.0;
const GRAPH_H: f64 = 20.0;

/// The tiny graph of a row: a step line over the last [`GRAPH_DAYS`] days,
/// each row on its own scale (at least one pawn tall, so that noise stays
/// flat).  `None` with fewer than two days.
fn graph(r: &RootRow) -> Option<String> {
    // A verdict is drawn at the edge of the evals.
    let open: Vec<i32> = r.days.iter().map(|d| d.1).filter(|v| v.abs() < 10_000).collect();
    let (lo, hi) = (*open.iter().min()?, *open.iter().max()?);
    if r.days.len() < 2 {
        return None;
    }
    let pad = (100 - (hi - lo)).max(0) / 2;
    let (lo, hi) = (f64::from(lo - pad), f64::from(hi + pad));
    let x = |ago: u32| GRAPH_W * (1.0 - f64::from(ago.min(GRAPH_DAYS)) / f64::from(GRAPH_DAYS));
    let y = |v: i32| 1.5 + (GRAPH_H - 3.0) * (hi - f64::from(v).clamp(lo, hi)) / (hi - lo).max(1.0);
    let mut path = String::new();
    for &(ago, v) in &r.days {
        path.push_str(&if path.is_empty() { format!("M{:.1} {:.1}", x(ago), y(v)) } else { format!("H{:.1}V{:.1}", x(ago), y(v)) });
    }
    path.push_str(&format!("H{GRAPH_W}"));
    Some(path)
}

/// The graph and the 7 days of a row, a column each (Max, 28-Dec-2026).
fn week_cell(r: &RootRow) -> impl IntoView + use<> {
    let line = graph(r).map(|d| {
        view! { <svg class="row-graph" viewBox=format!("0 0 {GRAPH_W} {GRAPH_H}") width=GRAPH_W height=GRAPH_H aria-hidden="true"><path d=d/></svg> }
    });
    let (words, css) = match week(r) {
        Some(0) => ("0.00".to_string(), "dim"),
        Some(m) => (pawns_white(m), if m > 0 { "up" } else { "down" }),
        None => ("\u{2014}".to_string(), "dim"),
    };
    view! {
        <td class="n">{line}</td>
        <td class="n week-cell" title=r.changes.map(|c| format!("The value has changed {c} times"))><span class=css>{words}</span></td>
    }
}

/// `Y-m-d H:i` of an ISO time (UTC).
fn minute(iso: &str) -> String {
    iso.get(..16).map(|s| s.replace('T', " ")).unwrap_or_default()
}

/// v1 `roots._daily_history` preview: the first 12 plies, numbered, then
/// a no-break space and `…` when the line goes on (the ellipsis never wraps
/// alone).
pub fn preview(san: &str) -> String {
    const PLIES: usize = 12;
    let mut out = Vec::new();
    let mut plies = 0;
    let mut more = false;
    for tok in san.split_whitespace() {
        let is_number = tok.ends_with('.') && tok.trim_end_matches('.').chars().all(|c| c.is_ascii_digit());
        if !is_number {
            if plies == PLIES {
                more = true;
                break;
            }
            plies += 1;
        } else if plies == PLIES {
            more = true;
            break;
        }
        out.push(tok);
    }
    let mut s = out.join(" ");
    if more {
        s.push_str("\u{a0}\u{2026}");
    }
    s
}

/// v1 `roots.PLAY_LINK_MAX_PLIES`: a longer line links without `?play=`.
/// The explorer's `PLAY_ROUTE_MAX_PLIES` (150 since 21-Dec-2026; checked
/// against it in `store_site::live`).
pub const PLAY_LINK_MAX_PLIES: usize = 150;

/// `Y-m-d` of an ISO time (UTC).
fn day(iso: &str) -> String {
    iso.get(..10).unwrap_or_default().to_string()
}

/// The moves of a named opening: the line people reach it by, or its own.
pub(super) fn moves(r: &RootRow) -> String {
    r.route_san.clone().filter(|l| !l.is_empty()).unwrap_or_else(|| r.line_san.clone())
}

pub(super) fn url(r: &RootRow) -> String {
    if r.route.is_empty() || r.route.len() > PLAY_LINK_MAX_PLIES {
        format!("/atomicdb/explore/{}/", r.key)
    } else {
        format!("/atomicdb/explore/{}/?play={}", r.key, r.route.join(","))
    }
}

fn at_cell(v: String, at: &Option<String>) -> impl IntoView + use<> {
    let at = at.as_deref().map(day);
    view! { <td class="n">{v}{at.map(|a| view! { <div class="dim contrib-spec" style="white-space:normal">{a}</div> })}</td> }
}

/// Columns of the openings table (v1 `roots.SORTS`): the name and whether a
/// click sorts it highest first.  In the header's order.
const SORTS: [(&str, bool); 6] = [("name", false), ("disputed", true), ("now", true), ("best", true), ("worst", false), ("week", true)];

/// v1 `_attach_votes` `dispute`: `(down, -share of thumbs up)` of a name
/// with a vote, `None` otherwise.
fn dispute(r: &RootRow) -> Option<(u32, f64)> {
    let (up, down) = (r.votes_up?, r.votes_down.unwrap_or(0));
    let total = up + down;
    (total > 0).then(|| (down, -(f64::from(up) / f64::from(total))))
}

/// v1 `roots._sorted`: `(rows, column, descending)`.  Rows are ordered by
/// name first; the rows without the sorted value go last either way; ties
/// keep name order.  An unknown sort, or more than one `-`, sorts by name.
fn sort_openings(mut rows: Vec<RootRow>, sort: &str) -> (Vec<RootRow>, &'static str, bool) {
    let column = sort.trim_start_matches('-');
    let (column, sort) = match SORTS.iter().find(|(name, _)| *name == column) {
        Some(&(name, _)) if sort.matches('-').count() <= 1 => (name, sort),
        _ => ("name", "name"),
    };
    let mut descending = SORTS.iter().find(|(name, _)| *name == column).map(|c| c.1).unwrap_or(false);
    if sort.starts_with('-') {
        descending = !descending;
    }
    rows.sort_by_cached_key(|r| (r.label.to_lowercase(), r.line_san.clone()));
    if column == "name" {
        if descending {
            rows.reverse();
        }
        return (rows, column, descending);
    }
    let key = |r: &RootRow| -> Option<(f64, f64)> {
        match column {
            "now" => r.value.map(|v| (f64::from(v), mate_rank(v, r.mate))),
            "best" => r.best_value.map(|v| (f64::from(v), mate_rank(v, r.best_mate))),
            "worst" => r.worst_value.map(|v| (f64::from(v), mate_rank(v, r.worst_mate))),
            "week" => week(r).map(|v| (f64::from(v.abs()), 0.0)),
            _ => dispute(r).map(|(d, s)| (f64::from(d), s)),
        }
    };
    let (mut known, unknown): (Vec<RootRow>, Vec<RootRow>) = rows.into_iter().partition(|r| key(r).is_some());
    known.sort_by(|a, b| {
        let o = key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal);
        if descending { o.reverse() } else { o }
    });
    known.extend(unknown);
    (known, column, descending)
}

/// v1 `roots.VOTE_MESSAGES`: what a name vote sent without the page's script
/// did (`?voted=`, from `names/vote/<key>/`).
pub fn vote_message(status: &str) -> Option<&'static str> {
    Some(match status {
        "voted" => "Your vote is in.",
        "withdrawn" => "Your vote is withdrawn.",
        "rate-limited" => "Too many votes from your network on this name.",
        "unnamed" => "That position has no name of its own any more.",
        "invalid" => "That vote was not understood.",
        _ => return None,
    })
}

pub fn render(v: RootsView, sort: &str) -> Page {
    render_voted(v, sort, "")
}

/// The page with the answer of a name vote (`?voted=`).
pub fn render_voted(v: RootsView, sort: &str, voted: &str) -> Page {
    let vote_message = vote_message(voted);
    let (openings, column, descending) = sort_openings(v.openings.clone(), sort);
    // What the vote buttons send back (v1 `context['sort']`).
    let sort = if SORTS.iter().any(|(k, _)| *k == sort.trim_start_matches('-')) { sort.to_string() } else { "name".to_string() };
    let since = v.since.as_deref().map(day);
    // v1: each header sorts by its column; the column in force flips.
    let link = |k: &str, default_descending: bool| {
        if k != column {
            k.to_string()
        } else if descending == default_descending {
            format!("-{k}")
        } else {
            k.to_string()
        }
    };
    let arrow = |k: &str| match (k == column, descending) {
        (false, _) => "",
        (true, true) => " \u{25be}",
        (true, false) => " \u{25b4}",
    };
    let head = SORTS.map(|(k, d)| (link(k, d), arrow(k)));
    let n_openings = openings.len();
    let body = html(move || {
        let rows = v
            .positions
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let indent = (r.route.len() >= 2).then_some("padding-left:1.6rem");
                let label = if i == 0 { view! { <strong>{r.label.clone()}</strong> }.into_any() } else { r.label.clone().into_any() };
                view! {
                    <tr>
                        <td style=indent><a href=url(r)>{label}</a></td>
                        <td class="n">{solved_h(r.value, r.status, r.mate)}</td>
                        {at_cell(solved_h(r.best_value, r.best_status, r.best_mate), &r.best_at)}
                        {at_cell(solved_h(r.worst_value, r.worst_status, r.worst_mate), &r.worst_at)}
                        {week_cell(r)}
                    </tr>
                }
            })
            .collect_view();
        let main_line = match &v.main_line {
            Some(l) => view! {
                <p>
                    <strong>{value_h(l.value, l.status)}</strong>
                    {format!(" \u{b7} {} {}", l.plies, crate::format::plies_word(l.plies))}
                    {l.end_text.clone().map(|t| format!(" \u{b7} {t}"))}
                    " "<span class="dim">{format!("\u{b7} recorded {} UTC", minute(&l.at))}</span>
                </p>
                {(!l.san.is_empty()).then(|| view! { <p style="margin-top:.5rem">{l.san.clone()}</p> })}
                {l.end_key.clone().map(|k| {
                    let play = if l.end_play.is_empty() { String::new() } else { format!("?play={}", l.end_play) };
                    view! { <p class="dim lb-foot"><a href=format!("/atomicdb/explore/{k}/{play}")>"Open the last position of the line"</a></p> }
                })}
            }
            .into_any(),
            None => view! { <p class="dim">"Nothing recorded yet."</p> }.into_any(),
        };
        let chart = v.chart.as_ref().and_then(super::root_chart::measure).map(super::root_chart::view);
        let history = if v.history.is_empty() {
            view! { <p class="dim">"Nothing recorded yet."</p> }.into_any()
        } else {
            let rows = v
                .history
                .iter()
                .map(|h| {
                    view! {
                        <tr>
                            <td style="white-space:nowrap">{h.day.clone()}</td>
                            <td class="n">{value_h(h.value, h.status)}</td>
                            <td class="n">{h.plies}</td>
                            <td title=h.san.clone()>{preview(&h.san)}</td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <div class="contrib-scroll"><table class="lb-table"><tbody>
                    <tr><th>"Day"</th><th class="n">"Value"</th><th class="n">"Plies"</th><th>"Line"</th></tr>
                    {rows}
                </tbody></table></div>
            }
            .into_any()
        };
        let open_rows = openings
            .iter()
            .map(|r| {
                let mut spec = moves(r);
                if r.community {
                    if !spec.is_empty() {
                        spec.push_str(" \u{b7} ");
                    }
                    spec.push_str(&format!("community name \u{b7} named by {}", r.named_by.clone().unwrap_or_default()));
                }
                if !r.present {
                    if !spec.is_empty() {
                        spec.push_str(" \u{b7} ");
                    }
                    spec.push_str("not in the tree yet");
                }
                let votable = r.votes_up.is_some();
                let marks = votable.then(|| {
                    view! { <div class="namevote-marks"><span class="namevote-flag" hidden=!r.under_review.unwrap_or(false)>"under review"</span></div> }
                });
                let vote = votable.then(|| {
                    let label = r.label.clone();
                    view! {
                        <form class="namevote" method="post" action=format!("/atomicdb/names/vote/{}/", r.key) data-key=r.key.clone()>
                            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                            <input type="hidden" name="sort" value=sort.clone()/>
                            <input type="hidden" name="toggle" value="1"/>
                            <button class="namevote-btn" name="vote" value="up" aria-pressed="false" title="Good name" aria-label=format!("Thumbs up for {label}")>
                                "\u{1f44d}"<span class="namevote-n">{r.votes_up.unwrap_or(0)}</span>
                            </button>
                            <button class="namevote-btn" name="vote" value="down" aria-pressed="false" title="Not a good name" aria-label=format!("Thumbs down for {label}")>
                                "\u{1f44e}"<span class="namevote-n">{r.votes_down.unwrap_or(0)}</span>
                            </button>
                        </form>
                    }
                });
                view! {
                    <tr id=format!("op-{}", r.key)>
                        <td style="overflow-wrap:anywhere"><a href=url(r)>{r.label.clone()}</a><div class="dim contrib-spec">{spec}</div>{marks}</td>
                        <td class="namevote-cell">{vote}</td>
                        <td class="n">{solved_h(r.value, r.status, r.mate)}</td>
                        {at_cell(solved_h(r.best_value, r.best_status, r.best_mate), &r.best_at)}
                        {at_cell(solved_h(r.worst_value, r.worst_status, r.worst_mate), &r.worst_at)}
                        {week_cell(r)}
                    </tr>
                }
            })
            .collect_view();
        let h = head.clone();
        let th = move |i: usize, label: &'static str, title: Option<&'static str>| {
            view! { <a href=format!("?sort={}#openings", h[i].0) title=title>{label}</a>{h[i].1} }
        };
        view! {
            <nav class="page-tabs" aria-label="Sections">
                <a href="#first-moves">"First moves"</a>
                <a href="#main-line">"Main line"</a>
                <a href="#openings">"Named openings"</a>
            </nav>
            <script inner_html=TABS_JS></script>
            <section id="first-moves">
            <div class="with-help">
                <h2>"Start position and first moves"</h2>
                {help("About these values", view! {
                    <p>"In pawns, from White's side. M30 is mate in 30."</p>
                    <p>{match since {
                        Some(d) => format!("Best and worst are the highest and lowest value since {d}, with the day."),
                        None => "Best and worst start with the first values recorded.".to_string(),
                    }}</p>
                    <p>"For a solved position they are its shortest and longest mate."</p>
                    <p>"The graph shows the value over the last 30 days. The last column is the change in the last 7 days."</p>
                })}
            </div>
            <div class="contrib-scroll">
                <table class="lb-table"><tbody>
                    <tr><th>"Position"</th><th class="n">"Now"</th><th class="n">"Best"</th><th class="n">"Worst"</th><th class="n">"30 days"</th><th class="n">"7 days"</th></tr>
                    {rows}
                </tbody></table>
            </div>
            </section>
            <section id="main-line">
            <div class="with-help">
                <h2>"Main line"</h2>
                {help("About the main line", view! {
                    <p>{format!("The best known move at each step from the start position, until a solved position or {} plies. Recorded every hour.", v.max_plies)}</p>
                })}
            </div>
            {main_line}
            {chart}
            <details id="main-line-by-day">
                <summary><h2 style="display:inline-block">"Main line by day"</h2></summary>
                {history}
            </details>
            </section>
            <section id="openings">
            <div class="with-help">
                <h2>"Named openings"</h2>
                {help("About the named openings", view! {
                    <p>{format!("The {n_openings} positions with a name, from the opening catalogue or from the community. The values work as in \u{201c}First moves\u{201d}.")}</p>
                })}
                <details class="help" name="help" id="name-votes">
                    <summary>"How votes work"</summary>
                    <div>
                        <p>"One vote per person and name. Press your thumb again to take it back."</p>
                        <p>{format!("A name with {} votes or more, three quarters of them down, goes to a poll in ", v.name_min_votes)}<strong>"#opening-names"</strong>" on Discord. A moderator then decides."</p>
                        <p><a href=format!("?sort={}#openings", head[1].0)>"Show the most disputed names"</a></p>
                    </div>
                </details>
            </div>
            <input type="search" id="opening-filter" class="page-filter" placeholder="Find a name or a line" aria-label="Find a name or a line" hidden=true/>
            {vote_message.map(|m| view! { <p class="campaign-status" role="status">{m}</p> })}
            <div class="contrib-scroll">
                <table class="lb-table namevote-table" data-votes-url="/atomicdb/names/votes/"><tbody>
                    <tr>
                        <th style="width:40%">{th(0, "Opening", None)}</th>
                        <th class="namevote-head">{th(1, "Votes", Some("Most thumbs down first"))}</th>
                        <th class="n">{th(2, "Now", None)}</th>
                        <th class="n">{th(3, "Best", None)}</th>
                        <th class="n">{th(4, "Worst", None)}</th>
                        <th class="n">"30 days"</th>
                    <th class="n">{th(5, "7 days", Some("The biggest moves first"))}</th>
                    </tr>
                    {open_rows}
                </tbody></table>
            </div>
            </section>
            <script inner_html=FILTER_JS></script>
        }
    });
    Page {
        meta: Meta { title: "AtomicDB, start position and openings".into(), extra_scripts: String::new(), ..Default::default() },
        main_class: "",
        body,
        // v1 loads name-votes.js on this page.
        scripts: vec!["/static/atomicdb/name-votes.js"],
    }
}

/// One section at a time (seaside_cliff, 27-Dec-2026).  The address keeps
/// working as before: `#openings`, `#op-<key>`, `#name-votes`,
/// `#main-line-by-day` and `?sort=` open their own section.  Without
/// JavaScript the page shows them all.
const TABS_JS: &str = r##"(function () {
  var root = document.documentElement;
  function show() {
    var h = location.hash.slice(1);
    var now = h === "openings" || h === "name-votes" || h.slice(0, 3) === "op-" ? "openings"
      : h.slice(0, 9) === "main-line" ? "main-line"
      : !h && location.search.indexOf("sort=") > 0 ? "openings" : "first-moves";
    root.dataset.rootsTab = now;
    document.querySelectorAll(".page-tabs a").forEach(function (a) {
      if (a.hash === "#" + now) a.setAttribute("aria-current", "true");
      else a.removeAttribute("aria-current");
    });
    var target = h && document.getElementById(h);
    if (target && target.tagName === "DETAILS") target.open = true;
    return target;
  }
  show();
  window.addEventListener("hashchange", function () {
    var target = show();
    if (target && target.tagName !== "SECTION") target.scrollIntoView();
  });
}());"##;

/// The box that narrows the 500 names.
const FILTER_JS: &str = r##"(function () {
  var box = document.getElementById("opening-filter");
  if (!box) return;
  box.hidden = false;
  box.addEventListener("input", function () {
    var words = box.value.toLowerCase().split(/\s+/).filter(Boolean);
    document.querySelectorAll('tr[id^="op-"]').forEach(function (row) {
      var text = row.cells[0].textContent.toLowerCase();
      row.hidden = !words.every(function (w) { return text.indexOf(w) >= 0; });
    });
  });
}());"##;

#[cfg(test)]
mod tests {
    use super::*;

    /// Max, 27-Dec-2026: how far a row moved in 7 days, and its graph.
    #[test]
    fn a_row_shows_its_week() {
        let row = |days: &[(u32, i32)], value, status| RootRow {
            days: days.to_vec(),
            value: Some(value),
            status: Some(status),
            ..Default::default()
        };
        let r = row(&[(40, 100), (9, 150), (3, 180), (0, 200)], 200, Status::Unknown);
        assert_eq!(week(&r), Some(50));
        assert_eq!(graph(&r).as_deref(), Some("M0.0 18.5H50.4V10.0H64.8V4.9H72.0V1.5H72"));
        // Kept for two days only: since the first.
        assert_eq!(week(&row(&[(2, 100), (1, 90)], 90, Status::Unknown)), Some(-10));
        assert_eq!((week(&row(&[], 90, Status::Unknown)), graph(&row(&[(0, 90)], 90, Status::Unknown))), (None, None));
        // Solved: no number, and the graph ends at its edge.
        let r = row(&[(9, 700), (1, 10_000)], 10_000, Status::WhiteWin);
        assert_eq!((week(&r), graph(&r).as_deref()), (None, Some("M50.4 10.0H69.6V1.5H72")));
    }

    #[test]
    fn values() {
        assert_eq!(value_h(Some(1184), Some(Status::Unknown)), "+11.84");
        assert_eq!(value_h(None, Some(Status::Draw)), "Draw");
        assert_eq!(value_h(None, None), "\u{2014}");
        assert_eq!(minute("2026-11-18T14:39:15.027802+00:00"), "2026-11-18 14:39");
        assert_eq!(solved_h(Some(10_000), Some(Status::WhiteWin), Some(59)), "White win \u{b7} M30");
        assert_eq!(solved_h(Some(-10_000), Some(Status::BlackWin), None), "Black win");
        assert_eq!(solved_h(Some(1184), Some(Status::Unknown), Some(59)), "+11.84");
    }

    #[test]
    fn the_wins_sort_by_mate_length() {
        let row = |label: &str, value: i32, status: Status, mate: Option<u32>| RootRow {
            label: label.into(),
            value: Some(value),
            status: Some(status),
            mate,
            ..Default::default()
        };
        let rows = vec![
            row("a slow white", 10_000, Status::WhiteWin, Some(80)),
            row("b eval", 400, Status::Unknown, None),
            row("c quick black", -10_000, Status::BlackWin, Some(20)),
            row("d white, no length", 10_000, Status::WhiteWin, None),
            row("e quick white", 10_000, Status::WhiteWin, Some(30)),
            row("f slow black", -10_000, Status::BlackWin, Some(70)),
        ];
        let (sorted, column, descending) = sort_openings(rows, "now");
        let order: String = sorted.iter().map(|r| &r.label[..1]).collect();
        assert_eq!((order.as_str(), column, descending), ("eadbfc", "now", true));
    }
}
