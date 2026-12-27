//! v1 `queue/<user>/` (queue_user.html) and `queue/anonymous/`
//! (queue_anonymous.html): one account's requests, running, waiting and
//! served.  Not yet: the backlog subscriptions block of the account's own
//! page (`{% backlog_subscriptions %}`).

use super::{Page, html};
use crate::pages::shell::Meta;
use crate::read::{AccountQueue, QueueItem};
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

pub fn render(q: AccountQueue) -> Page {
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
            view! {
                <h2 class="contrib-name" style="margin-top:0">{format!("{}'s queue", q.user)}</h2>
                <p class="contrib-lede"><a href=format!("/atomicdb/user/{}/", crate::format::query_value(&q.user))>"Profile"</a></p>
                <p class="queue-counts">
                    <span title="Requests waiting for a worker"><strong>{w.clone()}</strong>" waiting"</span>" "
                    <span title="Requests on a worker right now"><strong>{r.clone()}</strong>" running"</span>" "
                    <span title=format!("{total} served in total")><strong>{q.served_hour.clone().unwrap_or_default()}</strong>" served in the last hour"</span>
                </p>
                <section class="contrib-section">
                    <h3 class="contrib-sub">{format!("Running now \u{b7} {r}")}</h3>
                    {feed(&q.leased, "hot", "Nothing on a worker right now.")}
                    <div class="queue-cols">
                        <div>
                            <h3 class="contrib-sub">{format!("Waiting \u{b7} {w}")}</h3>
                            {feed(&q.pending, "place", "Nothing waiting.")}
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
