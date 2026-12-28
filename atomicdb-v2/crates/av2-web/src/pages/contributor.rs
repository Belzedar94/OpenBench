//! v1 `user/<user>/` (`views.contributor`, contributor.html) and its
//! "Show all" fragment `user/<user>/workers/` (_contributor_workers.html).
//!
//! The page is public; the account's own page adds the withdraw buttons,
//! "Clear my queue" and the receipt of what was just done to the queue
//! (v1 `views._queue_receipt`).  The forms post to v1's URLs
//! (`queue/cancel/<id>/`, `queue/clear/`) with the CSRF token filled in by
//! the shell's script (decision W2).

use super::{Page, html};
use crate::format::{human, query_value};
use crate::pages::shell::Meta;
use crate::read::{ContributorView, ProfileTask};
use crate::time::{bd, md_y};
use leptos::prelude::*;
use std::collections::HashMap;

/// v1 `contributors.SPARK_*`.
const SPARK_DAYS: usize = 14;
const SPARK_WIDTH: i64 = 280;
const SPARK_HEIGHT: i64 = 40;
const SPARK_BASELINE: i64 = 38;
const SPARK_MAX_BAR: i64 = 34;

fn s(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn play_href(key: &str, play: &str) -> String {
    if play.is_empty() { format!("/atomicdb/explore/{key}/") } else { format!("/atomicdb/explore/{key}/?play={}", query_value(play)) }
}

/// Python `repr` of a float with at most two decimals (`10.0`, `52.5`).
fn py_float(f: f64) -> String {
    if f.fract() == 0.0 { format!("{f:.1}") } else { format!("{f}") }
}

/// v1 `views.QUEUE_RECEIPTS`, in its order: `(query word, text, offers undo)`.
const QUEUE_RECEIPTS: [(&str, &str, bool); 6] = [
    ("cancelled", "Request withdrawn. It is out of the queue and nothing was spent on it.", true),
    ("handed-over", "You are off that request. Somebody else asked for the same position, so it stays in the queue under them.", false),
    ("restored", "Request back in the queue, with the same budget and the same place it had.", false),
    ("cannot-restore", "That request could not go back: the position already has a verdict.", false),
    ("nothing-to-undo", "Nothing to put back there.", false),
    ("not-yours", "Nothing to withdraw: that request is no longer waiting.", false),
];

/// v1 `views._queue_receipt`: the sentence of what just happened to the
/// visitor's own queue, and the task the "Undo" puts back.  Only for the
/// account that can have done it (`is_self`).
pub fn queue_receipt(query: &HashMap<String, String>, is_self: bool) -> Option<(String, Option<String>)> {
    if !is_self {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // v2: the writer refused the first chunk of a "Clear my queue".
    if query.get("clear_failed").is_some() {
        return Some((
            "Nothing was withdrawn: the server could not take the request just now. Your queue is as it was; try again in a moment.".into(),
            None,
        ));
    }
    if let Some(n) = query.get("front").filter(|n| digits(n)) {
        let n: u64 = n.parse().unwrap_or(0);
        let text = match n {
            0 => "Nothing of that batch was waiting, so nothing changed.".to_string(),
            _ => format!("Moved {n} request{} to the front of your queue.", s(n)),
        };
        return Some((text, None));
    }
    if let Some(cleared) = query.get("cleared").filter(|c| digits(c)) {
        let count: u64 = cleared.parse().unwrap_or(0);
        let handed: u64 = query.get("handed").filter(|h| digits(h)).and_then(|h| h.parse().ok()).unwrap_or(0);
        let left: u64 = query.get("left").filter(|l| digits(l)).and_then(|l| l.parse().ok()).unwrap_or(0);
        if left > 0 {
            // v2: a later chunk was refused after the earlier ones went.
            let done = count + handed;
            let total = done + left;
            return Some((
                format!(
                    "Withdrew {done} of {total} waiting request{}; {left} {} still waiting. Try again to withdraw the rest.",
                    s(total),
                    if left == 1 { "is" } else { "are" }
                ),
                None,
            ));
        }
        if count == 0 && handed == 0 {
            return Some(("Nothing was waiting, so nothing changed.".into(), None));
        }
        let mut parts = vec![];
        if count > 0 {
            parts.push(format!("Withdrew {count} waiting request{}.", s(count)));
        }
        if handed > 0 {
            let those = if handed == 1 { "that position" } else { "those positions" };
            parts.push(format!("{handed} of them stayed in the queue: somebody else had asked for {those} too."));
        }
        return Some((parts.join(" "), None));
    }
    for (word, text, undo) in QUEUE_RECEIPTS {
        if let Some(id) = query.get(word) {
            let task = (undo && digits(id)).then(|| id.clone());
            return Some((text.to_string(), task));
        }
    }
    None
}

/// A worker's share of the fleet's nodes in one window, one decimal
/// (`<0.1%` for a sliver, as the leaderboards print it); `None` when the
/// fleet total is unknown (0), so no share is shown at all.
fn fleet_share(nodes: u64, fleet: u64) -> Option<String> {
    if fleet == 0 {
        return None;
    }
    if nodes == 0 {
        return Some("0%".into());
    }
    let pct = (1000.0 * nodes as f64 / fleet as f64).round_ties_even() / 10.0;
    Some(if pct < 0.1 { "<0.1%".into() } else { format!("{pct:.1}%") })
}

/// `_contributor_workers.html`: the bare table, plus each window's share of
/// the fleet (community request, 30-nov): under the nodes and the analyses
/// of "Last 24h" and "All time", the worker's percent of the nodes the whole
/// fleet searched in that window.
pub fn workers_table(c: &ContributorView) -> String {
    let rows = c.workers.clone();
    let (fleet_24h, fleet_all) = (c.fleet_nodes_24h, c.fleet_nodes_all);
    html(move || {
        let trs = rows
            .into_iter()
            .map(|w| {
                let mut spec = if w.threads > 0 { format!("{} thread{}", w.threads, s(u64::from(w.threads))) } else { "threads not reported".into() };
                if w.hash_mb > 0 {
                    spec.push_str(&format!(" \u{b7} {} MB hash", w.hash_mb));
                }
                if !w.os.is_empty() {
                    spec.push_str(&format!(" \u{b7} {}", w.os));
                }
                let build = w.build.map(|b| view! { " \u{b7} "<span title="AtomicDB worker build">{format!("build {b}")}</span> });
                let searching = w.searching.map(|t| {
                    let what = if t.private {
                        view! { <span class="dim" title=crate::pages::workers::PRIVATE_TITLE>"a private request"</span> }.into_any()
                    } else {
                        view! { <a class="qline" href=play_href(&t.key, &t.play) title=t.full.clone()>{t.san.clone()}</a> }.into_any()
                    };
                    view! {
                        <div class="contrib-spec">"searching "{what}" "
                            <span class="dim">{format!("\u{b7} {} nodes", human(t.budget))}</span></div>
                    }
                });
                let (chip, state) = if w.online { ("chip won", "online") } else { ("chip cold", "offline") };
                let analyses = |n: u64| format!("{n} analys{}", if n == 1 { "is" } else { "es" });
                let share = |nodes: u64, fleet: u64, window: &'static str| {
                    fleet_share(nodes, fleet).map(|pct| {
                        let tip = format!("Share of the {} nodes the whole fleet searched {window}, by nodes", human(fleet));
                        view! { <div class="dim contrib-spec" title=tip>{format!("{pct} of fleet nodes")}</div> }
                    })
                };
                let speed = if w.nps > 0 {
                    view! {
                        {format!("{} n/s", human(w.nps))}
                        <div class="dim contrib-spec">{format!("{} search{} in the last hour", human(w.searches), if w.searches == 1 { "" } else { "es" })}</div>
                    }
                    .into_any()
                } else {
                    view! { <span class="dim">"no search in the last hour"</span> }.into_any()
                };
                view! {
                    <tr>
                        <td><strong>{w.machine.clone()}</strong>
                            <div class="dim contrib-spec">{spec}{build}</div>
                            {searching}</td>
                        <td><span class=chip></span>{state}
                            <div class="dim contrib-spec">{format!("seen {}", w.seen)}</div></td>
                        <td>{format!("{} nodes", human(w.nodes_24h))}
                            <div class="dim contrib-spec">{analyses(w.tasks_24h)}</div>
                            {share(w.nodes_24h, fleet_24h, "in the last 24 hours")}</td>
                        <td>{format!("{} nodes", human(w.nodes_all))}
                            <div class="dim contrib-spec">{analyses(w.tasks_all)}</div>
                            {share(w.nodes_all, fleet_all, "all time")}</td>
                        <td>{speed}</td>
                    </tr>
                }
            })
            .collect_view();
        view! {
            <table class="contrib-workers"><tbody>
                <tr><th>"Machine"</th><th>"State"</th>
                    <th title="Nodes searched, analyses served and share of the whole fleet's nodes, in the last 24 hours">"Last 24h"</th>
                    <th title="Nodes searched, analyses served and share of the whole fleet's nodes, all time">"All time"</th>
                    <th title="Nodes per second over the searches the machine finished in the last hour">"Speed"</th></tr>
                {trs}
            </tbody></table>
        }
    })
}

/// The 14-day chart (v1 `contributors._spark` and `_spark_ticks`).
fn spark(days: &[(i64, u64)]) -> Option<AnyView> {
    if days.len() != SPARK_DAYS {
        return None;
    }
    let peak = days.iter().map(|d| d.1).max().unwrap_or(0);
    if peak == 0 {
        return None;
    }
    let total: u64 = days.iter().map(|d| d.1).sum();
    let slot = SPARK_WIDTH / SPARK_DAYS as i64;
    // `share` 1, 0.5, 0: Python keeps the integer type for 1 and 0 (`4`,
    // `38`) and prints the half as a float (`21.0`).
    let ticks: Vec<(String, String, String, bool)> = [(1.0f64, true), (0.5, false), (0.0, true)]
        .into_iter()
        .map(|(share, int)| {
            let y = SPARK_BASELINE as f64 - SPARK_MAX_BAR as f64 * share;
            let y_txt = if int { format!("{}", y as i64) } else { py_float(y) };
            let pct = (100.0 * y / SPARK_HEIGHT as f64 * 100.0).round_ties_even() / 100.0;
            let label = if share > 0.0 { human((peak as f64 * share).round_ties_even() as u64) } else { "0".into() };
            (label, y_txt, py_float(pct), share > 0.0)
        })
        .collect();
    let from = bd(days[0].0);
    let to = bd(days[SPARK_DAYS - 1].0);
    let axis = ticks.iter().map(|(label, _, pct, _)| view! { <span style=format!("top:{pct}%")>{label.clone()}</span> }).collect_view();
    let grid = ticks
        .iter()
        .filter(|t| t.3)
        .map(|(_, y, _, _)| {
            view! { <line class="grid" x1="0" y1=y.clone() x2=SPARK_WIDTH.to_string() y2=y.clone() vector-effect="non-scaling-stroke"></line> }
        })
        .collect_view();
    let bars = days
        .iter()
        .enumerate()
        .map(|(i, &(day, value))| {
            let h = if value > 0 { ((SPARK_MAX_BAR as f64 * value as f64 / peak as f64).round_ties_even() as i64).max(1) } else { 1 };
            let x = i as i64 * slot + 2;
            let tip = format!("{}: {} nodes", bd(day), human(value));
            view! {
                <rect class=(value == 0).then_some("quiet") x=x.to_string() y=(SPARK_BASELINE - h).to_string() width=(slot - 4).to_string() height=h.to_string()><title>{tip}</title></rect>
            }
        })
        .collect_view();
    let label = format!("Engine nodes per day from {from} to {to}, {} in total, peaking at {} in a day", human(total), human(peak));
    let note = format!("{from} to {to} \u{b7} {} nodes \u{b7} busiest day {}", human(total), human(peak));
    Some(
        view! {
            <section class="contrib-section">
                <h2>"Engine nodes per day "<span class="dim">{format!("last {SPARK_DAYS} days")}</span></h2>
                <div class="spark-plot">
                    <div class="spark-axis" aria-hidden="true">{axis}</div>
                    <svg class="spark" viewBox=format!("0 0 {SPARK_WIDTH} {SPARK_HEIGHT}") role="img" preserveAspectRatio="none" aria-label=label>
                        {grid}
                        {bars}
                        <line x1="0" y1=SPARK_BASELINE.to_string() x2=SPARK_WIDTH.to_string() y2=SPARK_BASELINE.to_string()></line>
                    </svg>
                </div>
                <p class="dim contrib-sparknote">{note}</p>
            </section>
        }
        .into_any(),
    )
}

/// v1 `club_slug` of the highest club reached (`_badges`).
fn badge(nodes_all: u64) -> Option<(&'static str, &'static str)> {
    const CLUBS: [(u64, &str, &str); 6] = [
        (100_000_000_000_000, "100T club", "100t"),
        (10_000_000_000_000, "10T club", "10t"),
        (1_000_000_000_000, "1T club", "1t"),
        (100_000_000_000, "100B club", "100b"),
        (10_000_000_000, "10B club", "10b"),
        (1_000_000_000, "1B club", "1b"),
    ];
    CLUBS.iter().find(|c| nodes_all >= c.0).map(|c| (c.1, c.2))
}

fn feed_item(chip: &'static str, q: &ProfileTask, when: String) -> AnyView {
    view! {
        <li><span class=format!("chip {chip}")></span>" "
            <a class="qline" href=play_href(&q.key, &q.play) title=q.full.clone()>{q.san.clone()}</a>" "
            <span class="contrib-when">{when}</span></li>
    }
    .into_any()
}

fn hidden_back(user: &str) -> impl IntoView + use<> {
    view! { <input type="hidden" name="back" value=format!("/atomicdb/user/{}/", query_value(user))/> }
}

/// What a visitor reads instead of a discreet account's queue (jean_heibig,
/// 21-Dec-2026).
pub const DISCREET_QUEUE: &str =
    "This account keeps its requests private. What it asks for goes into the tree as usual, but it is not listed here.";

fn queue_section(c: &ContributorView, is_self: bool, owner: &str, receipt: Option<(String, Option<String>)>) -> AnyView {
    if c.discreet && !is_self {
        return view! {
            <section class="contrib-section">
                <h2>{format!("{owner} queue")}</h2>
                <p class="dim">{DISCREET_QUEUE}</p>
            </section>
        }
        .into_any();
    }
    let discreet_note = (c.discreet && is_self).then(|| {
        view! {
            <p class="dim">"Discreet requests is on: only you see this list. "
                <a href="/atomicdb/notifications/settings/">"Account settings"</a></p>
        }
    });
    let user = c.user.clone();
    let waiting_total = c.pending.len() as u64 + c.pending_more;
    let served_total = c.done.len() as u64 + c.done_more;
    let has_queue = !(c.pending.is_empty() && c.leased.is_empty() && c.done.is_empty());
    let head_count = (!c.pending.is_empty()).then(|| {
        view! { " "<span class="queue-counts queue-counts-inline"><span><strong>{waiting_total}</strong>" waiting"</span></span> }
    });
    let receipt = receipt.map(|(text, undo)| {
        let form = undo.map(|id| {
            view! {
                <form method="post" action=format!("/atomicdb/queue/cancel/{id}/")>
                    <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                    {hidden_back(&user)}
                    <input type="hidden" name="undo" value="1"/>
                    <button type="submit">"Undo"</button>
                </form>
            }
        });
        view! { <div class="queue-receipt">{text}" "{form}</div> }
    });
    let body = if has_queue {
        let leased = if c.leased.is_empty() {
            view! { <p class="dim">{format!("Nothing of {} is on a worker right now.", if is_self { "yours" } else { "theirs" })}</p> }
                .into_any()
        } else {
            let items = c
                .leased
                .iter()
                .map(|q| {
                    let mut tail = String::new();
                    if !q.since.is_empty() {
                        tail.push_str(&format!(" \u{b7} started {}", q.since));
                    }
                    if q.quiet {
                        tail.push_str(" \u{b7} no recent heartbeat");
                    }
                    let left = q.eta_secs.map(|s| {
                        view! { " \u{b7} "<span title=crate::format::ETA_LEFT_TITLE>{format!("est. {} left", crate::format::eta(Some(s)))}</span> }
                    });
                    view! {
                        <li><span class="chip hot"></span>" "
                            <a class="qline" href=play_href(&q.key, &q.play) title=q.full.clone()>{q.san.clone()}</a>" "
                            <span class="contrib-when">{format!("\u{a0}{} nodes on ", human(q.budget))}<b>{q.machine.clone()}</b>{tail}{left}</span></li>
                    }
                })
                .collect_view();
            view! { <ul class="feed">{items}</ul> }.into_any()
        };
        let pending = if c.pending.is_empty() {
            view! { <p class="dim">"Nothing waiting."</p> }.into_any()
        } else {
            let items = c
                .pending
                .iter()
                .map(|q| {
                    let place = match q.place {
                        Some(p) => view! { <span class="t" title="Place in the visitor queue: how many requests are served before this one">{format!("#{p}")}</span> }.into_any(),
                        None => view! { <span class="t" title="No place yet: this request is outside the band the workers serve right now">"\u{2013}"</span> }.into_any(),
                    };
                    let opening = (!q.opening.is_empty()).then(|| view! { <strong title="Last named opening on this line">{q.opening.clone()}</strong>" " });
                    let when = (!q.when.is_empty()).then(|| format!(" \u{b7} asked {}", q.when));
                    let backers = (q.backers > 0)
                        .then(|| format!(" \u{b7} {} more {} asked for this", q.backers, if q.backers == 1 { "person" } else { "people" }));
                    let background = q.background.then(|| {
                        view! { " \u{b7} "<span title="Queued through the API: served after this account's requests from the website">"background"</span> }
                    });
                    let withdraw = is_self.then(|| {
                        let tip = if q.backers > 0 {
                            "Take your name off this request. Other people asked for the same position, so it stays in the queue under them."
                        } else {
                            "Take this request out of the queue. Nothing has been spent on it yet, and you can put it back."
                        };
                        view! {
                            " "<form class="queue-cancel" method="post" action=format!("/atomicdb/queue/cancel/{}/", q.task_id)>
                                <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                                {hidden_back(&c.user)}
                                <button type="submit" title=tip>"Withdraw"</button>
                            </form>
                        }
                    });
                    view! {
                        <li>{place}" "{opening}
                            <a class="qline" href=play_href(&q.key, &q.play) title=q.full.clone()>{q.san.clone()}</a>" "
                            <span class="contrib-when">{format!("\u{a0}{} nodes", human(q.budget))}{when}{backers}{background}</span>
                            {withdraw}</li>
                    }
                })
                .collect_view();
            let more = (c.pending_more > 0).then(|| view! { <p class="dim">{format!("and {} more waiting.", c.pending_more)}</p> });
            let clear = (is_self && waiting_total > 0).then(|| {
                view! {
                    <details class="queue-clear">
                        <summary>"Clear my queue"</summary>
                        <p class="dim">{format!(
                            "This takes all {waiting_total} of your waiting request{} out of the queue. Anything already running keeps running, and a request somebody else also asked for stays in the queue under them. There is no undo for this one.",
                            s(waiting_total)
                        )}</p>
                        <form method="post" action="/atomicdb/queue/clear/">
                            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                            {hidden_back(&c.user)}
                            <input type="hidden" name="confirm" value="1"/>
                            <button type="submit">{format!("Withdraw all {waiting_total}")}</button>
                        </form>
                    </details>
                }
            });
            view! { <ul class="feed">{items}</ul>{more}{clear} }.into_any()
        };
        let done = if c.done.is_empty() {
            view! { <p class="dim">"Nothing served yet."</p> }.into_any()
        } else {
            let items = c
                .done
                .iter()
                .map(|q| {
                    let when = if q.when.is_empty() { String::new() } else { format!(" \u{b7} {}", q.when) };
                    feed_item("won", q, format!("\u{a0}{} nodes{when}", human(q.nodes)))
                })
                .collect_view();
            let more = (c.done_more > 0).then(|| view! { <p class="dim">{format!("and {} more served.", c.done_more)}</p> });
            view! { <ul class="feed">{items}</ul>{more} }.into_any()
        };
        view! {
            <h3 class="contrib-sub">{format!("Running now \u{b7} {} ", human(c.running_total))}
                <a style="font-weight:normal;font-size:.85em" href=format!("/atomicdb/queue/{}/", query_value(&c.user))>"view queue only"</a></h3>
            {leased}
            <div class="queue-cols"><div>
                <h3 class="contrib-sub">{format!("Waiting \u{b7} {}", human(waiting_total))}</h3>
                {pending}
            </div><div>
                <h3 class="contrib-sub">{format!("Served \u{b7} {}", human(served_total))}</h3>
                {done}
            </div></div>
        }
        .into_any()
    } else {
        view! {
            <p class="dim">"No analysis requests yet. Open any position in the explorer and ask for one: it lands in this queue, and a worker picks it up before the tree's own exploration."</p>
        }
        .into_any()
    };
    view! {
        <section class="contrib-section">
            <h2>{format!("{owner} queue")}{head_count}</h2>
            {discreet_note}
            {receipt}
            {body}
        </section>
    }
    .into_any()
}

/// The page.  `is_self`: the visitor is this account (titles say "Your",
/// the forms and the receipt appear).
pub fn render(c: ContributorView, is_self: bool, query: &HashMap<String, String>) -> Page {
    let receipt = queue_receipt(query, is_self);
    let title = format!("{} \u{b7} AtomicDB", c.user);
    let body = html(move || {
        let owner = if is_self { "Your".to_string() } else { format!("{}\u{2019}s", c.user) };
        let badges = badge(c.nodes_all).map(|(label, slug)| {
            view! {
                <div class="contrib-badges"><a class="contrib-badge" href=format!("/atomicdb/clubs/{slug}/")
                    title=format!("Engine nodes searched by this account's workers. Every account in the {label}")>{label}</a></div>
            }
        });
        let has_counters = c.requests_total > 0 || c.nodes_all > 0;
        let has_proofs = c.proofs.1 > 0;
        let stats = (has_counters || has_proofs || c.first_at.is_some()).then(|| {
            let rank = (c.rank_all.is_some() || c.rank_24h.is_some()).then(|| {
                let all = c.rank_all.map(|r| {
                    view! { <span title="Standing among every account with workers, by engine nodes, all time"><strong>{format!("#{}", r.rank)}</strong>{format!(" of {} all time", r.of)}</span> }
                });
                let day = c.rank_24h.map(|r| {
                    view! { <span title="Standing among the accounts whose workers searched anything in the last 24 hours"><strong>{format!("#{}", r.rank)}</strong>{format!(" of {} today", r.of)}</span> }
                });
                view! { <div><dt>"Rank"</dt><dd>{all}{day}</dd></div> }
            });
            let nodes = (c.nodes_all > 0).then(|| {
                view! {
                    <div><dt>"Workers"</dt><dd><span title="Engine nodes searched by this account's workers, all time"><strong>{human(c.nodes_all)}</strong>" nodes"</span><span title="Analyses served by this account's workers, all time"><strong>{human(c.tasks_all)}</strong>" analyses"</span></dd></div>
                    <div><dt>"Last 24h"</dt><dd><span title="Engine nodes searched by this account's workers in the last 24 hours"><strong>{human(c.nodes_24h)}</strong>" nodes"</span><span title=format!("Share of the {} nodes the whole fleet searched in the last 24 hours", human(c.fleet_nodes_24h))><strong>{format!("{}%", py_float(c.fleet_share))}</strong>" of the fleet"</span></dd></div>
                }
            });
            let requests = has_counters.then(|| {
                view! { <div><dt>"Requests"</dt><dd><span title="Analyses this account asked for from the explorer"><strong>{human(c.requests_total)}</strong>" made"</span></dd></div> }
            });
            let proofs = (c.proofs.1 > 0 && (is_self || !c.discreet)).then(|| {
                let (accepted, all) = c.proofs;
                view! { <div><dt>"Proofs"</dt><dd><a href=format!("/atomicdb/proofs/{}/", query_value(&c.user)) title="Proof files this account uploaded"><strong>{accepted}</strong>{format!(" accepted of {all}")}</a></dd></div> }
            });
            let since = c.first_at.map(|t| view! { <div><dt>"Since"</dt><dd><span title="First contribution"><strong>{md_y(t)}</strong></span></dd></div> });
            view! { <dl class="contrib-stats">{rank}{nodes}{requests}{proofs}{since}</dl> }
        });
        let workers = if c.workers.is_empty() {
            view! {
                <p class="dim">"No workers under this account. A machine that runs the AtomicDB client with these credentials shows up here, with what it has searched."</p>
            }
            .into_any()
        } else {
            let more = (c.workers_more > 0).then(|| {
                let src = format!("/atomicdb/user/{}/workers/", query_value(&c.user));
                view! {
                    <p class="contrib-more" id="contrib-workers-more"><a href="?workers=all#contrib-workers" data-src=src>{format!("Show all {} workers", c.workers_total)}</a>" "
                        <span class="dim">{format!("({} more, the most recently seen are above)", c.workers_more)}</span></p>
                    <script inner_html=SHOW_ALL_JS></script>
                }
            });
            view! { <div class="contrib-scroll" id="contrib-workers" inner_html=workers_table(&c)></div>{more} }.into_any()
        };
        let suggestions = if c.suggestions.is_empty() {
            view! { <p class="dim">"No opening names proposed yet. Any position in the explorer takes a suggestion, and an approved one is published on it."</p> }.into_any()
        } else {
            let rows = c
                .suggestions
                .iter()
                .map(|r| {
                    let name = if r.edit {
                        view! { <span class="dim">{format!("'{}' \u{2192}", r.previous)}</span>" "<strong>{r.name.clone()}</strong> }
                            .into_any()
                    } else {
                        view! { <strong>{r.name.clone()}</strong> }.into_any()
                    };
                    let css = match r.status.as_str() {
                        "approved" => "won",
                        "rejected" => "lost",
                        "pending" => "hot",
                        _ => "cold",
                    };
                    view! {
                        <tr>
                            <td>{name}<div class="dim contrib-spec">{r.when.clone()}</div></td>
                            <td><a class="qline" href=format!("/atomicdb/explore/{}/", r.key) title=r.full.clone()>{r.san.clone()}</a></td>
                            <td><span class=format!("chip {css}")></span>{r.status.clone()}</td>
                        </tr>
                    }
                })
                .collect_view();
            let more = (c.suggestions_more > 0).then(|| view! { <p class="dim">{format!("and {} more.", c.suggestions_more)}</p> });
            view! {
                <div class="contrib-scroll">
                    <table class="contrib-names"><tbody>
                        <tr><th>"Proposed name"</th><th>"Position"</th><th>"State"</th></tr>
                        {rows}
                    </tbody></table>
                </div>
                {more}
            }
            .into_any()
        };
        view! {
            <h2 class="contrib-name" style="margin-top:0">{c.user.clone()}</h2>
            {badges}
            <div class="contrib-top">
                <div>{stats}</div>
                {spark(&c.spark)}
            </div>
            {queue_section(&c, is_self, &owner, receipt)}
            <section class="contrib-section">
                <h2>{format!("{owner} workers")}</h2>
                {workers}
            </section>
            <section class="contrib-section">
                <h2>{format!("{owner} opening names")}</h2>
                {suggestions}
            </section>
        }
    });
    Page { meta: Meta { title, suggestions_link: true, ..Default::default() }, main_class: "", body, scripts: vec![] }
}

/// v1's inline "Show all N workers" script, verbatim.
const SHOW_ALL_JS: &str = r#"
  (function () {
    var more = document.getElementById("contrib-workers-more");
    var link = more.querySelector("a");
    link.addEventListener("click", function (event) {
      event.preventDefault();
      link.textContent = "Loading…";
      fetch(link.dataset.src, {credentials: "same-origin"})
        .then(function (response) {
          if (!response.ok) { throw new Error(response.status); }
          return response.text();
        })
        .then(function (html) {
          document.getElementById("contrib-workers").innerHTML = html;
          more.remove();
        })
        .catch(function () { window.location.href = link.href; });
    });
  }());
  "#;

#[cfg(test)]
mod tests {
    use super::*;

    fn q(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn receipts_like_v1() {
        assert_eq!(queue_receipt(&q(&[("cancelled", "12")]), false), None, "only on the account's own page");
        assert_eq!(queue_receipt(&q(&[("cancelled", "12")]), true).unwrap().1.as_deref(), Some("12"));
        assert_eq!(queue_receipt(&q(&[("cancelled", "x")]), true).unwrap().1, None, "the undo needs a number");
        assert_eq!(queue_receipt(&q(&[("cleared", "0")]), true).unwrap().0, "Nothing was waiting, so nothing changed.");
        assert_eq!(
            queue_receipt(&q(&[("cleared", "3"), ("handed", "1")]), true).unwrap().0,
            "Withdrew 3 waiting requests. 1 of them stayed in the queue: somebody else had asked for that position too."
        );
        assert!(queue_receipt(&q(&[("restored", "1")]), true).unwrap().0.starts_with("Request back"));
        assert_eq!(queue_receipt(&q(&[]), true), None);
    }

    /// 2-dec: a chunked clear that stopped part way says so, never "done";
    /// one refused outright says nothing changed.
    #[test]
    fn partial_and_refused_clears_say_what_happened() {
        assert_eq!(
            queue_receipt(&q(&[("cleared", "3990"), ("handed", "10"), ("left", "36000")]), true).unwrap().0,
            "Withdrew 4000 of 40000 waiting requests; 36000 are still waiting. Try again to withdraw the rest."
        );
        assert!(queue_receipt(&q(&[("clear_failed", "1")]), true).unwrap().0.starts_with("Nothing was withdrawn"));
        assert_eq!(queue_receipt(&q(&[("clear_failed", "1")]), false), None, "only on the account's own page");
        // `left=0` is a full clear.
        assert!(queue_receipt(&q(&[("cleared", "3"), ("left", "0")]), true).unwrap().0.starts_with("Withdrew 3 waiting"));
    }

    #[test]
    fn fleet_share_rounds_like_the_leaderboards() {
        assert_eq!(fleet_share(1, 0), None, "unknown fleet total: no share");
        assert_eq!(fleet_share(0, 1_000).as_deref(), Some("0%"));
        assert_eq!(fleet_share(1, 1_000_000).as_deref(), Some("<0.1%"));
        assert_eq!(fleet_share(153, 1_000).as_deref(), Some("15.3%"));
        assert_eq!(fleet_share(3_000, 4_200).as_deref(), Some("71.4%"));
        assert_eq!(fleet_share(1_000, 1_000).as_deref(), Some("100.0%"));
    }

    #[test]
    fn workers_table_shows_nodes_analyses_and_fleet_share_in_both_windows() {
        use crate::read::ProfileWorker;
        let worker = |machine: &str, n24: u64, t24: u64, nall: u64, tall: u64| ProfileWorker {
            machine: machine.into(),
            online: true,
            seen: "now".into(),
            nodes_24h: n24,
            tasks_24h: t24,
            nodes_all: nall,
            tasks_all: tall,
            ..Default::default()
        };
        let c = ContributorView {
            user: "bob".into(),
            workers: vec![worker("box#1", 3_000, 2, 3_000_003_000, 3), worker("idle", 0, 0, 500, 1)],
            fleet_nodes_24h: 4_200,
            fleet_nodes_all: 3_000_004_200,
            ..Default::default()
        };
        let t = workers_table(&c);
        // box#1: 3,000 of 4,200 today; 3,000,003,000 of 3,000,004,200 ever.
        assert!(t.contains("3,000 nodes") && t.contains("2 analyses"), "{t}");
        assert!(t.contains(">71.4% of fleet nodes<"), "{t}");
        assert!(t.contains(">100.0% of fleet nodes<"), "{t}");
        // idle: nothing today, a sliver all time.
        assert!(t.contains(">0% of fleet nodes<") && t.contains(">&lt;0.1% of fleet nodes<"), "{t}");
        assert!(t.contains("1 analysis"), "{t}");
        // The tooltip says the percent is by nodes, and of which window.
        assert!(t.contains("title=\"Share of the 4,200 nodes the whole fleet searched in the last 24 hours, by nodes\""), "{t}");
        assert!(t.contains("title=\"Share of the 3.00B nodes the whole fleet searched all time, by nodes\""), "{t}");
        assert!(t.contains("share of the whole fleet&#x27;s nodes") || t.contains("share of the whole fleet's nodes"), "{t}");
        assert_eq!(t.matches("of fleet nodes").count(), 4, "two windows for each of the two workers");
        // Without the all-time denominator (fixture data), only the 24 h share.
        let t = workers_table(&ContributorView { fleet_nodes_all: 0, ..c });
        assert_eq!(t.matches("of fleet nodes").count(), 2, "{t}");
    }

    /// jean_heibig, 21-Dec-2026: a discreet account's queue is shown to the
    /// account itself only; the counts stay; a worker's private search shows
    /// no line.
    #[test]
    fn a_discreet_queue_is_shown_to_the_account_only() {
        use crate::read::{ProfileTask, ProfileWorker, Searching};
        let task = |san: &str| ProfileTask { key: "k1".into(), san: san.into(), full: san.into(), budget: 1_000, ..Default::default() };
        let c = ContributorView {
            user: "jean".into(),
            requests_total: 3,
            pending: vec![task("1. Nf3 secret-line")],
            done: vec![task("1. e3 served-line")],
            workers: vec![ProfileWorker {
                machine: "jean-box".into(),
                online: true,
                searching: Some(Searching { budget: 500, private: true, ..Default::default() }),
                ..Default::default()
            }],
            discreet: true,
            ..Default::default()
        };
        let other = render(c.clone(), false, &HashMap::new()).body;
        assert!(other.contains(DISCREET_QUEUE), "{other}");
        assert!(!other.contains("secret-line") && !other.contains("served-line"), "{other}");
        assert!(!other.contains("/atomicdb/queue/jean/"), "no link to the queue page: {other}");
        assert!(other.contains("<strong>3</strong>"), "the request count stays: {other}");
        assert!(other.contains(">a private request<"), "{other}");
        let own = render(c.clone(), true, &HashMap::new()).body;
        assert!(own.contains("secret-line") && own.contains("served-line"), "{own}");
        assert!(own.contains("Discreet requests is on") && !own.contains(DISCREET_QUEUE), "{own}");
        // Off: everyone sees the lists, with no note.
        let open = render(ContributorView { discreet: false, ..c }, false, &HashMap::new()).body;
        assert!(open.contains("secret-line") && !open.contains("Discreet requests is on"), "{open}");
    }

    #[test]
    fn spark_geometry_like_v1() {
        let day0 = 1_795_132_800; // 2026-11-20 00:00 UTC
        let mut days: Vec<(i64, u64)> = (0..14).map(|i| (day0 + i * 86_400, 0)).collect();
        days[1].1 = 6_040_000_000_000;
        days[0].1 = 504_320_000_000;
        let html = html(|| spark(&days).unwrap());
        assert!(html.contains("height=\"34\""), "{html}");
        assert!(html.contains("x=\"22\" y=\"4\""));
        assert!(html.contains("height=\"3\""), "504B of 6.04T is 3 px");
        assert!(html.contains("class=\"quiet\""));
        assert!(html.contains("top:10.0%") && html.contains("top:52.5%") && html.contains("top:95.0%"));
        assert!(html.contains("y1=\"21.0\"") && html.contains("y1=\"4\""));
        assert!(html.contains(">3.02T<"), "half the peak");
    }
}
