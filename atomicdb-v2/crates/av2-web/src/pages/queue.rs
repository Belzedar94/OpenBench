//! v1 `queue/` (queue.html): the queue by account.
//!
//! With the community backlog box (`pages::backlog`).

use super::{Page, html};
use crate::format::{human, thousands};
use crate::pages::shell::{Meta, User};
use crate::read::*;
use leptos::prelude::*;

/// Django `timesince(..., depth=1)` as v1 `_ago_text` uses it: one unit,
/// non-breaking space, `just now` under a minute.
pub fn ago_text(seconds: u64) -> String {
    const UNITS: [(u64, &str, &str); 6] = [
        (365 * 86_400, "year", "years"),
        (30 * 86_400, "month", "months"),
        (7 * 86_400, "week", "weeks"),
        (86_400, "day", "days"),
        (3_600, "hour", "hours"),
        (60, "minute", "minutes"),
    ];
    for (size, one, many) in UNITS {
        let n = seconds / size;
        if n > 0 {
            return format!("{n}\u{a0}{}", if n == 1 { one } else { many });
        }
    }
    "just now".into()
}

/// The queue page of an account.
fn page_of(user: &str) -> String {
    if user.is_empty() { "/atomicdb/queue/anonymous/".into() } else { format!("/atomicdb/queue/{}/", crate::format::query_value(user)) }
}

fn name_of(user: &str) -> &str {
    if user.is_empty() { "Anonymous" } else { user }
}

/// When the last request of a row is done if its searches keep starting as in
/// the last hour (Max, 29-Dec-2026); `None` when none started.
fn done_in(r: &QueueRow) -> Option<String> {
    (r.started > 0).then(|| ago_text(((r.waiting + r.running) * 3_600 / r.started).max(60)))
}

/// The reader's own requests, the page's title for them: when the last one is
/// done, and under it how many there are (Max, 29-Dec-2026).
fn own_line(r: &QueueRow) -> impl IntoView + use<> {
    let count = format!("{} waiting, {} running", thousands(r.waiting), thousands(r.running));
    let (big, small, title) = match done_in(r) {
        Some(t) => (
            format!("Done in about {t}"),
            format!("Your requests: {count}"),
            "Your last request, if workers keep starting them as in the last hour",
        ),
        None => (format!("{} waiting", thousands(r.waiting)), "Your requests: none started in the last hour".to_string(), ""),
    };
    view! {
        <p class="queue-mine" title=title><strong>{big}</strong>{small}</p>
    }
}

/// The queue's own numbers, in one small line over the bar.
fn numbers(q: &QueueView) -> impl IntoView + use<> {
    let looked = (q.looked_mates > 0).then(|| {
        view! {
            <span title="After a search with Black to move, the worker gives every other reply 10k nodes. Each mate found is a reply that nobody has to request">{format!("{} quick mates today", thousands(q.looked_mates))}</span>
        }
    });
    view! {
        <span title="Engine nodes in every search finished in the last hour, requested or automatic">{format!("{} nodes searched", human(q.fleet_nodes_last_hour))}</span>
        {looked}
        {q.pace.as_ref().map(|p| view! { <span>{pace_text(p)}</span> })}
    }
}

/// Who the nodes of the last hour went to, as one bar: the widest first, the
/// name in the ones with room for it.
fn hour_bar(rows: &[QueueRow], own: Option<&str>) -> AnyView {
    let mut got: Vec<&QueueRow> = rows.iter().filter(|r| r.served > 0).collect();
    if got.is_empty() {
        return ().into_any();
    }
    got.sort_by(|a, b| b.served.cmp(&a.served).then_with(|| a.user.cmp(&b.user)));
    let part = |r: &QueueRow| (name_of(&r.user).to_string(), page_of(&r.user), r.served, own == Some(r.user.as_str()));
    share_bar(got.into_iter().map(part).collect())
}

/// Accounts with their nodes as one bar, in the order given: the name, its
/// page (empty: none), the nodes, and whether it is the reader's own.  A name
/// that does not fit is left out, not cut (atomicdb.css).
pub fn share_bar(parts: Vec<(String, String, u64, bool)>) -> AnyView {
    let all: u64 = parts.iter().map(|p| p.2).sum();
    let parts = parts
        .into_iter()
        .map(|(name, page, nodes, own)| {
            let share = 100.0 * nodes as f64 / all.max(1) as f64;
            let title = format!("{name}: {} nodes, {share:.1}%", human(nodes));
            view! {
                <a
                    href=(!page.is_empty()).then_some(page)
                    class=own.then_some("own")
                    style=format!("flex-grow:{share:.3}")
                    title=title.clone()
                    aria-label=title
                >
                    {(share >= 2.0).then(|| view! { <span>{name}</span> })}
                </a>
            }
        })
        .collect_view();
    view! { <div class="queue-bar">{parts}</div> }.into_any()
}

