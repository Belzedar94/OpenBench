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

/// v1 `served_minutes` (`lanes.SERVED_WINDOW`).
const SERVED_MINUTES: u32 = 60;

pub fn render(q: QueueView, user: Option<&User>, viewer: BacklogViewer, query: std::collections::HashMap<String, String>) -> Page {
    let user = user.cloned();
    let has_served = q.rows.iter().any(|r| r.served > 0);
    let body = html(move || {
        let served_title = format!(
            "Nodes the fleet actually spent in the last {SERVED_MINUTES} minutes, not what was asked for. An account with nothing waiting still appears while it has recent deliveries."
        );
        // The account's own row first (Max, 27-Dec-2026).
        let mine = |r: &&QueueRow| user.as_ref().is_some_and(|u| u.username == r.user);
        let rows = q
            .rows
            .iter()
            .filter(mine)
            .chain(q.rows.iter().filter(|r| !mine(r)))
            .map(|r| {
                let name = if r.user.is_empty() {
                    view! { <a class="qline" href="/atomicdb/queue/anonymous/"><strong>"Anonymous"</strong></a> }.into_any()
                } else {
                    view! { <a class="qline" href=format!("/atomicdb/queue/{}/", crate::format::query_value(&r.user))>{r.user.clone()}</a> }
                        .into_any()
                };
                let served = if has_served {
                    view! { {human(r.served)}" "<span class="dim">{format!("({:.1}%)", r.share)}</span> }.into_any()
                } else {
                    view! { <span class="dim">"nothing yet"</span> }.into_any()
                };
                view! {
                    <tr class=mine(&r).then_some("mine")>
                        <td>{name}</td>
                        <td class="num">{thousands(r.waiting)}</td>
                        <td class="num">{thousands(r.started)}</td>
                        <td class="num dim">{thousands(r.running)}</td>
                        <td class="num dim">{human(r.nodes)}</td>
                        <td class="num">{served}</td>
                        <td class="num dim">{r.oldest_seconds.map(ago_text).unwrap_or_default()}</td>
                    </tr>
                }
            })
            .collect_view();
        let table = if q.rows.is_empty() {
            view! { <p class="dim">"Nothing is queued right now."</p> }.into_any()
        } else {
            view! {
                <div class="contrib-scroll">
                    <table class="queue-accounts"><tbody>
                        <tr>
                            <th>"Account"</th><th>"Waiting"</th>
                            <th title="Its requests that workers started in the last hour">"Started (60 min)"</th><th>"Running"</th><th>"Queued nodes"</th>
                            <th title=served_title>{format!("Served ({SERVED_MINUTES} min)")}</th><th>"Oldest wait"</th>
                        </tr>
                        {rows}
                    </tbody></table>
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
        let pace = q.pace.as_ref().map(pace_line);
        let looked = (q.looked_mates > 0).then(|| view! {
            " \u{b7} "<span title="After a search with Black to move, the worker gives every other reply 10k nodes. Each mate found is a reply that nobody has to request"><strong>{thousands(q.looked_mates)}</strong>" quick mates today"</span>
        });
        view! {
            <h2 style="margin-top:0">"Queue "
                <a href="/atomicdb/docs/queue/" title="How the queue works" aria-label="How the queue works" style="font-size:.8em;text-decoration:none">"\u{24d8}"</a>" "
                <a href="/atomicdb/workers/" style="font-size:.8rem;font-weight:400" title="Every active worker, what it is searching and who asked for it">"workers"</a>
            </h2>
            <p class="queue-counts"><span title="Engine nodes in every search finished in the last hour, requested or automatic"><strong>{human(q.fleet_nodes_last_hour)}</strong>" nodes searched in the last hour"</span>{looked}</p>
            {pace}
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

fn pace_line(p: &QueuePace) -> impl IntoView + use<> {
    view! { <p class="dim queue-pace">{pace_text(p)}</p> }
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
        assert!(own.find(">bob<") < own.find(">ana<") && own.contains("class=\"mine\""), "{own}");
        assert!(other.find(">ana<") < other.find(">bob<") && !other.contains("class=\"mine\""), "{other}");
        assert!(other.contains(">9,868<"), "{other}");
    }

    #[test]
    fn ago_like_django() {
        assert_eq!(ago_text(30), "just now");
        assert_eq!(ago_text(46 * 60), "46\u{a0}minutes");
        assert_eq!(ago_text(3 * 3600 + 59), "3\u{a0}hours");
        assert_eq!(ago_text(86_400 + 5), "1\u{a0}day");
    }
}
