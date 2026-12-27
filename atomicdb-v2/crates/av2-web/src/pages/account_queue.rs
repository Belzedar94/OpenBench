//! v1 `queue/<user>/` (queue_user.html) and `queue/anonymous/`
//! (queue_anonymous.html): one account's requests, running, waiting and
//! served.  Not yet: the backlog subscriptions block of the account's own
//! page (`{% backlog_subscriptions %}`).

use super::{Page, html};
use crate::format::{last_moves, thousands, unbroken};
use crate::pages::shell::Meta;
use crate::read::{AccountQueue, QueueBatch, QueueItem};
use leptos::prelude::*;

fn play_query(play: &str) -> String {
    if play.is_empty() { String::new() } else { format!("?play={}", crate::format::query_value(play)) }
}

/// The detail line, with the machine in bold as v1 prints it
/// (`… nodes on <b>machine</b> · …`).
fn detail(d: &str) -> impl IntoView + use<> {
    match d.split_once(" nodes on ") {
        Some((budget, rest)) => {
            let (machine, tail) = match rest.split_once(" \u{b7} ") {
                Some((m, t)) => (m.to_string(), format!(" \u{b7} {t}")),
                None => (rest.to_string(), String::new()),
            };
            view! { <span class="contrib-when">{format!("\u{a0}{budget} nodes on ")}<b>{machine}</b>{tail}</span> }.into_any()
        }
        None => view! { <span class="contrib-when">{format!("\u{a0}{d}")}</span> }.into_any(),
    }
}

fn item(q: &QueueItem, lead: &str) -> impl IntoView + use<> {
    let lead = match (lead, q.place) {
        ("place", Some(p)) => {
            view! { <span class="t" title="Place in the visitor queue: how many requests are served before this one">{format!("#{p}")}</span> }.into_any()
        }
        ("place", None) => {
            view! { <span class="t" title="No place yet: this request is outside the band the workers serve right now">"\u{2013}"</span> }.into_any()
        }
        (chip, _) => view! { <span class=format!("chip {chip}")></span> }.into_any(),
    };
    let opening =
        (!q.opening.is_empty()).then(|| view! { <strong title="Last named opening on this line">{q.opening.clone()}</strong>" " });
    view! {
        <li>{lead}" "{opening}<a class="qline" href=format!("/atomicdb/explore/{}/{}", q.key, play_query(&q.play)) title=q.full.clone()>{q.san.clone()}</a>" "{detail(&q.detail)}</li>
    }
}

fn feed(rows: &[QueueItem], lead: &'static str, empty: &'static str) -> impl IntoView + use<> {
    if rows.is_empty() {
        view! { <p class="dim">{empty}</p> }.into_any()
    } else {
        view! { <ul class="feed">{rows.iter().map(|q| item(q, lead)).collect_view()}</ul> }.into_any()
    }
}

/// One batch: what it is, how far it is, its two buttons and its waiting
/// requests (Max, 27-Dec-2026).
fn batch(b: &QueueBatch, rows: &[QueueItem], back: &str) -> impl IntoView + use<> {
    let total = b.done + b.running + b.waiting;
    let percent = 100.0 * b.done as f64 / total.max(1) as f64;
    let line = unbroken(&last_moves(&b.full, 6));
    let counts = format!(
        "{} of {} done \u{b7} {} running \u{b7} {} waiting",
        thousands(b.done),
        thousands(total),
        thousands(b.running),
        thousands(b.waiting)
    );
    let mine: Vec<QueueItem> = rows.iter().filter(|r| r.batch == b.id).cloned().collect();
    let more = b.waiting.saturating_sub(mine.len() as u64);
    let action = format!("/atomicdb/queue/batch/{}/", b.id);
    let hidden = |name: &'static str, value: String| view! { <input type="hidden" name=name value=value/> };
    let buttons = (b.waiting > 0).then(|| {
        view! {
            <form method="post" action=action.clone()>
                {hidden("csrfmiddlewaretoken", String::new())}{hidden("back", back.to_string())}{hidden("action", "front".into())}
                <button type="submit" class="reqbtn" title="Its waiting requests go before the rest of your queue">"Move to front"</button>
            </form>
            <details class="queue-clear">
                <summary>"Cancel batch"</summary>
                <form method="post" action=action.clone()>
                    {hidden("csrfmiddlewaretoken", String::new())}{hidden("back", back.to_string())}{hidden("action", "withdraw".into())}
                    <button type="submit" title="Searches that already run go on. There is no undo">{format!("Withdraw {} waiting", thousands(b.waiting))}</button>
                </form>
            </details>
        }
    });
    let list = (!mine.is_empty()).then(|| {
        view! {
            <details class="batch-list">
                <summary>"Waiting requests"</summary>
                {feed(&mine, "place", "")}
                {(more > 0).then(|| view! { <p class="dim">{format!("and {} more.", thousands(more))}</p> })}
            </details>
        }
    });
    view! {
        <li class="batch">
            <div class="batch-head">
                <a href=format!("/atomicdb/explore/{}/{}", b.key, play_query(&b.play)) title=b.full.clone()>
                    {(!b.opening.is_empty()).then(|| view! { <strong>{b.opening.clone()}</strong>" " })}{line}
                </a>
                <span class="dim">{format!("asked {}", b.when)}</span>
            </div>
            <div class="batch-bar" role="progressbar" aria-valuemin="0" aria-valuemax="100" aria-valuenow=format!("{percent:.0}")>
                <span style=format!("width:{percent:.1}%")></span>
            </div>
            <div class="batch-foot"><span>{counts}</span>{buttons}</div>
            {list}
        </li>
    }
}

