//! The community backlog box of the queue page (v1 `{% backlog_box %}`,
//! `_backlog_box.html` + `_backlog_row.html`).
//!
//! Signed in, each row offers "Adopt N" for its batch sizes and the
//! account's subscription (Subscribe, or "Subscribed, N at a time" and
//! Unsubscribe), posting to `queue/adopt/` and `queue/subscribe/`; the
//! receipt of the click comes back in the query (`?adopt=…`, `?sub=…`).

use crate::pages::shell::User;
use crate::read::{BacklogRow, BacklogSub, BacklogViewer};
use leptos::prelude::*;
use std::collections::HashMap;

/// v1 `backlog.ADOPT_WAITING_MAX`: the places every account has.
pub const ADOPT_WAITING_MAX: u32 = 500;
/// `av2_queue::backlog::ADOPT_OWN_MAX`: the most an account with busy workers has.
pub const ADOPT_OWN_MAX: u32 = 10_000;

fn places_of(viewer: &BacklogViewer) -> u32 {
    (viewer.places as u32).clamp(ADOPT_WAITING_MAX, ADOPT_OWN_MAX)
}
/// v1 `backlog.SUBSCRIBE_DEFAULT_SIZE`.
pub const SUBSCRIBE_DEFAULT_SIZE: i64 = 50;

/// v1 `backlog.BACKLOGS`: `(name, title, about, weight)` in v1's `ORDER`,
/// then v2's own lists (Eclipsia, 23-Dec-2026; math_god, 28-Dec-2026).
pub const BACKLOGS: [(&str, &str, &str, u32); 7] = [
    ("lost-lines", "Lost lines", "Searched with fewer lines than asked. Again at 128M, five lines.", 1),
    ("shallow", "Shallow searches", "Searched at 128M, but stopped before depth 18. Again at 128M.", 1),
    ("clear-wins", "Clear wins", "Searched once, one side ahead by 33 to 90 pawns. Again, to find the mate.", 1),
    ("deep-wins", "Deep wins", "Searched twice, one side ahead by 25 pawns or more. Again at 512M, which takes 4 places.", 4),
    ("best-line", "White's best line", "On White's best line, never searched deep. Again at 128M.", 1),
    ("held-replies", "Replies that hold evals back", "Black replies nobody searched, on White's best lines.", 1),
    (MAIN_LINES, "Main lines for the new net", "Moves nobody searched, where the main lines still end in an old eval.", 1),
];
/// Shown once the server has made it.
pub const MAIN_LINES: &str = "main-lines";
/// Off the page (math_god and jean, 31-Dec-2026: provari takes the shown wins);
/// who is subscribed to one still sees it, to unsubscribe.
pub const RETIRED: [&str; 2] = ["clear-wins", "deep-wins"];

/// What the short line of a backlog leaves out, behind its "more".
pub fn more_of(name: &str) -> Option<&'static str> {
    Some(match name {
        "shallow" => {
            "Open positions whose shown search ran 128M nodes but stopped before depth 18. Each one is searched again at 128M nodes; an engine of 8 threads or fewer goes deepest on them."
        }
        "clear-wins" => {
            "Open positions searched only once, at 64M or 128M nodes, where the side to move is ahead by 33 to 90 pawns. Each one is searched again with one line, as deep as its value needs for the current engine to find the mate: 8M nodes from +52, 32M from +39, 128M from +33. A batch counts 128M searches, so it holds 16 positions at 8M for each one at 128M. The server also searches these on its own, but only when no user request is waiting."
        }
        "best-line" => {
            "Open positions White reaches by always playing the move the tree rates best, whatever Black replies, whose shown search ran fewer than 128M nodes and stopped before depth 14. Each one is searched again at 128M nodes."
        }
        "held-replies" => {
            "White always plays the move the tree rates best; Black plays any reply. On these lines some evals cannot change yet, because Black still has replies that nobody searched. Only Black's replies are listed: to prove a White win, every one of them needs an answer. Each search here is one of those replies, or a position on these lines that has no search of its own. The lines where Black gave away the least come first. At the end come replies from anywhere in the tree that nobody searched and that are the only open one left in their position. The list is made again every day. The server also searches these on its own, but only when no user request is waiting."
        }
        MAIN_LINES => {
            "Lines from the start position on which both sides together give away 2 pawns or less. Where such a line ends in an eval of the old net, the next moves that nobody searched are listed: White's best move, or the Black replies that keep the line within the 2 pawns. Nothing is searched again. The best lines come first, and the list is made again every hour. The server also searches these on its own, but only when no user request is waiting."
        }
        _ => return None,
    })
}

/// v1 `BACKLOGS[name]['title']`, `''` for an unknown name.
pub fn title_of(name: &str) -> &'static str {
    BACKLOGS.iter().find(|b| b.0 == name).map(|b| b.1).unwrap_or("")
}

