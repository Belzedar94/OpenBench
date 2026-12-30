//! `contributors/`: who searched, for the last 24 hours, the last seven days
//! or all time: one bar of the whole fleet and one line per account, with
//! what its searches solved and the reader's own row always there (Max,
//! 30-Dec-2026).

use super::{Page, html};
use crate::format::{human, query_value, thousands};
use crate::pages::shell::{Meta, User};
use crate::read::*;
use leptos::prelude::*;

/// Rows before the rest is folded behind "Show N more".
const SHOWN: usize = 10;

/// What the page is ordered by.
#[derive(Clone, Copy, PartialEq)]
enum By {
    Nodes,
    Searches,
    Solved,
    Mate,
}

impl By {
    fn of(sort: &str) -> By {
        match sort {
            "searches" => By::Searches,
            "solved" => By::Solved,
            "mate" => By::Mate,
            _ => By::Nodes,
        }
    }

    fn param(self) -> &'static str {
        match self {
            By::Nodes => "",
            By::Searches => "searches",
            By::Solved => "solved",
            By::Mate => "mate",
        }
    }

    fn value(self, r: &Row) -> u64 {
        match self {
            By::Nodes => r.nodes,
            By::Searches => r.searches,
            By::Solved => r.solved.n,
            By::Mate => r.solved.best.as_ref().map_or(0, |b| b.mate),
        }
    }
}

struct Row {
    user: String,
    nodes: u64,
    searches: u64,
    solved: SolvedRow,
}

fn address(since: &str, by: By) -> String {
    let q: Vec<String> =
        [("since", since), ("sort", by.param())].iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={v}")).collect();
    if q.is_empty() { "/atomicdb/contributors/".into() } else { format!("/atomicdb/contributors/?{}", q.join("&")) }
}

fn profile(user: &str) -> String {
    format!("/atomicdb/user/{}/", query_value(user))
}

fn share_text(nodes: u64, fleet: u64) -> String {
    let share = if fleet > 0 { 100.0 * nodes as f64 / fleet as f64 } else { 0.0 };
    if nodes > 0 && share < 0.05 { "<0.1%".into() } else { format!("{share:.1}%") }
}

/// What row `i` still needs for the place above it.
fn missing(rows: &[Row], i: usize, by: By) -> Option<String> {
    let above = by.value(rows.get(i.checked_sub(1)?)?);
    let left = above.saturating_sub(by.value(&rows[i]));
    let what = match by {
        By::Nodes => "nodes",
        By::Searches => "searches",
        By::Solved => "solved positions",
        By::Mate => return None,
    };
    (left > 0).then(|| format!("{} {what} to #{i}", human(left)))
}

fn row(rows: &[Row], i: usize, by: By, fleet: u64, mine: bool) -> AnyView {
    let r = &rows[i];
    let next = mine.then(|| missing(rows, i, by)).flatten().map(|t| view! { <span class="lead-next">{t}</span> });
    let best = match &r.solved.best {
        Some(b) => view! {
            <a class="lead-best" href=format!("/atomicdb/explore/{}/", b.key) title=b.name.clone()><b>{format!("M{}", b.mate)}</b><span>{b.name.clone()}</span></a>
        }
        .into_any(),
        None => view! { <span class="lead-best">"\u{2013}"</span> }.into_any(),
    };
    view! {
        <div class=if mine { "lead-row mine" } else { "lead-row" }>
            <span>{i + 1}</span>
            <span><a class="lead-name" href=profile(&r.user)>{r.user.clone()}</a>{next}</span>
            <span>{human(r.nodes)}</span>
            <span>{share_text(r.nodes, fleet)}</span>
            <span>{thousands(r.searches)}</span>
            <span class="lead-solved">{human(r.solved.n)}</span>
            {best}
        </div>
    }
    .into_any()
}

fn head(since: &str, by: By) -> impl IntoView + use<> {
    let col = |of: By, name: &str, title: &'static str| {
        let on = of == by;
        view! { <span><a href=address(since, of) title=title aria-current=on.then_some("true")>{name.to_string()}{on.then_some(" \u{25be}")}</a></span> }
    };
    view! {
        <div class="lead-row lead-head">
            <span>"#"</span>
            <span>"Contributor"</span>
            {col(By::Nodes, "Nodes", "Engine nodes that the workers of the account searched")}
            <span>"Share"</span>
            {col(By::Searches, "Searches", "Searches that the workers of the account finished")}
            {col(By::Solved, "Solved", "Positions that these searches closed: the whole line to a mate counts")}
            {col(By::Mate, "Longest mate", "The longest mate among the solved positions")}
        </div>
    }
}

