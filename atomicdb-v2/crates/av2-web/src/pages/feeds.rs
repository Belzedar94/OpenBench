//! Three list pages: v1 `notifications/` (an account's analyses, login
//! required), `milestones/` (the event feed) and `campaigns/` (every
//! proposed campaign).  Their POSTs (mark all read, vote) stay on Django.

use super::line_row::{Line, bar, line_row};
use super::{Page, html};
use crate::format::{human, last_moves, proof_number, thousands};
use crate::pages::shell::Meta;
use crate::read::*;
use crate::time::civil;
use leptos::prelude::*;

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `29 Dec`.
fn day(ts: i64) -> String {
    let (_, m, d, ..) = civil(ts);
    format!("{d} {}", MONTHS[(m - 1) as usize])
}

/// The two pages of the bell, as tabs.
fn bell_tabs(following: bool) -> impl IntoView {
    let tab = |on: bool, href: &'static str, name: &'static str| {
        view! { <a href=href aria-current=on.then_some("page")>{name}</a> }
    };
    view! {
        <nav class="page-tabs" aria-label="Notifications">
            {tab(!following, "/atomicdb/notifications/", "Notifications")}
            {tab(following, "/atomicdb/following/", "Lines I follow")}
        </nav>
    }
}

/// `following/`: every position the account follows, with its small board,
/// its eval now and how far it moved since (Max, 27-Dec-2026).
pub fn following(rows: Vec<Followed>, full: bool) -> Page {
    let body = html(move || {
        let list = if rows.is_empty() {
            view! { <p class="dim">"Nothing yet. Open a position and press \u{201c}Follow\u{201d} next to its opening: the bell tells you when its eval jumps or it is solved."</p> }.into_any()
        } else {
            view! { <ul class="line-rows">{rows.iter().map(followed_row).collect_view()}</ul> }.into_any()
        };
        let full = full.then(|| view! { <p class="queue-receipt">{format!("You follow {FOLLOW_MAX} lines, the most there can be. Unfollow one first.")}</p> });
        view! {
            <h2 style="margin-top:0">"Lines I follow"</h2>
            {bell_tabs(true)}
            {full}
            {list}
        }
    });
    Page { meta: Meta { title: "Lines I follow \u{b7} AtomicDB".into(), ..Default::default() }, main_class: "", body, scripts: vec![] }
}

fn followed_row(r: &Followed) -> AnyView {
    let name = if r.opening.is_empty() { "Position".to_string() } else { r.opening.clone() };
    let pawns = |v: Option<i32>| v.map_or("no eval yet".to_string(), crate::format::pawns_white);
    let (now, css) = match r.status {
        Status::WhiteWin => ("White wins".to_string(), "won"),
        Status::BlackWin => ("Black wins".to_string(), "lost"),
        Status::Draw => ("Draw".to_string(), "draw"),
        Status::Unknown => (pawns(r.value), "open"),
    };
    let now = r.mate.map_or_else(|| now.clone(), |m| format!("{now} \u{b7} {}", crate::format::verdict_mate(m)));
    let since = match (r.status, r.was) {
        (Status::Unknown, (Some(x), Status::Unknown)) => match r.value.map(|v| v - x) {
            Some(0) | None => "no change".to_string(),
            Some(d) => format!("{} since you followed it", crate::format::pawns_white(d)),
        },
        (s, (_, was)) if s == was => "already solved when you followed it".to_string(),
        (_, (v, _)) => format!("was {}", pawns(v)),
    };
    let href = if r.play.is_empty() {
        format!("/atomicdb/explore/{}/", r.key)
    } else {
        format!("/atomicdb/explore/{}/?play={}", r.key, crate::format::query_value(&r.play))
    };
    let line = Line {
        href,
        name,
        moves: r.full.clone(),
        title: format!("You followed it {}", r.since),
        fen: Some(r.fen.clone()),
        ..Default::default()
    };
    let side = view! {
        <form method="post" action=format!("/atomicdb/follow/{}/", r.key)>
            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
            <input type="hidden" name="on" value="0"/>
            <input type="hidden" name="back" value="/atomicdb/following/"/>
            <button type="submit" class="reqbtn ghost">"Unfollow"</button>
        </form>
    };
    let under = view! { <p class="line-facts"><span class=format!("line-result {css}")>{now}</span><span>{since}</span></p> };
    line_row(line, None, Some(side.into_any()), under.into_any())
}

