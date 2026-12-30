//! v1 `workers/` (active_workers.py, workers.html, _workers_rows.html):
//! every live worker, grouped by account and, for an account running
//! `--jobs` slots, by server.
//!
//! `SiteRead::workers` hands over the raw rows (live pings with their task
//! and speed, and the quiet slots of the same accounts); the grouping below
//! ports `active_workers._groups` and `_servers` line by line.

use super::{Page, html};
use crate::format::{human, query_value, thousands};
use crate::pages::shell::Meta;
use crate::read::{FleetWorker, QuietPing, WorkersView};
use crate::time::{ago, iso_minutes};
use leptos::prelude::*;

/// v1 `metrics.LIVE_SECONDS // 60`.
pub const LIVE_MINUTES: u32 = 3;

fn s(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn es(n: u64) -> &'static str {
    if n == 1 { "" } else { "es" }
}

/// A speed under a "nodes/s" header: always in millions, so the column can
/// be read down (Max, 28-Dec-2026).
fn speed(nps: u64) -> String {
    match nps {
        0..10_000 => thousands(nps),
        10_000..1_000_000_000 => format!("{:.2}M", nps as f64 / 1e6),
        _ => human(nps),
    }
}

/// v1 `active_workers._natural`: `box#2` before `box#10`.
#[derive(PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Part {
    // Python compares an int and a str only when the same position holds both,
    // which `re.split(r'(\d+)')` never produces (even positions are text, odd
    // positions digits); the order of the variants is irrelevant.
    Num(u128),
    Text(String),
}

/// `re.split(r'(\d+)', text)`: text, digits, text, ... always starting and
/// ending with a (possibly empty) text part; text lower-cased, digits as
/// numbers.
pub fn natural(text: &str) -> Vec<Part> {
    fn part(cur: &str, digits: bool) -> Part {
        if digits { Part::Num(cur.parse().unwrap_or(u128::MAX)) } else { Part::Text(cur.to_lowercase()) }
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut digits = false;
    for c in text.chars() {
        let d = c.is_ascii_digit();
        if d != digits {
            out.push(part(&cur, digits));
            cur.clear();
            digits = d;
        }
        cur.push(c);
    }
    out.push(part(&cur, digits));
    if digits {
        out.push(Part::Text(String::new()));
    }
    out
}

/// v1 `active_workers.server_of`: `box#14` runs on `box`.
pub fn server_of(machine: &str) -> String {
    let trimmed = match machine.rfind('#') {
        Some(i) if i + 1 < machine.len() && machine[i + 1..].bytes().all(|b| b.is_ascii_digit()) => &machine[..i],
        _ => machine,
    };
    if trimmed.is_empty() { machine.to_string() } else { trimmed.to_string() }
}

pub struct Quiet {
    pub machine: String,
    pub seen: String,
    pub seen_iso: String,
}

pub struct Server<'a> {
    pub name: String,
    pub workers: Vec<&'a FleetWorker>,
    pub quiet_workers: Vec<Quiet>,
    pub live: u64,
    pub slots: u64,
    pub quiet: u64,
    pub heard: String,
    pub heard_iso: String,
    pub busy: u64,
    pub threads: u64,
    pub nps: u64,
    pub searches: u64,
}

pub struct Group<'a> {
    pub owner: String,
    pub workers: Vec<&'a FleetWorker>,
    pub threads: u64,
    pub nps: u64,
    pub searches: u64,
    pub busy: u64,
    pub requests: u64,
    pub server: u64,
    pub idle: u64,
    pub quiet: u64,
    pub heard_iso: String,
    pub quiet_workers: Vec<Quiet>,
    pub servers: Vec<Server<'a>>,
    pub down: u64,
}

fn quiet_rows(slots: &[(&str, i64)], now: i64) -> Vec<Quiet> {
    let mut v: Vec<&(&str, i64)> = slots.iter().collect();
    v.sort_by(|a, b| (natural(a.0), a.0).cmp(&(natural(b.0), b.0)));
    v.into_iter().map(|(m, seen)| Quiet { machine: m.to_string(), seen: ago(*seen, now), seen_iso: iso_minutes(*seen) }).collect()
}