/// v1 `backlog.sizes_of`.
pub fn sizes_of(name: &str) -> Vec<u32> {
    if name == "deep-wins" { vec![5, 10, 20] } else { vec![25, 50, 100] }
}

fn plural(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Django `floatformat:"-1"`: one decimal, none when whole.
fn floatformat_1(x: f64) -> String {
    let r = (x * 10.0).round() / 10.0;
    if r == r.trunc() { format!("{}", r as i64) } else { format!("{r:.1}") }
}

/// The sentence after a backlog click (v1 `backlog.receipt`,
/// `subscription_receipt` and the box's wording); `None` without one.
fn receipts(q: &HashMap<String, String>, your_queue: &str, places: u32) -> Vec<AnyView> {
    let mut out = Vec::new();
    if let Some(status) = q.get("adopt").filter(|s| !s.is_empty()) {
        // v1 `int(params.get('n', 0))`: an unreadable count drops the receipt.
        let num = |k: &str| match q.get(k) {
            None => Some(0),
            Some(v) => v.trim().parse::<u64>().ok(),
        };
        if let (Some(adopted), Some(dropped)) = (num("n"), num("dropped")) {
            let title = title_of(q.get("backlog").map(String::as_str).unwrap_or(""));
            let body = match status.as_str() {
                "adopted" => {
                    let more = (dropped > 0)
                        .then(|| format!(" {dropped} more had closed, been searched again or been requested already, and left the list."));
                    view! {
                        "Adopted "<strong>{adopted}</strong>{format!(" position{} from {title}: they are in ", plural(adopted))}
                        <a href=your_queue.to_string()>"your queue"</a>"."{more}
                    }
                    .into_any()
                }
                "empty" => {
                    let why = if dropped > 0 {
                        format!(
                            ": the {dropped} position{} checked had closed, been searched again or been requested already, and left the list",
                            plural(dropped)
                        )
                    } else {
                        String::new()
                    };
                    format!("Nothing left to adopt in {title}{why}.").into_any()
                }
                "adopted-full" => {
                    format!("Your adopted positions waiting already take your {places} places. Adopt more once some of them are searched.")
                        .into_any()
                }
                "queue-full" => "Your queue is full. Adopt more once some of your requests are searched.".into_any(),
                _ => "That batch could not be adopted.".into_any(),
            };
            out.push(view! { <p class="queue-receipt" role="status">{body}</p> }.into_any());
        }
    }
    if let Some(status) = q.get("sub").filter(|s| ["subscribed", "unsubscribed", "bad-request"].contains(&s.as_str())) {
        let title = title_of(q.get("backlog").map(String::as_str).unwrap_or(""));
        let text = match status.as_str() {
            "subscribed" => format!(
                "Subscribed to {title}: whenever fewer than one batch of your adopted positions from it are waiting, up to two more batches are adopted for you. This is checked every five minutes. If the list is empty, it goes on when new positions come in."
            ),
            "unsubscribed" => format!("Unsubscribed from {title}. Positions already adopted stay in your queue."),
            _ => "That subscription could not be changed.".to_string(),
        };
        out.push(view! { <p class="queue-receipt" role="status">{text}</p> }.into_any());
    }
    out
}

fn row(b: &BacklogRow, signed_in: bool, places: u32, sub: Option<&BacklogSub>) -> impl IntoView + use<> {
    let held = (b.held > 0).then(|| {
        view! { <div class="dim" title="Kept on the list for a later round: under +33 a 128M search rarely closes them">{format!("{} held", b.held)}</div> }
    });
    let adopters = (b.adopters > 0).then(|| {
        view! { " "<span title="Accounts that adopted from this backlog">{format!("({} account{})", b.adopters, plural(b.adopters))}</span> }
    });
    let adopt = signed_in.then(|| {
        let buttons = if b.open > 0 {
            let buttons = b
                .sizes
                .iter()
                .map(|size| {
                    view! {
                        <form method="post" action="/atomicdb/queue/adopt/">
                            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                            <input type="hidden" name="backlog" value=b.name.clone()/>
                            <input type="hidden" name="size" value=size.to_string()/>
                            <button type="submit" title=format!("Queue {size} of these searches as your own requests")>{format!("Adopt {size}")}</button>
                        </form>
                    }
                })
                .collect_view();
            let any = view! {
                <form method="post" action="/atomicdb/queue/adopt/">
                    <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                    <input type="hidden" name="backlog" value=b.name.clone()/>
                    <input type="number" name="size" min="1" max=places.to_string() required=true placeholder="amount" aria-label="Amount to adopt" style="width:6em"/>" "
                    <button type="submit" title="Queue this many of these searches as your own requests">"Adopt"</button>
                </form>
            };
            view! { {buttons}{any} }.into_any()
        } else if b.adopted > 0 {
            view! { <span class="dim">"all adopted"</span> }.into_any()
        } else {
            view! { <span class="dim">"nothing to adopt"</span> }.into_any()
        };
        let default = b.sizes.get(b.sizes.len() / 2).copied().unwrap_or(0);
        let ended = sub.is_some_and(|s| s.last_status == "empty");
        let sub_cell = match sub {
            Some(s) if s.active => view! {
                <form method="post" action="/atomicdb/queue/subscribe/">
                    <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                    <input type="hidden" name="backlog" value=b.name.clone()/>
                    <input type="hidden" name="action" value="unsubscribe"/>
                    <span title="Up to two batches are adopted for you whenever fewer than one batch of your adopted positions from this backlog are waiting">{format!("Subscribed, {} at a time{}", s.batch_size, if b.open == 0 { ". Waiting for new positions" } else { "" })}</span>" "
                    <button type="submit">"Unsubscribe"</button>
                </form>
            }
            .into_any(),
            _ => {
                let note = ended.then(|| view! { " "<span class="dim">"Your last subscription ended when this list ran out."</span> });
                view! {
                    <form method="post" action="/atomicdb/queue/subscribe/">
                        <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                        <input type="hidden" name="backlog" value=b.name.clone()/>
                        <select name="size" aria-label="Batch size">
                            {b.sizes.iter().map(|s| view! { <option value=s.to_string() selected={*s == default}>{s.to_string()}</option> }).collect_view()}
                        </select>" "
                        <button type="submit" title="Adopt up to two batches for me whenever fewer than one batch of my adopted positions from this backlog are waiting">"Subscribe"</button>
                    </form>
                    {note}
                }
                .into_any()
            }
        };
        view! { {buttons}<div class="backlog-sub">{sub_cell}</div> }
    });
    view! {
        <tr>
            <td><strong>{b.title.clone()}</strong><div class="dim backlog-about">{b.about.clone()}
                {more_of(&b.name).map(|t| view! { <details><summary>"more"</summary>{t}</details> })}</div></td>
            <td>{b.open}{held}</td>
            <td class="dim">{b.adopted}{adopters}</td>
            <td class="backlog-adopt">{adopt}</td>
        </tr>
    }
}

fn table(rows: &[&BacklogRow], signed_in: bool, places: u32, subs: &[BacklogSub]) -> impl IntoView + use<> {
    let rows = rows.iter().map(|b| row(b, signed_in, places, subs.iter().find(|s| s.backlog == b.name))).collect_view();
    view! {
        <div class="contrib-scroll">
            <table class="backlog-table"><tbody>
                <tr><th>"Backlog"</th><th>"Left"</th><th>"Adopted"</th><th>{signed_in.then_some("Adopt")}</th></tr>
                {rows}
            </tbody></table>
        </div>
    }
}

/// The box.  `viewer` and the receipts in `query` only count signed in.
pub fn view(
    backlogs: &[BacklogRow],
    user: Option<&User>,
    viewer: &BacklogViewer,
    query: &HashMap<String, String>,
) -> impl IntoView + use<> {
    let signed_in = user.is_some();
    let shown = |b: &&BacklogRow| !RETIRED.contains(&b.name.as_str()) || viewer.subs.iter().any(|s| s.active && s.backlog == b.name);
    let open: Vec<&BacklogRow> = backlogs.iter().filter(shown).filter(|b| !b.fully_adopted).collect();
    let adopted: Vec<&BacklogRow> = backlogs.iter().filter(shown).filter(|b| b.fully_adopted).collect();
    let queue_url = user.map(|u| format!("/atomicdb/queue/{}/", crate::format::query_value(&u.username))).unwrap_or_default();
    let places = places_of(viewer);
    let receipts = if signed_in { receipts(query, &queue_url, places) } else { Vec::new() };
    let n = adopted.len();
    let more = (n > 0).then(|| {
        view! {
            <details class="backlog-adopted">
                <summary>{format!("Show {n} fully adopted backlog{}", plural(n as u64))}</summary>
                {table(&adopted, signed_in, places, &viewer.subs)}
            </details>
        }
    });
    let note = if signed_in {
        let places = if viewer.waiting_adopted > 0.0 {
            format!("Your adopted positions take {} of your {places} places.", floatformat_1(viewer.waiting_adopted))
        } else {
            format!("You have {places} places for adopted positions.")
        };
        view! { <p class="dim backlog-note">{places}</p> }.into_any()
    } else {
        view! { <p class="dim backlog-note"><a href="/login/?next=/atomicdb/queue/%23backlog">"Sign in"</a>" to adopt a batch."</p> }
            .into_any()
    };
    view! {
        <section class="backlog-box" id="backlog">
            <div class="with-help">
                <h3 class="contrib-sub">"Community backlog"</h3>
                {super::help("About the backlog", view! {
                    <p>"The server runs these searches only when nobody requests anything. An adopted search is your own request: your workers do it first, and it shows in your queue."</p>
                    <p>"A place is one search of 128M. One at 64M takes a half, one at 8M a sixteenth."</p>
                    <p>"Everybody has 500 places. If your workers search more than that in 6 hours, you have as many as they search, up to 10,000. Only your own workers run what is past 500, and it goes back to the list if they stop for an hour."</p>
                    <p>"Subscribe adopts up to two batches for you whenever fewer than one is waiting, until the list is empty."</p>
                })}
            </div>
            <p class="backlog-intro">"Adopt a batch and your workers search it first."</p>
            {receipts}
            {table(&open, signed_in, places, &viewer.subs)}
            {more}
            {note}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(q: &[(&str, &str)], viewer: BacklogViewer) -> String {
        let rows = vec![BacklogRow {
            name: "lost-lines".into(),
            title: "Lost lines".into(),
            open: 3,
            adopted: 1,
            sizes: sizes_of("lost-lines"),
            ..Default::default()
        }];
        let user = User { id: 1, username: "eve".into(), is_staff: false, approver: false };
        let query: HashMap<String, String> = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        crate::pages::html(move || view(&rows, Some(&user), &viewer, &query))
    }

    #[test]
    fn receipts_like_v1() {
        let h = render(&[("adopt", "adopted"), ("backlog", "lost-lines"), ("n", "5"), ("dropped", "2")], BacklogViewer::default());
        assert!(h.contains("Adopted <strong>5</strong> positions from Lost lines: they are in"), "{h}");
        assert!(h.contains("2 more had closed, been searched again or been requested already, and left the list."));
        let h = render(&[("adopt", "adopted-full")], BacklogViewer::default());
        assert!(h.contains("already take your 500 places. Adopt more"));
        let h = render(&[("adopt", "adopted"), ("n", "x")], BacklogViewer::default());
        assert!(!h.contains("queue-receipt"), "an unreadable count drops the receipt");
        let h = render(&[("sub", "unsubscribed"), ("backlog", "lost-lines")], BacklogViewer::default());
        assert!(h.contains("Unsubscribed from Lost lines. Positions already adopted stay in your queue."));
        let h = render(&[("sub", "weird")], BacklogViewer::default());
        assert!(!h.contains("queue-receipt"));
    }

    #[test]
    fn subscription_and_places() {
        let sub = BacklogSub { backlog: "lost-lines".into(), active: true, batch_size: 10, last_status: "adopted".into() };
        let h = render(&[], BacklogViewer { subs: vec![sub], waiting_adopted: 12.5, places: 0.0 });
        assert!(h.contains("Subscribed, 10 at a time") && h.contains(">Unsubscribe<"));
        assert!(h.contains("Your adopted positions take 12.5 of your 500 places."));
        let ended = BacklogSub { backlog: "lost-lines".into(), active: false, batch_size: 10, last_status: "empty".into() };
        let h = render(&[], BacklogViewer { subs: vec![ended], waiting_adopted: 0.0, places: 2400.0 });
        assert!(h.contains("You have 2400 places for adopted positions.") && h.contains("max=\"2400\""), "{h}");
        assert!(h.contains(">Subscribe<") && h.contains("Your last subscription ended when this list ran out."));
    }

    #[test]
    fn a_retired_list_shows_only_to_its_subscribers() {
        let rows: Vec<BacklogRow> = BACKLOGS
            .iter()
            .map(|b| BacklogRow { name: b.0.into(), title: b.1.into(), open: 9, sizes: sizes_of(b.0), ..Default::default() })
            .collect();
        let page = |active: Option<bool>| {
            let subs =
                active.map(|active| BacklogSub { backlog: "deep-wins".into(), active, batch_size: 10, last_status: "adopted".into() });
            let (rows, viewer) = (rows.clone(), BacklogViewer { subs: subs.into_iter().collect(), ..Default::default() });
            let user = User { id: 1, username: "eve".into(), is_staff: false, approver: false };
            crate::pages::html(move || view(&rows, Some(&user), &viewer, &HashMap::new()))
        };
        for (active, deep) in [(None, false), (Some(false), false), (Some(true), true)] {
            let h = page(active);
            assert!(h.contains("Lost lines") && h.contains("Main lines for the new net") && !h.contains("Clear wins"), "{h}");
            assert_eq!(h.contains("Deep wins"), deep, "{active:?}");
        }
    }
}