pub fn notifications(n: Notices) -> Page {
    let body = html(move || {
        let list = if n.rows.is_empty() {
            view! { <p class="dim">"Nothing yet. Request an analysis: the results worth a look show up here."</p> }.into_any()
        } else {
            let rows = n
                .rows
                .iter()
                .map(|r| {
                    let place = r.place();
                    let line = (!place.is_empty()).then(|| view! { " \u{b7} "{place} });
                    view! {
                        <li class=if r.seen { "notif-row" } else { "notif-row unseen" }>
                            <a class="notif-link" href=r.href() title=r.full.clone()><b>{r.what.clone()}</b>{line}</a>" "
                            <span class="notif-when dim">{r.ago.clone()}</span>
                        </li>
                    }
                })
                .collect_view();
            view! {
                <form class="notif-markall" method="post" action="/atomicdb/notifications/">
                    <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                    <input type="hidden" name="back" value="/atomicdb/notifications/"/>
                    <button type="submit" class="reqbtn ghost">"Mark all read"</button>
                </form>
                <ul class="notif-list">{rows}</ul>
            }
            .into_any()
        };
        view! {
            <h2 style="margin-top:0">"Notifications"</h2>
            {bell_tabs(false)}
            <p class="dim notif-lede"><a href="/atomicdb/notifications/settings/">"Choose what you get"</a></p>
            {list}
        }
    });
    Page { meta: Meta { title: "Notifications \u{b7} AtomicDB".into(), ..Default::default() }, main_class: "", body, scripts: vec![] }
}

/// The values of `?sort=` on the pages of proofs.
pub const PROOF_ORDERS: [&str; 4] = ["size", "-size", "mate", "-mate"];