pub fn render(lb: Leaderboard, solved: SolvedBoard, since: &str, sort: &str, user: Option<&User>) -> Page {
    let any = !lb.all_time.is_empty();
    let (since, time, rows) = match since {
        "week" => ("week", "in 7 days", lb.week),
        "all" => ("all", "in all", lb.all_time),
        _ => ("", "in 24 hours", lb.last_24h),
    };
    let by = By::of(sort);
    let SolvedBoard { by: mut of, note } = solved;
    let mut rows: Vec<Row> = rows
        .into_iter()
        .map(|r| Row { solved: of.remove(&r.user).unwrap_or_default(), user: r.user, nodes: r.nodes, searches: r.tasks })
        .collect();
    let fleet: u64 = rows.iter().map(|r| r.nodes).sum();
    let me = user.map(|u| u.username.clone());
    let body = html(move || {
        let tabs = [("", "24 hours"), ("week", "7 days"), ("all", "All time")]
            .map(|(k, label)| view! { <a href=address(k, by) aria-current=(k == since).then_some("true")>{label}</a> })
            .collect_view();
        let n = rows.len();
        let table = if n == 0 {
            view! { <p class="dim">"No worker has searched anything in this time."</p> }.into_any()
        } else {
            let mine = |r: &Row| me.as_deref() == Some(&*r.user);
            rows.sort_by(|a, b| b.nodes.cmp(&a.nodes).then_with(|| a.user.cmp(&b.user)));
            // Forty slivers say nothing: what is below 1 % is one piece.
            let (big, small): (Vec<&Row>, Vec<&Row>) = rows.iter().partition(|r| r.nodes >= fleet / 100 || mine(r));
            let (big, small) = if small.len() > 1 { (big, small) } else { (rows.iter().collect(), Vec::new()) };
            let mut parts: Vec<_> = big.iter().map(|r| (r.user.clone(), profile(&r.user), r.nodes, mine(r))).collect();
            if !small.is_empty() {
                parts.push((format!("{} others", small.len()), String::new(), small.iter().map(|r| r.nodes).sum(), false));
            }
            let bar = super::queue::share_bar(parts);
            rows.sort_by_key(|r| std::cmp::Reverse(by.value(r)));
            let one = |i: usize| row(&rows, i, by, fleet, mine(&rows[i]));
            let more = (n > SHOWN).then(|| {
                view! { <details class="lead-more"><summary>{format!("Show {} more", n - SHOWN)}</summary>{(SHOWN..n).map(one).collect_view()}</details> }
            });
            // Below the fold only while the rest is folded.
            let own = rows.iter().position(mine).filter(|i| *i >= SHOWN).map(|i| view! { <div class="lead-own">{one(i)}</div> });
            view! {
                <div class="dim queue-bar-title">
                    <span>{format!("{} nodes {time}", human(fleet))}</span>
                    <span>{format!("{n} account{}", if n == 1 { "" } else { "s" })}</span>
                </div>
                {bar}
                {head(since, by)}
                {(0..n.min(SHOWN)).map(one).collect_view()}
                {more}
                {own}
                {note.map(|t| view! { <p class="dim lb-foot">{t}</p> })}
            }
            .into_any()
        };
        view! {
            <h2 id="contributors" style="margin-top:0">"Contributors "
                <a href="/atomicdb/workers/" style="font-size:.8rem;font-weight:400" title="Every active worker, what it is searching and who asked for it">"active workers"</a>
            </h2>
            {if any {
                view! { <nav class="page-tabs" aria-label="Time">{tabs}</nav><section>{table}</section> }.into_any()
            } else {
                view! { <p class="dim">"No worker has searched anything yet. Run the AtomicDB client and the machines under your account show up here, with what they searched."</p> }.into_any()
            }}
        }
    });
    Page {
        meta: Meta { title: "Contributors \u{b7} AtomicDB".into(), suggestions_link: true, ..Default::default() },
        main_class: "",
        body,
        scripts: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(sort: &str, user: Option<&str>) -> String {
        let row = |i: u64| ContributorRow { user: format!("w{i:02}"), nodes: 5_000_000_000 * (20 - i), tasks: 10 * i, machines: 0 };
        let rows: Vec<_> = (1..=14).map(row).collect();
        let lb = Leaderboard { last_24h: rows.clone(), week: vec![], all_time: rows };
        let best = |mate| Some(BestSolve { key: "ab".repeat(32), name: "Lesha Spam".into(), mate });
        let by = [("w03", 40, best(25)), ("w12", 900, best(9)), ("w13", 7, None)]
            .map(|(u, n, best)| (u.to_string(), SolvedRow { n, best }))
            .into_iter()
            .collect();
        let user = user.map(|u| User { id: 1, username: u.into(), is_staff: false, approver: false });
        let solved = SolvedBoard { by, note: Some("Solved positions are counted since 31 December.".into()) };
        render(lb, solved, "", sort, user.as_ref()).body.replace("<!>", "").replace("<!---->", "")
    }

    /// Max, 30-Dec-2026: "ur own row always on the page even if ur 40th,
    /// with how much is missing to the next one".
    #[test]
    fn the_own_row_is_always_there() {
        let (own, other) = (page("", Some("w12")), page("", None));
        assert_eq!(own.matches(">w12</a>").count(), 2, "folded and below: {own}");
        assert!(own.contains("<div class=\"lead-own\">") && own.contains(">5.00B nodes to #11</span>"), "{own}");
        assert!(!other.contains("lead-own") && !other.contains(" to #") && other.contains("Show 4 more"), "{other}");
        // Among the first ten it is only marked.
        let high = page("", Some("w03"));
        assert!(high.contains("lead-row mine") && !high.contains("lead-own") && high.contains(">5.00B nodes to #2</span>"), "{high}");
        // The first has nobody above.
        assert!(!page("", Some("w01")).contains(" to #"));
    }

    #[test]
    fn a_click_on_a_column_orders_by_it() {
        let first = |p: &str| {
            let rows = &p[p.find("lead-row lead-head").unwrap()..];
            rows[rows.find("lead-name").unwrap()..].split(['>', '<']).nth(1).unwrap().to_string()
        };
        assert_eq!([first(&page("", None)), first(&page("searches", None))], ["w01", "w14"]);
        assert_eq!([first(&page("solved", None)), first(&page("mate", None))], ["w12", "w03"]);
        let p = page("solved", Some("w03"));
        assert!(
            p.contains("860 solved positions to #1") && p.contains("href=\"/atomicdb/contributors/?since=week&amp;sort=solved\""),
            "{p}"
        );
        assert!(p.contains("<b>M25</b><span>Lesha Spam</span>") && p.contains(&format!("/atomicdb/explore/{}/", "ab".repeat(32))), "{p}");
        assert!(p.contains("counted since 31 December"));
    }

    /// What is below 1 % is one piece of the bar, but for the reader's own.
    #[test]
    fn small_accounts_share_a_piece_of_the_bar() {
        let row = |(user, nodes): (&str, u64)| ContributorRow { user: user.into(), nodes, tasks: 1, machines: 0 };
        let bar = |me: &str| {
            let rows: Vec<_> = [("big", 9_000), ("amy", 30), ("bob", 20), ("cat", 10)].map(row).into();
            let lb = Leaderboard { last_24h: rows.clone(), week: vec![], all_time: rows };
            let user = User { id: 1, username: me.into(), is_staff: false, approver: false };
            let body = render(lb, SolvedBoard::default(), "", "", Some(&user)).body.replace("<!>", "");
            let from = body.find("class=\"queue-bar\"").unwrap();
            body[from..from + body[from..].find("</div>").unwrap()].to_string()
        };
        let (all, own) = (bar("someone"), bar("bob"));
        assert!(all.matches("<a ").count() == 2 && all.contains("title=\"3 others: 60 nodes, 0.7%\""), "{all}");
        assert!(all.matches("href=").count() == 1, "the others have no page: {all}");
        assert!(own.matches("<a ").count() == 3 && own.contains("2 others") && own.contains("/atomicdb/user/bob/"), "{own}");
    }

    #[test]
    fn small_shares_are_not_zero() {
        assert_eq!([share_text(0, 9), share_text(1, 10_000), share_text(1, 3)], ["0.0%", "<0.1%", "33.3%"]);
    }
}