/// One account: what matters in the row, the rest when it is opened.
fn account(r: &QueueRow, mine: bool) -> impl IntoView + use<> {
    let more = format!("{} nodes asked for \u{b7} {} nodes searched in the last hour", human(r.nodes), human(r.served));
    let count = |n: u64| if n == 0 { "\u{2013}".to_string() } else { thousands(n) };
    let share = if r.served == 0 { "\u{2013}".to_string() } else { format!("{:.1}%", r.share) };
    let oldest = r.oldest_seconds.map(ago_text).unwrap_or_default();
    // The columns that a phone has no room for.
    let narrow = (!oldest.is_empty()).then(|| view! { <span class="queue-narrow">{format!(" \u{b7} oldest wait {oldest}")}</span> });
    view! {
        <details class=if mine { "queue-account mine" } else { "queue-account" }>
            <summary class="queue-row">
                <span><a class="qline" href=page_of(&r.user)>{name_of(&r.user).to_string()}</a></span>
                <span>{thousands(r.waiting)}</span>
                <span>{count(r.running)}</span>
                <span>{count(r.started)}</span>
                <span>{share}</span>
                <span class="dim">{oldest}</span>
            </summary>
            <p class="dim">{more}{narrow}</p>
        </details>
    }
}

pub fn render(q: QueueView, user: Option<&User>, viewer: BacklogViewer, query: std::collections::HashMap<String, String>) -> Page {
    let user = user.cloned();
    let body = html(move || {
        // The account's own row first (Max, 27-Dec-2026).
        let own = user.as_ref().and_then(|u| q.rows.iter().find(|r| r.user == u.username)).filter(|r| r.waiting + r.running > 0);
        let is_own = |r: &QueueRow| own.is_some_and(|o| o.user == r.user);
        let (busy, idle): (Vec<&QueueRow>, Vec<&QueueRow>) = q.rows.iter().filter(|r| !is_own(r)).partition(|r| r.waiting > 0);
        let table = if q.rows.is_empty() {
            view! { <p class="dim">"Nothing is queued right now."</p> }.into_any()
        } else {
            let folded = (!idle.is_empty()).then(|| {
                view! {
                    <details class="queue-idle">
                        <summary>{format!("{} more with nothing waiting", idle.len())}</summary>
                        {idle.iter().map(|r| account(r, false)).collect_view()}
                    </details>
                }
            });
            view! {
                <div class="queue-accounts">
                    <div class="queue-row queue-head">
                        <span>"Account"</span>
                        <span>"Waiting"</span>
                        <span title="Searches that workers are doing at this moment">"Running"</span>
                        <span title="Requests that workers took in the last hour; most of them are done">"Searches in 1 h"</span>
                        <span title="Part of all the nodes searched for requests in the last hour">"Nodes in 1 h"</span>
                        <span>"Oldest wait"</span>
                    </div>
                    {own.map(|r| account(r, true))}
                    {busy.iter().map(|r| account(r, false)).collect_view()}
                    {folded}
                </div>
            }
            .into_any()
        };
        let writes = if q.ingest_pending > 0 {
            let s = if q.ingest_pending == 1 { "" } else { "es" };
            let oldest = q.ingest_oldest_seconds.map(|o| format!(", the oldest for {}", ago_text(o))).unwrap_or_default();
            view! { <p class="dim queue-writes"><strong>{q.ingest_pending}</strong>{format!(" finished search{s} waiting to be stored{oldest}: results appear on the site after this delay.")}</p> }.into_any()
        } else {
            ().into_any()
        };
        let bar_title = q.rows.iter().any(|r| r.served > 0).then_some("Who the workers searched for in the last hour");
        view! {
            <h2 style="margin-top:0">"Queue "
                <a href="/atomicdb/docs/queue/" title="How the queue works" aria-label="How the queue works" style="font-size:.8em;text-decoration:none">"\u{24d8}"</a>" "
                <a href="/atomicdb/workers/" style="font-size:.8rem;font-weight:400" title="Every active worker, what it is searching and who asked for it">"workers"</a>
            </h2>
            {own.map(own_line)}
            <div class="dim queue-bar-title"><span>{bar_title}</span>{numbers(&q)}</div>
            {hour_bar(&q.rows, user.as_ref().map(|u| u.username.as_str()))}
            {writes}
            {table}
            {super::backlog::view(&q.backlog, user.as_ref(), &viewer, &query)}
        }
    });
    Page { meta: Meta { title: "AtomicDB queue".into(), ..Default::default() }, main_class: "", body, scripts: vec![] }
}