/// `proofs/` and `proofs/<user>/`: the uploaded proofs (seaside_cliff,
/// 23-Dec-2026), in the order `sort`.  One board shows the position of the
/// row under the pointer (Max, 29-Dec-2026; `proofs.js`).
pub fn proofs(rows: Vec<ProofUpload>, user: Option<&str>, sort: &str, page: usize) -> Page {
    let user = user.map(str::to_string);
    let title = match &user {
        Some(u) => format!("Proofs from {u}"),
        None => "Uploaded proofs".to_string(),
    };
    let (heading, sort) = (title.clone(), sort.to_string());
    let body = html(move || {
        let one = user.is_some();
        let first = rows.iter().find(|p| p.fen.is_some()).cloned();
        let items = rows.iter().map(|p| proof_rows(p, one)).collect_view();
        // A second click on a column turns it round.
        let column = |by: &str, name: &'static str, title: &'static str| {
            let (next, on, arrow) = match sort.strip_suffix(by) {
                Some("") => (format!("-{by}"), Some("descending"), "\u{a0}\u{2193}"),
                Some(_) => (by.to_string(), Some("ascending"), "\u{a0}\u{2191}"),
                None => (by.to_string(), None, ""),
            };
            view! { <th class="n" aria-sort=on><a href=format!("?sort={next}") title=title>{name}</a>{arrow}</th> }
        };
        let at = |n: usize| match (sort.as_str(), n) {
            ("", n) => format!("?page={n}"),
            (s, n) => format!("?sort={s}&page={n}"),
        };
        let list = if rows.is_empty() {
            view! { <p class="dim">{if page > 1 { "No more proofs." } else { "No proofs yet." }}</p> }.into_any()
        } else {
            view! {
                <table>
                    <thead><tr>
                        <th>{if sort.is_empty() { "Position".into_any() } else { view! { <a href="?" title="The newest first">"Position"</a> }.into_any() }}</th>
                        {column("mate", "Mate", "The length of the mate that it proves, in moves")}
                        {column("size", "Size", "How many positions the proof has")}
                        {(!one).then(|| view! { <th>"By"</th> })}
                        <th></th>
                    </tr></thead>
                    <tbody>{items}</tbody>
                </table>
            }
            .into_any()
        };
        let older = rows.len() == crate::read::PROOFS_A_PAGE;
        view! {
            <div class="proofs-head">
                <h1>{heading}</h1>
                {one.then(|| view! { <a href="/atomicdb/proofs/">"From everybody"</a> })}
                <a href="/atomicdb/docs/method/#upload-proof">"How to upload a proof"</a>
            </div>
            <div class="proofs" id="proofs">
                {first.map(|p| view! {
                    <div class="proofs-still">
                        {super::milestones::mini_board(p.fen.as_deref().unwrap_or_default())}
                        <p id="proof-line">{p.full.clone()}</p>
                        <p id="proof-says" class="dim">{p.text.clone()}</p>
                    </div>
                })}
                <div class="proofs-list">
                    {list}
                    <p class="proofs-pages">
                        {(page > 1).then(|| view! { <a href=at(page - 1) rel="prev">"Previous"</a>" " })}
                        {older.then(|| view! { <a href=at(page + 1) rel="next">"Next"</a> })}
                    </p>
                </div>
            </div>
        }
    });
    Page {
        meta: Meta { title: format!("{title} \u{b7} AtomicDB"), ..Default::default() },
        main_class: "",
        body,
        scripts: vec!["proofs.js"],
    }
}

/// How many plies a row of the proofs shows of its line.
const PROOF_ROW_MOVES: usize = 3;

const DOWNLOAD_ICON: &str = r#"<svg aria-hidden="true" height="18" viewBox="0 0 24 24" width="18"><path d="M12 4v11M7 11l5 5 5-5M5 20h14" fill="none" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round" stroke-width="2"></path></svg>"#;

/// The last cells of a proof: its numbers, who made it and the file.
fn proof_cells(p: &ProofUpload, one: bool) -> impl IntoView + use<> {
    let dash = || view! { <span class="dim">"\u{2013}"</span> }.into_any();
    let now = p.now.map(|n| view! { <div class="dim" title="The shortest mate the site has now">"now "{n}</div> });
    let who = (!one).then(|| {
        let name = if p.user.is_empty() {
            view! { <span class="dim">"private"</span> }.into_any()
        } else {
            view! { <a href=format!("/atomicdb/proofs/{}/", crate::format::query_value(&p.user))>{p.user.clone()}</a> }.into_any()
        };
        view! { <td>{name}</td> }
    });
    let file = p.key.as_ref().filter(|_| p.accepted).map(|k| {
        let href = format!("/atomicdb/api/proof?key={k}&upload={}", p.id);
        view! { <a class="proof-get" href=href download="" title="Download the proof (.pvr)" aria-label="Download the proof" inner_html=DOWNLOAD_ICON></a> }
    });
    view! {
        <td class="n">{p.mate.map_or_else(dash, |n| n.to_string().into_any())}{now}</td>
        <td class="n">{p.size.map_or_else(dash, |n| thousands(n).into_any())}</td>
        {who}
        <td>{file}</td>
    }
}