fn last_heard(slots: &[(&str, i64)], now: i64) -> (String, String) {
    match slots.iter().map(|s| s.1).max() {
        Some(seen) => (ago(seen, now), iso_minutes(seen)),
        None => (String::new(), String::new()),
    }
}

fn servers<'a>(rows: &[&'a FleetWorker], quiet: &[(&'a str, i64)], now: i64) -> Vec<Server<'a>> {
    type Slots<'a> = Vec<(String, Vec<&'a FleetWorker>, Vec<(&'a str, i64)>)>;
    fn slot(by: &mut Slots<'_>, name: String) -> usize {
        match by.iter().position(|b| b.0 == name) {
            Some(i) => i,
            None => {
                by.push((name, vec![], vec![]));
                by.len() - 1
            }
        }
    }
    let mut by: Slots<'a> = Vec::new();
    for r in rows {
        let i = slot(&mut by, server_of(&r.machine));
        by[i].1.push(r);
    }
    for q in quiet {
        let i = slot(&mut by, server_of(q.0));
        by[i].2.push(*q);
    }
    by.sort_by(|a, b| (natural(&a.0), &a.0).cmp(&(natural(&b.0), &b.0)));
    by.into_iter()
        .map(|(name, live, gone)| {
            let (heard, heard_iso) = last_heard(&gone, now);
            Server {
                name,
                quiet_workers: quiet_rows(&gone, now),
                live: live.len() as u64,
                slots: (live.len() + gone.len()) as u64,
                quiet: gone.len() as u64,
                heard,
                heard_iso,
                busy: live.iter().filter(|w| w.task.is_some()).count() as u64,
                threads: live.iter().map(|w| u64::from(w.threads)).sum(),
                nps: live.iter().map(|w| w.nps).sum(),
                searches: live.iter().map(|w| w.searches).sum(),
                workers: live,
            }
        })
        .collect()
}

/// v1 `active_workers._groups`: one summary per account, the most workers
/// first, then the fastest.
pub fn groups<'a>(workers: &'a [FleetWorker], quiet: &'a [QuietPing], now: i64) -> Vec<Group<'a>> {
    let mut order: Vec<&str> = Vec::new();
    for w in workers {
        if !order.contains(&w.owner.as_str()) {
            order.push(&w.owner);
        }
    }
    let mut out: Vec<Group<'a>> = order
        .into_iter()
        .map(|owner| {
            let rows: Vec<&FleetWorker> = workers.iter().filter(|w| w.owner == owner).collect();
            let gone: Vec<(&str, i64)> = quiet.iter().filter(|q| q.owner == owner).map(|q| (q.machine.as_str(), q.seen)).collect();
            let busy = rows.iter().filter(|w| w.task.is_some()).count() as u64;
            let requests = rows.iter().filter(|w| w.task.as_ref().is_some_and(|t| t.source == "USER")).count() as u64;
            let servers = servers(&rows, &gone, now);
            let split = servers.iter().any(|s| s.slots > 1);
            let (_, heard_iso) = last_heard(&gone, now);
            Group {
                owner: owner.to_string(),
                threads: rows.iter().map(|w| u64::from(w.threads)).sum(),
                nps: rows.iter().map(|w| w.nps).sum(),
                searches: rows.iter().map(|w| w.searches).sum(),
                busy,
                requests,
                server: busy - requests,
                idle: rows.len() as u64 - busy,
                quiet: gone.len() as u64,
                heard_iso,
                quiet_workers: quiet_rows(&gone, now),
                down: if split { servers.iter().filter(|s| s.live == 0).count() as u64 } else { 0 },
                servers: if split { servers } else { vec![] },
                workers: rows,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        (b.workers.len(), b.nps)
            .cmp(&(a.workers.len(), a.nps))
            .then_with(|| a.owner.to_lowercase().cmp(&b.owner.to_lowercase()))
            .then_with(|| a.owner.cmp(&b.owner))
    });
    out
}

fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut up = true;
    for c in s.chars() {
        if up {
            out.extend(c.to_uppercase());
        } else {
            out.extend(c.to_lowercase());
        }
        up = !c.is_alphanumeric();
    }
    out
}

/// The tooltip of a discreet account's request (jean_heibig, 21-Dec-2026).
pub const PRIVATE_TITLE: &str = "Asked for by an account with discreet requests on: the result goes into the tree as usual";

fn requester(t: &crate::read::FleetTask) -> AnyView {
    match t.requester.as_str() {
        "account" => {
            let more = (t.more > 0).then(|| {
                view! { " "<span class="dim" title="Other accounts asked for the same position">{format!("and {} more", t.more)}</span> }
            });
            view! { <a href=format!("/atomicdb/user/{}/", query_value(&t.requested_by))>{t.requested_by.clone()}</a>{more} }.into_any()
        }
        "anonymous" => view! { <span title="Asked for by a visitor who was not signed in">"Anonymous"</span> }.into_any(),
        _ => match t.reason.as_str() {
            "sweep" => view! { <span class="dim" title="Nobody asked for this one: the server is searching again, with the current engine, a position searched once that looked clearly won but was not proven">"server: re-search"</span> }.into_any(),
            "repair" => view! { <span class="dim" title="Nobody asked for this one: the server picked it to search again a position whose last search was shallow, or one with no search of its own between searched positions">"server: repair"</span> }.into_any(),
            _ => view! { <span class="dim" title="Nobody asked for this one: the server picked it itself">"server"</span> }.into_any(),
        },
    }
}

/// `_workers_rows.html`: the live slots, then the quiet ones.
fn rows_table(rows: &[&FleetWorker], quiet: &[Quiet]) -> AnyView {
    let live = rows
        .iter()
        .map(|w| {
            let mut spec =
                if w.threads > 0 { format!("{} thread{}", w.threads, s(u64::from(w.threads))) } else { "threads not reported".into() };
            if w.hash_mb > 0 {
                spec.push_str(&format!(" \u{b7} {} MB hash", w.hash_mb));
            }
            if !w.os.is_empty() {
                spec.push_str(&format!(" \u{b7} {}", w.os));
            }
            let build = w.build.map(|b| view! { " \u{b7} "<span title="AtomicDB worker build">{format!("build {b}")}</span> });
            let rate = if w.nps > 0 {
                view! { {speed(w.nps)}<div class="dim contrib-spec">{format!("{} search{}", human(w.searches), es(w.searches))}</div> }
                    .into_any()
            } else {
                no_speed()
            };
            let task = match &w.task {
                // jean_heibig, 21-Dec-2026: a discreet account's request.
                Some(t) if t.private => {
                    let mut spec = format!("{} nodes \u{b7} {}", human(t.budget), title_case(&t.source));
                    if !t.since.is_empty() {
                        spec.push_str(&format!(" \u{b7} started {}", t.since));
                    }
                    view! {
                        <td><span class="chip hot"></span><span class="dim" title=PRIVATE_TITLE>"a private request"</span>
                            <div class="dim contrib-spec">{spec}</div></td>
                        <td><span class="dim" title=PRIVATE_TITLE>"a user"</span></td>
                    }
                    .into_any()
                }
                Some(t) => {
                    let href = if t.play.is_empty() {
                        format!("/atomicdb/explore/{}/", t.key)
                    } else {
                        format!("/atomicdb/explore/{}/?play={}", t.key, query_value(&t.play))
                    };
                    let mut spec = format!("{} nodes \u{b7} {}", human(t.budget), title_case(&t.source));
                    if !t.since.is_empty() {
                        spec.push_str(&format!(" \u{b7} started {}", t.since));
                    }
                    view! {
                        <td><span class="chip hot"></span><a class="qline" href=href title=t.full.clone()>{t.san.clone()}</a>
                            <div class="dim contrib-spec">{spec}</div></td>
                        <td>{requester(t)}</td>
                    }
                    .into_any()
                }
                None => view! { <td><span class="chip cold"></span><span class="dim">"between tasks"</span></td><td></td> }.into_any(),
            };
            view! {
                <tr data-machine=w.machine.clone() data-owner=w.owner.clone()>
                    <td><strong>{w.machine.clone()}</strong>
                        <div class="dim contrib-spec">{spec}{build}</div></td>
                    <td class="num">{rate}</td>
                    {task}
                </tr>
            }
        })
        .collect_view();
    let gone = quiet
        .iter()
        .map(|q| {
            view! {
                <tr class="fleet-quiet-row">
                    <td><strong>{q.machine.clone()}</strong></td>
                    <td></td>
                    <td><span class="chip warm"></span><span class="fleet-quiet" title=format!("No heartbeat in the last {LIVE_MINUTES} minutes; last one {}", q.seen_iso)>{format!("quiet, last heard {}", q.seen)}</span></td>
                    <td></td>
                </tr>
            }
        })
        .collect_view();
    view! {
        <div class="contrib-scroll">
            <table class="contrib-workers fleet-workers"><tbody>
                <tr><th>"Worker"</th><th class="num" title="Nodes per second over the searches the worker finished in the last hour">"Speed "<span class="fleet-unit">"nodes/s"</span></th><th title="The position it is searching right now">"Searching"</th><th title="Who asked for that search">"Requester"</th></tr>
                {live}
                {gone}
            </tbody></table>
        </div>
    }
    .into_any()
}

fn no_speed() -> AnyView {
    view! { <span class="dim" title="No search finished in the last hour">"\u{2013}"</span> }.into_any()
}

fn speed_cell(nps: u64) -> AnyView {
    if nps > 0 { view! { <span>{speed(nps)}</span> }.into_any() } else { view! { <span>{no_speed()}</span> }.into_any() }
}

fn server_block(sv: &Server<'_>) -> AnyView {
    let state = if sv.quiet > 0 {
        let what = if sv.live > 0 { format!("{} quiet", sv.quiet) } else { "down".into() };
        view! { <span class="fleet-quiet" title=format!("Last heartbeat {}", sv.heard_iso)>{format!("{what}, last heard {}", sv.heard)}</span> }.into_any()
    } else if sv.busy > 0 {
        format!("{} searching", sv.busy).into_any()
    } else {
        "between tasks".into_any()
    };
    let slots = if sv.quiet > 0 { format!("{}/{}", sv.live, sv.slots) } else { sv.live.to_string() };
    view! {
        <details class="fleet-server">
            <summary class="fleet-owner-row fleet-server-row">
                <span class="fleet-owner-name">{sv.name.clone()}" "<span class="dim contrib-spec">{state}</span></span>
                <span>{slots}" "<span class="dim contrib-spec">{format!("{} thread{}", human(sv.threads), s(sv.threads))}</span></span>
                {speed_cell(sv.nps)}
                <span>{human(sv.searches)}</span>
            </summary>
            {rows_table(&sv.workers, &sv.quiet_workers)}
        </details>
    }
    .into_any()
}

fn group_block(g: &Group<'_>) -> AnyView {
    let quiet = (g.quiet > 0).then(|| {
        let what = if g.down > 0 { format!("{} server{} down", g.down, s(g.down)) } else { format!("{} quiet", g.quiet) };
        view! {
            " \u{b7} "<span class="fleet-quiet" title=format!("Workers heard in the last day but not in the last {LIVE_MINUTES} minutes; last heartbeat {}", g.heard_iso)>{what}</span>
        }
    });
    let state = if g.busy > 0 { format!("{} searching", g.busy) } else { "between tasks".into() };
    let count = g.workers.len() as u64;
    let work = (g.busy > 0).then(|| {
        let kind = if g.requests > 0 && g.server > 0 {
            format!(" ({} request{}, {} server)", g.requests, s(g.requests), g.server)
        } else if g.requests > 0 {
            format!(" (request{})", s(g.requests))
        } else {
            " (server)".into()
        };
        let idle = if g.idle > 0 { format!(" \u{b7} {} between tasks", g.idle) } else { String::new() };
        view! { <p class="dim fleet-owner-work">{format!("{} searching{kind}{idle}", g.busy)}</p> }
    });
    let inner = if g.servers.is_empty() {
        rows_table(&g.workers, &g.quiet_workers)
    } else {
        view! { <div class="fleet-servers">{g.servers.iter().map(server_block).collect_view()}</div> }.into_any()
    };
    view! {
        <details class="fleet-owner">
            <summary class="fleet-owner-row">
                <span class="fleet-owner-name"><a href=format!("/atomicdb/user/{}/", query_value(&g.owner))>{g.owner.clone()}</a>" "
                    <span class="dim contrib-spec">{state}{quiet}</span></span>
                <span>{count.to_string()}" "<span class="dim contrib-spec">{format!("{} thread{}", human(g.threads), s(g.threads))}</span></span>
                {speed_cell(g.nps)}
                <span>{human(g.searches)}</span>
            </summary>
            {work}
            {inner}
        </details>
    }
    .into_any()
}

pub fn render(v: WorkersView) -> Page {
    let body = html(move || {
        let count = v.workers.len() as u64;
        let busy = v.workers.iter().filter(|w| w.task.is_some()).count() as u64;
        let mut owners: Vec<&str> = v.workers.iter().map(|w| w.owner.as_str()).collect();
        owners.sort_unstable();
        owners.dedup();
        let accounts = owners.len() as u64;
        let threads: u64 = v.workers.iter().map(|w| u64::from(w.threads)).sum();
        let groups = groups(&v.workers, &v.quiet, v.now);
        let content = if v.workers.is_empty() {
            view! { <p class="dim">{format!("No worker has sent a heartbeat in the last {LIVE_MINUTES} minutes.")}</p> }.into_any()
        } else {
            view! {
                <p class="dim">{format!(
                    "{count} worker{} from {accounts} account{} \u{b7} {} thread{} \u{b7} {busy} searching right now",
                    s(count), s(accounts), human(threads), s(threads)
                )}</p>
                <div class="fleet-owners">
                    <div class="fleet-owner-row fleet-owner-head"><span>"Account"</span><span>"Workers"</span><span title="Nodes per second of the account's workers added up, over the searches each finished in the last hour">"Speed "<span class="fleet-unit">"nodes/s"</span></span><span title="Searches the account's workers finished in the last hour">"Last hour "<span class="fleet-unit">"searches"</span></span></div>
                    {groups.iter().map(group_block).collect_view()}
                </div>
            }
            .into_any()
        };
        view! {
            {super::contributors::top(None, "")}
            {content}
        }
    });
    Page {
        meta: Meta { title: "Active workers \u{b7} AtomicDB".into(), ..Default::default() },
        main_class: "",
        body,
        scripts: vec!["worker-stop.js"],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::FleetTask;

    fn w(owner: &str, machine: &str, nps: u64, task: Option<&str>) -> FleetWorker {
        FleetWorker {
            machine: machine.into(),
            owner: owner.into(),
            threads: 8,
            nps,
            searches: 3,
            task: task.map(|src| FleetTask { key: "k".into(), source: src.into(), requester: "server".into(), ..Default::default() }),
            ..Default::default()
        }
    }

    #[test]
    fn natural_order_and_servers() {
        let mut v = vec!["box#10", "box#2", "Box#1", "alpha"];
        v.sort_by_key(|a| natural(a));
        assert_eq!(v, ["alpha", "Box#1", "box#2", "box#10"]);
        assert_eq!(server_of("box#14"), "box");
        assert_eq!(server_of("box"), "box");
        assert_eq!(server_of("#3"), "#3");
        assert_eq!(server_of("a#b"), "a#b");
    }

    /// jean_heibig, 21-Dec-2026: a discreet account's request shows neither
    /// its line nor its requester; an open one keeps both.
    #[test]
    fn a_private_request_shows_no_line_and_no_name() {
        let mut hidden = w("jean", "jean-box", 100, Some("USER"));
        hidden.task =
            Some(FleetTask { budget: 1_000_000, source: "USER".into(), requester: "account".into(), private: true, ..Default::default() });
        let mut open = w("bob", "bob-box", 100, Some("USER"));
        open.task = Some(FleetTask {
            key: "k2".into(),
            san: "1. e3 open-line".into(),
            full: "1. e3".into(),
            budget: 1_000,
            source: "USER".into(),
            requester: "account".into(),
            requested_by: "carol".into(),
            ..Default::default()
        });
        let html = render(WorkersView { workers: vec![hidden, open], quiet: vec![], now: 0 }).body;
        assert!(html.contains(">a private request<") && html.contains(">a user<"), "{html}");
        assert!(html.contains("1.0M nodes"), "the budget stays: {html}");
        assert!(html.contains("open-line") && html.contains("/atomicdb/user/carol/"), "{html}");
        assert!(!html.contains("/atomicdb/explore//"), "no link to an empty key: {html}");
    }

    /// Max, 30-Dec-2026: "put it in there as a 4th tab".
    #[test]
    fn what_runs_now_is_a_tab_of_the_contributors() {
        let html = render(WorkersView { workers: vec![w("ann", "a1", 100, None)], quiet: vec![], now: 0 }).body.replace("<!>", "");
        assert!(
            html.contains(">Contributors</h2>") && html.contains("<a href=\"/atomicdb/workers/\" aria-current=\"true\">Now</a>"),
            "{html}"
        );
        assert!(html.contains("<a href=\"/atomicdb/contributors/\">24 hours</a>") && html.contains("?since=week\">7 days<"), "{html}");
        assert_eq!(html.matches("aria-current").count(), 1, "{html}");
    }

    /// Max, 28-Dec-2026: the header has the words, the rows the numbers.
    #[test]
    fn a_row_holds_numbers_and_the_header_their_unit() {
        assert_eq!([961_365, 12_345_678, 1_234, 2_500_000_000].map(speed), ["0.96M", "12.35M", "1,234", "2.50B"]);
        let ws = vec![w("ann", "a#1", 961_365, None), w("ann", "a#2", 0, None)];
        let html = render(WorkersView { workers: ws, quiet: vec![], now: 0 }).body;
        assert!(html.contains("0.96M") && !html.contains("961,365"), "{html}");
        assert!(!html.contains("0.96M nodes") && !html.contains("2 workers<") && !html.contains("2 slots"), "{html}");
        assert!(html.contains("No search finished in the last hour"), "{html}");
    }

    #[test]
    fn groups_like_v1() {
        let ws = vec![
            w("ann", "a1", 100, Some("USER")),
            w("bob", "b#1", 50, Some("AUTO")),
            w("bob", "b#2", 50, None),
            w("cid", "c1", 900, None),
        ];
        let quiet = vec![QuietPing { owner: "bob".into(), machine: "z#1".into(), seen: 1000 }];
        let g = groups(&ws, &quiet, 1000 + 7200);
        // Most workers first, then the fastest.
        assert_eq!(g.iter().map(|g| g.owner.as_str()).collect::<Vec<_>>(), ["bob", "cid", "ann"]);
        let bob = &g[0];
        assert_eq!((bob.busy, bob.requests, bob.server, bob.idle, bob.quiet), (1, 0, 1, 1, 1));
        // Split by server: b (2 live slots) and z (down).
        assert_eq!(bob.servers.len(), 2);
        assert_eq!(bob.down, 1);
        assert_eq!(bob.servers[1].heard, "2\u{a0}hours ago");
        assert!(g[1].servers.is_empty(), "no server with more than one slot: not split");
    }
}