/// The page.  `receipt`: the account itself looks at it, and what it just
/// did to its queue, in words.
pub fn render(q: AccountQueue, own: bool, receipt: Option<String>) -> Page {
    let anonymous = q.user.is_empty();
    let title = if anonymous { "Anonymous requests \u{b7} AtomicDB".to_string() } else { format!("{}'s queue \u{b7} AtomicDB", q.user) };
    let body = html(move || {
        if anonymous {
            view! {
                <h2 class="contrib-name" style="margin-top:0">"Anonymous"</h2>
                <p class="dim contrib-lede">"Requests made without an account. They share one row in the "<a href="/atomicdb/queue/">"queue"</a>"."</p>
                <section class="contrib-section">
                    <h3 class="contrib-sub">"Running now"</h3>
                    {feed(&q.leased, "hot", "No anonymous request is on a worker right now.")}
                    <h3 class="contrib-sub">"Waiting"</h3>
                    {feed(&q.pending, "place", "Nothing waiting.")}
                    <h3 class="contrib-sub">"Served in the last 24 hours"</h3>
                    {feed(&q.done, "won", "Nothing served in the last 24 hours.")}
                </section>
            }
            .into_any()
        } else {
            let (w, r) = (q.waiting.clone().unwrap_or_default(), q.running.clone().unwrap_or_default());
            let total = q.served_total.clone().unwrap_or_default();
            let back = format!("/atomicdb/queue/{}/", crate::format::query_value(&q.user));
            let batches: &[QueueBatch] = if own { &q.batches } else { &[] };
            // The rest of the list: what no batch above shows.
            let rest: Vec<QueueItem> = q.pending.iter().filter(|r| !batches.iter().any(|b| b.id == r.batch)).cloned().collect();
            let none = if batches.is_empty() { "Nothing waiting." } else { "Nothing else waiting." };
            let batches = (!batches.is_empty()).then(|| {
                view! {
                    <h3 class="contrib-sub">"Batches"</h3>
                    <ul class="batches">{batches.iter().map(|b| batch(b, &q.pending, &back)).collect_view()}</ul>
                }
            });
            let receipt = receipt.clone().map(|text| view! { <div class="queue-receipt">{text}</div> });
            view! {
                <h2 class="contrib-name" style="margin-top:0">{format!("{}'s queue", q.user)}</h2>
                <p class="contrib-lede"><a href=format!("/atomicdb/user/{}/", crate::format::query_value(&q.user))>"Profile"</a></p>
                <p class="queue-counts">
                    <span title="Requests waiting for a worker"><strong>{w.clone()}</strong>" waiting"</span>" "
                    <span title="Requests on a worker right now"><strong>{r.clone()}</strong>" running"</span>" "
                    <span title=format!("{total} served in total")><strong>{q.served_hour.clone().unwrap_or_default()}</strong>" served in the last hour"</span>
                </p>
                {receipt}
                <section class="contrib-section">
                    {batches}
                    <h3 class="contrib-sub">{format!("Running now \u{b7} {r}")}</h3>
                    {feed(&q.leased, "hot", "Nothing on a worker right now.")}
                    <div class="queue-cols">
                        <div>
                            <h3 class="contrib-sub">{format!("Waiting \u{b7} {w}")}</h3>
                            {feed(&rest, "place", none)}
                        </div>
                        <div>
                            <h3 class="contrib-sub">{format!("Served \u{b7} {total}")}</h3>
                            {feed(&q.done, "won", "Nothing served yet.")}
                        </div>
                    </div>
                </section>
            }
            .into_any()
        }
    });
    Page { meta: Meta { title, ..Default::default() }, main_class: "", body, scripts: vec![] }
}