/// A position with its smallest proof: the opening it belongs to and its
/// numbers; the other proofs below it, folded.
fn proof_rows(p: &ProofUpload, one: bool) -> impl IntoView + use<> {
    let last = last_moves(&p.full, PROOF_ROW_MOVES);
    let (name, moves) = if p.opening.is_empty() { (last, String::new()) } else { (p.opening.clone(), format!("{last} \u{b7} ")) };
    let title = match &p.key {
        Some(k) => view! { <a class="proof-open" href=format!("/atomicdb/explore/{k}/")>{name}</a> }.into_any(),
        None => view! { <span class="dim">"not in the tree"</span> }.into_any(),
    };
    let below = if p.accepted {
        view! { {moves}{day(p.ts)} }.into_any()
    } else {
        view! { <span class="lost-ink">"Rejected: "{p.text.clone()}</span>" \u{b7} "{day(p.ts)} }.into_any()
    };
    let rest = (!p.more.is_empty()).then(|| {
        view! { " \u{b7} "<button type="button" class="proof-rest" aria-expanded="false" title="The other proofs of this position">{format!("{} more", p.more.len())}</button> }
    });
    let others = p
        .more
        .iter()
        .map(|m| view! { <tr class="proof-more" hidden><td class="dim">{day(m.ts)}</td>{proof_cells(m, one)}</tr> })
        .collect_view();
    view! {
        <tr data-fen=p.fen.clone() data-line=p.full.clone() data-says=p.text.clone()>
            <td>{title}<div class="dim">{below}{rest}</div></td>
            {proof_cells(p, one)}
        </tr>
        {others}
    }
}

/// How many campaigns the home page shows (v1 `home_limit`).
pub const HOME_LIMIT: usize = 6;

/// What a campaign's row leaves out, one fact a line, for the pointer.
fn details(c: &CampaignRow) -> String {
    let mut out = Vec::new();
    if !c.line_shown.is_empty() {
        out.push(c.line_shown.clone());
    }
    if let Some(r) = &c.reach {
        let more = if r.capped { "+" } else { "" };
        out.push(format!("{} of {}{more} positions explored, {} solved", human(r.explored), human(r.total), human(r.resolved)));
        out.extend(r.measured_ago.as_ref().map(|a| format!("Counted {a} ago")));
    }
    match &c.proof {
        Some(p) if !p.proven && !p.refuted => {
            out.push(format!("{} positions to prove a White win, {} to show it is not", proof_number(p.pn), proof_number(p.dn)));
        }
        _ => {}
    }
    out.push(format!("Proposed by {}", c.proposed_by));
    out.join("\n")
}

fn votes(n: u64) -> String {
    format!("{} vote{}", human(n), if n == 1 { "" } else { "s" })
}

/// The share of a line already solved.
fn share(pct: f64) -> AnyView {
    bar(pct, "Share of this line already solved", format!("{pct:.1}%"), " solved".into())
}

/// A waiting campaign's progress: its result once the line has one.
fn progress(c: &CampaignRow) -> AnyView {
    let result = c.proof.as_ref().and_then(|p| match (p.proven, p.refuted) {
        (true, _) => Some(("won", "Proven win for White")),
        (_, true) => Some(("draw", "Shown White cannot win")),
        _ => None,
    });
    match (result, c.reach.as_ref()) {
        (Some((css, words)), _) => view! { <p class="line-facts"><span class=format!("line-result {css}")>{words}</span></p> }.into_any(),
        (None, Some(r)) => share(r.solved_pct),
        (None, None) => view! { <p class="line-facts"><span>"Not counted yet"</span></p> }.into_any(),
    }
}

/// The votes and the button to add one, in one.
fn vote_button(c: &CampaignRow) -> impl IntoView + use<> {
    view! {
        <form method="post" action=format!("/atomicdb/campaign/{}/vote/", c.id)>
            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
            <input type="hidden" name="back" value="campaigns"/>
            <button class="reqbtn line-vote" title="Vote for this campaign" aria-label=format!("Vote for {}, {} now", c.title, votes(c.votes))>
                {votes(c.votes)}<b aria-hidden="true">"+"</b>
            </button>
        </form>
    }
}