/// The words of the pace line: how many visitor requests started in the
/// window.  No estimate: it was wrong too often (math_god and Max,
/// 27-Dec-2026).
pub fn pace_text(p: &QueuePace) -> String {
    let started = format!("{} started in the last 10 minutes", thousands(p.starts));
    if p.waiting == 0 {
        return format!("Nothing is waiting \u{b7} {started}");
    }
    format!("{} request{} waiting \u{b7} {started}", thousands(p.waiting), if p.waiting == 1 { "" } else { "s" },)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pace_line_counts() {
        let p = |starts, waiting| QueuePace { starts, waiting };
        assert_eq!(pace_text(&p(0, 0)), "Nothing is waiting \u{b7} 0 started in the last 10 minutes");
        assert_eq!(pace_text(&p(5, 40)), "40 requests waiting \u{b7} 5 started in the last 10 minutes");
        assert!(pace_text(&p(1, 1)).starts_with("1 request waiting \u{b7} 1 started"));
    }

    /// Max, 27-Dec-2026: the account's own row first, and 9,868.
    #[test]
    fn the_own_row_comes_first() {
        let row = |user: &str, waiting| QueueRow { user: user.into(), waiting, ..Default::default() };
        let q = QueueView { rows: vec![row("ana", 9_868), row("bob", 3)], ..Default::default() };
        let page = |user: Option<&User>| render(q.clone(), user, Default::default(), Default::default()).body;
        let bob = User { id: 1, username: "bob".into(), is_staff: false, approver: false };
        let (own, other) = (page(Some(&bob)), page(None));
        assert!(own.find(">bob<") < own.find(">ana<") && own.contains("queue-account mine"), "{own}");
        assert!(other.find(">ana<") < other.find(">bob<") && !other.contains("queue-account mine"), "{other}");
        assert!(other.contains(">9,868<"), "{other}");
    }

    /// Max, 29-Dec-2026: when the reader's last request is done, one bar of
    /// the last hour, and the accounts with nothing waiting folded.
    #[test]
    fn the_page_says_when_mine_is_done() {
        let row = |user: &str, waiting, started, served| QueueRow {
            user: user.into(),
            waiting,
            started,
            served,
            share: served as f64 / 10.0,
            running: 6,
            ..Default::default()
        };
        let q = QueueView { rows: vec![row("ana", 900, 300, 920), row("bob", 194, 100, 70), row("eve", 0, 9, 10)], ..Default::default() };
        let bob = User { id: 1, username: "bob".into(), is_staff: false, approver: false };
        let page = |user: Option<&User>| render(q.clone(), user, Default::default(), Default::default()).body;
        let (own, other) = (page(Some(&bob)), page(None));
        assert!(
            own.contains("<strong>Done in about 2\u{a0}hours</strong>") && own.contains("Your requests: 194 waiting, 6 running"),
            "{own}"
        );
        assert!(!other.contains("Your requests"), "{other}");
        assert!(own.contains("title=\"ana: 920 nodes, 92.0%\"") && own.contains("class=\"own\""), "{own}");
        assert!(!other.contains("class=\"own\""), "{other}");
        assert!(other.contains("1 more with nothing waiting") && other.find("1 more") < other.find(">eve<"), "{other}");
        // seaside_cliff, 1-Jan-2027: what runs now and what started.
        let ana = &other[other.find(">ana</a>").unwrap()..];
        assert!(
            ana.find("<span>900</span>") < ana.find("<span>6</span>") && ana.find("<span>6</span>") < ana.find("<span>300</span>"),
            "{ana}"
        );
        assert!(ana.find("<span>300</span>") < ana.find("<span>92.0%</span>"), "{ana}");
        assert_eq!(done_in(&row("x", 5, 0, 0)), None);
        assert_eq!(done_in(&row("x", 0, 900, 0)).as_deref(), Some("1\u{a0}minute"));
    }

    #[test]
    fn ago_like_django() {
        assert_eq!(ago_text(30), "just now");
        assert_eq!(ago_text(46 * 60), "46\u{a0}minutes");
        assert_eq!(ago_text(3 * 3600 + 59), "3\u{a0}hours");
        assert_eq!(ago_text(86_400 + 5), "1\u{a0}day");
    }
}
