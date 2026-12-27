//! Three list pages: v1 `notifications/` (an account's analyses, login
//! required), `milestones/` (the event feed) and `campaigns/` (every
//! proposed campaign).  Their POSTs (mark all read, vote) stay on Django.

use super::{Page, html};
use crate::format::{human, proof_number};
use crate::pages::shell::Meta;
use crate::read::*;
use crate::time::civil;
use leptos::prelude::*;

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Django `date:"M d H:i"`.
pub(super) fn md_hm(ts: i64) -> String {
    let (_, m, d, hh, mm, _) = civil(ts);
    format!("{} {d:02} {hh:02}:{mm:02}", MONTHS[(m - 1) as usize])
}

pub fn notifications(n: Notices) -> Page {
    let body = html(move || {
        let list = if n.rows.is_empty() {
            view! { <p class="dim">"Nothing yet. Open a position in the explorer and ask for an analysis: when a worker serves it, it shows up here."</p> }.into_any()
        } else {
            let rows = n
                .rows
                .iter()
                .map(|r| {
                    let play = if r.play.is_empty() { String::new() } else { format!("?play={}", crate::format::query_value(&r.play)) };
                    view! {
                        <li class=if r.seen { "notif-row" } else { "notif-row unseen" }>
                            <a class="notif-link" href=format!("/atomicdb/explore/{}/{play}", r.key) title=r.full.clone()>"Your analysis of "<b>{r.san.clone()}</b>" is ready"</a>" "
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
            <h2 style="margin-top:0">"Analyses you asked for"</h2>
            <p class="dim notif-lede">"Every analysis you request lands here once a worker has served it. Visiting a position marks its notice as read. If you run workers of your own, they take your requests first. "
                <a href="/atomicdb/notifications/settings/">"Notification settings"</a></p>
            {list}
        }
    });
    Page {
        meta: Meta { title: "Analyses you asked for \u{b7} AtomicDB".into(), ..Default::default() },
        main_class: "",
        body,
        scripts: vec![],
    }
}

/// `proofs/` and `proofs/<user>/`: the uploaded proofs (seaside_cliff,
/// 23-Dec-2026), newest first.
pub fn proofs(rows: Vec<ProofUpload>, user: Option<&str>) -> Page {
    let user = user.map(str::to_string);
    let title = match &user {
        Some(u) => format!("Proofs from {u}"),
        None => "Uploaded proofs".to_string(),
    };
    let heading = title.clone();
    let body = html(move || {
        let list = if rows.is_empty() {
            view! { <p class="dim">"No proofs yet."</p> }.into_any()
        } else {
            let one = user.is_some();
            let items = rows
                .iter()
                .map(|p| {
                    let who = (!one).then(|| {
                        let name = if p.user.is_empty() {
                            view! { <span class="dim">"a private account"</span> }.into_any()
                        } else {
                            view! { <a href=format!("/atomicdb/proofs/{}/", crate::format::query_value(&p.user))>{p.user.clone()}</a> }
                                .into_any()
                        };
                        view! { <td>{name}</td> }
                    });
                    let position = match &p.key {
                        Some(k) => {
                            view! { <a class="qline" href=format!("/atomicdb/explore/{k}/") title=p.full.clone()>{p.san.clone()}</a> }
                                .into_any()
                        }
                        None => view! { <span class="dim">"not in the tree"</span> }.into_any(),
                    };
                    let file = p.key.as_ref().filter(|_| p.accepted).map(|k| {
                        view! { " "<a href=format!("/atomicdb/api/proof?key={k}") download="" title="The proof file of this position (.pvr)">"Download"</a> }
                    });
                    let (css, word) = if p.accepted { ("won", "accepted") } else { ("lost", "rejected") };
                    view! {
                        <tr>
                            <td>{md_hm(p.ts)}</td>
                            {who}
                            <td>{position}</td>
                            <td><span class=format!("chip {css}")></span>{word}<div class="dim contrib-spec">{p.text.clone()}{file}</div></td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <div class="contrib-scroll">
                    <table class="contrib-names"><tbody>
                        <tr><th>"Time (UTC)"</th>{(!one).then(|| view! { <th>"Sent by"</th> })}<th>"Position"</th><th>"Result"</th></tr>
                        {items}
                    </tbody></table>
                </div>
            }
            .into_any()
        };
        let all = user.is_some().then(|| view! { " "<a href="/atomicdb/proofs/">"Proofs from everybody"</a> });
        view! {
            <h2 style="margin-top:0">{heading}</h2>
            <p class="dim">"The latest proof files that people uploaded, and what the server's check said. "
                <a href="/atomicdb/docs/method/#upload-proof">"How to upload a proof"</a>{all}</p>
            {list}
        }
    });
    Page { meta: Meta { title: format!("{title} \u{b7} AtomicDB"), ..Default::default() }, main_class: "", body, scripts: vec![] }
}

/// How many campaigns the home page shows (v1 `home_limit`).
pub const HOME_LIMIT: usize = 6;

fn reach_view(r: &Reach) -> impl IntoView + use<> {
    let spans: Vec<String> = if r.capped {
        vec![
            format!("{}+ positions", human(r.total)),
            format!("{}+ explored", human(r.explored)),
            format!("{}+ solved", human(r.resolved)),
            format!("{:.1}% of the positions counted solved", r.solved_pct),
        ]
    } else {
        vec![
            format!("{} of {} positions explored", human(r.explored), human(r.total)),
            format!("{} solved", human(r.resolved)),
            format!("{:.1}% of the line solved", r.solved_pct),
        ]
    };
    let mut spans = spans;
    if let Some(a) = &r.measured_ago {
        spans.push(format!("measured {a} ago"));
    }
    let n = spans.len();
    let items = spans.into_iter().enumerate().map(|(i, s)| view! { <span>{s}</span>{(i + 1 < n).then_some(" ")} }).collect_view();
    view! { <div class="campaign-stats dim">{items}</div> }
}

fn proof_view(p: &CampaignProof) -> impl IntoView + use<> {
    let inner = if p.proven {
        view! { <span>"Proven win for White"</span> }.into_any()
    } else if p.refuted {
        view! { <span>"Shown White cannot win"</span> }.into_any()
    } else {
        view! {
            <span title="The fewest unsolved positions whose solving would prove a White win, along the cheapest lines">{format!("{} positions to prove a White win", proof_number(p.pn))}</span>" "
            <span title="The fewest unsolved positions whose solving would show White cannot win">{format!("{} to show it is not", proof_number(p.dn))}</span>
        }
        .into_any()
    };
    view! { <div class="campaign-stats dim campaign-proof">{inner}</div> }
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
    campaigns_as(rows, (vec![], None), status, false)
}

/// The campaigns page; `owner` (the visitor's `is_staff`, v1
/// `campaign_owner`) adds the Activate and Pause buttons.
pub fn campaigns_as(
    rows: Vec<CampaignRow>,
    (running, trending): (Vec<CampaignCard>, Option<(CampaignRow, u64)>),
    status: Option<&str>,
    owner: bool,
) -> Page {
    let message = status.and_then(campaign_message);
    let body = html(move || {
        let cards = running
            .iter()
            .map(|c| {
                let pct = format!("{:.1}", c.solved_pct);
                view! {
                    <section class="campaign-card">
                        <div class="campaign-head">
                            <h2 class="campaign-title"><a href=format!("/atomicdb/explore/{}/", c.root_key)>{c.title.clone()}</a></h2>
                            <span class="campaign-tag running" title="The automatic queue works on this campaign">"Running"</span>
                        </div>
                        {(!c.line_shown.is_empty()).then(|| view! { <div class="campaign-line dim">{c.line_shown.clone()}</div> })}
                        <div class="campaign-share"><strong>{format!("{pct}%")}</strong><span class="dim">"solved"</span></div>
                        <div class="campaign-bar" role="progressbar" aria-valuemin="0" aria-valuemax="100" aria-valuenow=pct.clone() aria-label="Share of this campaign already solved">
                            <span style=format!("width:{pct}%")></span>
                        </div>
                        <div class="campaign-foot dim">
                            <span>{format!("{} of {} positions explored", human(c.explored), human(c.total))}</span>
                            <span>{format!("{} vote{} \u{b7} by {}", c.votes, if c.votes == 1 { "" } else { "s" }, c.proposed_by)}</span>
                        </div>
                        {owner.then(|| view! {
                            <div class="campaign-actions">
                                {owner_button(c.id, "pause", "Pause", true)}
                                {owner_button(c.id, "done", "Close", true)}
                            </div>
                        })}
                    </section>
                }
            })
            .collect_view();
        let trending_card = trending.as_ref().map(|(c, week)| {
            view! {
                <section class="campaign-card">
                    <div class="campaign-head">
                        <h2 class="campaign-title"><a href=format!("/atomicdb/explore/{}/", c.root_key)>{c.title.clone()}</a></h2>
                        <span class="campaign-tag" title="The proposal with the most votes in the last seven days">{format!("\u{2191} {week} votes this week")}</span>
                    </div>
                    {(!c.line_shown.is_empty()).then(|| view! { <div class="campaign-line dim">{c.line_shown.clone()}</div> })}
                    <div class="campaign-foot dim">
                        <span>{format!("{} vote{} \u{b7} by {}", c.votes, if c.votes == 1 { "" } else { "s" }, c.proposed_by)}</span>
                        <form method="post" action=format!("/atomicdb/campaign/{}/vote/", c.id)>
                            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                            <input type="hidden" name="back" value="campaigns"/>
                            <button class="reqbtn">"Vote"</button>
                        </form>
                    </div>
                </section>
            }
        });
        let cards =
            (!running.is_empty() || trending_card.is_some()).then(|| view! { <div class="campaign-cards">{cards}{trending_card}</div> });
        let list = if rows.is_empty() {
            view! { <p class="dim">"No campaigns proposed yet. Open a line in the explorer and put it up from there."</p> }.into_any()
        } else {
            let items = rows
                .iter()
                .map(|c| {
                    view! {
                        <li class="campaign-row">
                            <div class="campaign-row-line">
                                <a class="qline" href=format!("/atomicdb/explore/{}/", c.root_key)>{c.title.clone()}</a>
                                {(!c.line_shown.is_empty()).then(|| view! { <div class="campaign-row-san dim">{c.line_shown.clone()}</div> })}
                                {c.reach.as_ref().map(reach_view)}
                                {c.proof.as_ref().map(proof_view)}
                            </div>
                            <div class="campaign-row-votes dim">{format!("proposed by {} \u{b7} {} vote{}", c.proposed_by, c.votes, if c.votes == 1 { "" } else { "s" })}</div>
                            <div class="campaign-actions">
                                <form method="post" action=format!("/atomicdb/campaign/{}/vote/", c.id)>
                                    <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                                    <input type="hidden" name="back" value="campaigns"/>
                                    <button class="reqbtn">"Vote"</button>
                                </form>
                                {owner.then(|| view! {
                                    {owner_button(c.id, "activate", "Activate", false)}
                                    {owner_button(c.id, "pause", "Pause", true)}
                                })}
                            </div>
                        </li>
                    }
                })
                .collect_view();
            view! { <ul class="campaign-list">{items}</ul> }.into_any()
        };
        view! {
            <h2 class="page-title" id="campaigns">"Campaigns"</h2>
            <p class="dim campaign-lede">"The automatic queue works on the most voted open line."</p>
            {message.map(|m| view! { <p class="campaign-status">{m}</p> })}
            {cards}
            <h3>"Proposed"</h3>
            {list}
        }
    });
    Page { meta: Meta { title: "Campaigns \u{b7} AtomicDB".into(), ..Default::default() }, main_class: "", body, scripts: vec![] }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn milestone_time() {
        assert_eq!(md_hm(1_795_852_260), "Nov 28 07:51");
    }
}