/// A campaign that waits for votes.
fn waiting_row(c: &CampaignRow, tag: Option<AnyView>, owner: bool) -> AnyView {
    let line = Line {
        href: format!("/atomicdb/explore/{}/", c.root_key),
        name: c.title.clone(),
        moves: c.line_shown.clone(),
        title: details(c),
        fen: c.fen.clone(),
        ..Default::default()
    };
    let side = view! {
        {vote_button(c)}
        {owner.then(|| view! {
            {owner_button(c.id, "activate", "Activate", false)}
            {owner_button(c.id, "pause", "Pause", true)}
        })}
    };
    line_row(line, tag, Some(side.into_any()), progress(c))
}

/// The list's orders (Max, 28-Dec-2026): votes as the site gives them, the
/// share solved, or the newest proposal.
fn order(rows: &mut [CampaignRow], sort: &str) {
    match sort {
        "solved" => {
            let pct = |c: &CampaignRow| c.reach.as_ref().map_or(-1.0, |r| r.solved_pct);
            rows.sort_by(|a, b| pct(b).total_cmp(&pct(a)));
        }
        "new" => rows.sort_by_key(|c| std::cmp::Reverse(c.id)),
        _ => {}
    }
}

/// v1 `CAMPAIGN_MESSAGES`: what a campaign button did (`?campaign=`).
pub fn campaign_message(status: &str) -> Option<&'static str> {
    Some(match status {
        "ok" => "Thanks: your line is on the board and open to votes.",
        "exists" => "That line was already proposed. Your vote counts on its row.",
        "rate-limited" => "Daily proposal limit reached, try again tomorrow.",
        "unknown-position" => "That position is not in the tree yet.",
        "name-taken" => "That title is already in use. Pick another one.",
        "voted" => "Vote counted.",
        "already" => "You had already voted for that campaign.",
        "activated" => "Campaign activated.",
        "paused" => "Campaign paused.",
        "done" => "Campaign closed.",
        _ => return None,
    })
}

/// One of the campaign owner's buttons (v1 home.html and campaigns.html under
/// `campaign_owner`): `campaign/<id>/state/`, back to the campaigns page.
pub fn owner_button(id: u64, action: &'static str, label: &'static str, ghost: bool) -> impl IntoView + use<> {
    view! {
        <form method="post" action=format!("/atomicdb/campaign/{id}/state/")>
            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
            <input type="hidden" name="back" value="campaigns"/>
            <input type="hidden" name="action" value=action/>
            <button class=if ghost { "reqbtn ghost" } else { "reqbtn" }>{label}</button>
        </form>
    }
}

pub fn campaigns(rows: Vec<CampaignRow>, status: Option<&str>) -> Page {
    campaigns_as(rows, (vec![], None), status, "", false)
}

/// The campaigns page; `owner` (the visitor's `is_staff`, v1
/// `campaign_owner`) adds the Activate and Pause buttons.
pub fn campaigns_as(
    mut rows: Vec<CampaignRow>,
    (running, trending): (Vec<CampaignCard>, Option<(CampaignRow, u64)>),
    status: Option<&str>,
    sort: &str,
    owner: bool,
) -> Page {
    let message = status.and_then(campaign_message);
    // The one with a card is not in the list too.
    rows.retain(|c| trending.as_ref().is_none_or(|(t, _)| t.id != c.id));
    let sort = match sort {
        "solved" => "solved",
        "new" => "new",
        _ => "",
    };
    order(&mut rows, sort);
    let body = html(move || {
        let cards = running
            .iter()
            .map(|c| {
                let line = Line {
                    href: format!("/atomicdb/explore/{}/", c.root_key),
                    name: c.title.clone(),
                    moves: c.line_shown.clone(),
                    title: format!("{} of {} positions explored\nProposed by {}", human(c.explored), human(c.total), c.proposed_by),
                    fen: c.fen.clone(),
                    ..Default::default()
                };
                let tag = view! { <span class="line-tag running" title="The automatic queue works on this campaign">"Running"</span> };
                let side = view! {
                    <span class="line-votes">{votes(c.votes)}</span>
                    {owner.then(|| view! {
                        {owner_button(c.id, "pause", "Pause", true)}
                        {owner_button(c.id, "done", "Close", true)}
                    })}
                };
                line_row(line, Some(tag.into_any()), Some(side.into_any()), share(c.solved_pct))
            })
            .collect_view();
        let trending_card = trending.as_ref().map(|(c, week)| {
            let tag = view! {
                <span class="line-tag" title="The proposal with the most votes in the last seven days">{format!("\u{2191} {week} this week")}</span>
            };
            waiting_row(c, Some(tag.into_any()), owner)
        });
        let cards = (!running.is_empty() || trending_card.is_some())
            .then(|| view! { <ul class="line-rows campaign-cards">{cards}{trending_card}</ul> });
        let list = if rows.is_empty() {
            view! { <p class="dim">"No campaigns proposed yet. Open a line in the explorer and put it up from there."</p> }.into_any()
        } else {
            let items = rows.iter().map(|c| waiting_row(c, None, owner)).collect_view();
            view! { <ul class="line-rows campaign-list">{items}</ul> }.into_any()
        };
        let tab = |on: bool, href: &'static str, words: &'static str| view! { <a href=href aria-current=on.then_some("true")>{words}</a> };
        view! {
            <h2 class="page-title" id="campaigns">"Campaigns"</h2>
            <p class="dim campaign-lede">"The automatic queue works on the most voted open line."</p>
            {message.map(|m| view! { <p class="campaign-status">{m}</p> })}
            {cards}
            <h3>"Proposed"</h3>
            {(!rows.is_empty()).then(|| view! {
                <nav class="page-tabs" aria-label="Order">
                    {tab(sort.is_empty(), "/atomicdb/campaigns/", "Most votes")}
                    {tab(sort == "solved", "/atomicdb/campaigns/?sort=solved", "Most solved")}
                    {tab(sort == "new", "/atomicdb/campaigns/?sort=new", "Newest")}
                </nav>
            })}
            {list}
        }
    });
    Page { meta: Meta { title: "Campaigns \u{b7} AtomicDB".into(), ..Default::default() }, main_class: "", body, scripts: vec![] }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Max, 28-Dec-2026: a board, the name, the moves, a bar and the votes in
    /// their button; the counts for the pointer; the one with a card once;
    /// three orders.
    #[test]
    fn campaign_rows() {
        let row = |id, pct| CampaignRow {
            id,
            title: format!("line-{id}"),
            line_shown: "1. Nf3 f6".into(),
            proposed_by: "ana".into(),
            votes: 10 - id,
            reach: Some(Reach { capped: true, total: 300_000, explored: 5_000, resolved: 900, solved_pct: pct, measured_ago: None }),
            fen: Some("4k3/8/8/8/8/8/8/4K3 w - - 0 1".into()),
            ..Default::default()
        };
        let rows = || vec![row(1, 2.0), row(2, 9.5), row(3, 4.0)];
        let names = |sort: &str| {
            let p = campaigns_as(rows(), (vec![], Some((row(2, 9.5), 3))), None, sort, false);
            let list = p.body.split("campaign-list").nth(1).unwrap().to_string();
            assert!(!list.contains("line-2") && p.body.contains("line-2"), "{list}");
            assert!(
                list.contains("mini-board")
                    && list.contains("1. Nf3 f6</p>")
                    && list.contains("width:4.0%")
                    && list.contains("Proposed by ana"),
                "{list}"
            );
            list.find("line-1").unwrap() < list.find("line-3").unwrap()
        };
        assert!(names("") && !names("solved") && !names("new"));
    }

    #[test]
    fn milestone_time() {
        assert_eq!(day(1_795_852_260), "28 Nov");
    }
}
