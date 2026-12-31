//! v1 `suggestions/` (`views.suggestions`, suggestions.html and
//! `name_vote_views.flags_context` / `hidden_context` / `routes_context`):
//! the approvers' moderation page of opening names.  The forms post to v1's
//! URLs (`suggestions/`, `suggestions/flags/`, `suggestions/hide/`,
//! `suggestions/line/`).

use super::{Page, html};
use crate::pages::shell::Meta;
use crate::read::{DescriptionItem, SuggestionItem, SuggestionsView};
use crate::time::md_hm;
use leptos::prelude::*;
use std::collections::HashMap;

fn csrf() -> impl IntoView {
    view! { <input type="hidden" name="csrfmiddlewaretoken" value=""/> }
}

fn review_text(o: &str) -> &'static str {
    match o {
        "kept" => "Kept: the name stays and the review is closed.",
        "restored" => "Restored: the catalogue name is shown again.",
        "removed" => "Removed: the community name is off the position.",
        "renamed" => "Renamed.",
        "hidden" => "Hidden: the position shows no name of its own now.",
        "moved" => "The name changed since it was flagged, so nothing was done.",
        "done" => "That review was already closed.",
        _ => "That action could not be applied.",
    }
}

fn hide_text(o: &str) -> &'static str {
    match o {
        "hidden" => "Hidden: the position shows no name of its own now.",
        "shown" => "Shown again.",
        "unnamed" => "That position has no name of its own to hide.",
        "not-hidden" => "That name is not hidden.",
        _ => "No position found there.",
    }
}

fn line_text(o: &str) -> &'static str {
    match o {
        "set" => "Saved: links to that name now take this line.",
        "cleared" => "Cleared: links to that name take their default line again.",
        "unchanged" => "That is already the line of that name.",
        "elsewhere" => "That line does not end on that position.",
        "unnamed" => "That line ends on a position with no name of its own.",
        "missing" => "That position has no line to clear.",
        _ => "That line could not be read as legal moves from the start position, without repeating a position.",
    }
}

fn status(outcome: Option<&String>, text: fn(&str) -> &'static str) -> Option<AnyView> {
    outcome.filter(|o| !o.is_empty()).map(|o| view! { <p class="campaign-status" role="status">{text(o)}</p> }.into_any())
}

fn position_link(s: &SuggestionItem) -> AnyView {
    let url = if s.url.is_empty() { format!("/atomicdb/explore/{}/", s.key) } else { s.url.clone() };
    let line = if s.line_san.is_empty() { &s.san } else { &s.line_san };
    view! { <a class="qline" href=url title=s.full.clone()>{line.clone()}</a> }.into_any()
}

fn pending_name(s: &SuggestionItem) -> AnyView {
    let drifted = (!s.drifted.is_empty()).then(|| view! { <br/><span class="dim">{format!("now reads '{}'", s.drifted)}</span> });
    let head = match s.kind.as_str() {
        "EDIT" => view! {
            <span class="dim">"EDIT:"</span>{format!(" '{}' \u{2192} ", s.previous_name)}<strong>{format!("'{}'", s.proposed_name)}</strong>{drifted}
        }
        .into_any(),
        "HIDE" => view! {
            <span class="dim">"HIDE NAME:"</span>" "<strong>{format!("'{}'", s.previous_name)}</strong>" \u{2192} no name"{drifted}
        }
        .into_any(),
        _ => view! { <span class="dim">"NEW:"</span>" "<strong>{s.proposed_name.clone()}</strong> }.into_any(),
    };
    head
}

fn resolved_name(s: &SuggestionItem) -> AnyView {
    let head = match s.kind.as_str() {
        "EDIT" => {
            let prev = if s.previous_name.is_empty() { "(no name)" } else { &s.previous_name };
            view! { <span class="dim">"EDIT:"</span>{format!(" '{prev}' \u{2192} '{}'", s.proposed_name)} }.into_any()
        }
        "DEL" if !s.previous_name.is_empty() => view! { <span class="dim">"REMOVE:"</span>{format!(" '{}'", s.previous_name)} }.into_any(),
        "DEL" => view! { <span class="dim">"SHOW NAME AGAIN"</span> }.into_any(),
        "HIDE" => {
            let comment = (!s.comment.is_empty()).then(|| view! { <div class="dim contrib-spec">{s.comment.clone()}</div> });
            view! { <span class="dim">"HIDE NAME:"</span>{format!(" '{}'", s.previous_name)}{comment} }.into_any()
        }
        _ => view! { <span class="dim">"NEW:"</span>{format!(" {}", s.proposed_name)} }.into_any(),
    };
    head
}

/// The descriptions of openings, waiting or shown: the name, the text with
/// its link, who sent it, and the buttons.
fn descriptions(rows: &[DescriptionItem], waiting: bool) -> impl IntoView + use<> {
    let rows = rows
        .iter()
        .map(|d| {
            let link = (!d.link.is_empty()).then(|| view! { <br/><a href=d.link.clone() rel="nofollow ugc noopener" target="_blank">{d.link.clone()}</a> });
            let replaces = (!d.replaces.is_empty()).then(|| view! { <br/><span class="dim">{format!("now: {}", d.replaces)}</span> });
            let who = if d.suggested_by.is_empty() { "anonymous" } else { &d.suggested_by };
            let from = if waiting { format!("{} \u{b7} {who} \u{b7} {}", md_hm(d.at), d.ip) } else { format!("{} \u{b7} {who}, approved by {}", md_hm(d.at), d.by) };
            let buttons = if waiting {
                view! {
                    <button class="reqbtn" name="action" value="approve">"Approve"</button>" "
                    <button class="reqbtn ghost" name="action" value="reject">"Reject"</button>
                }
                .into_any()
            } else {
                view! { <button class="reqbtn ghost" name="action" value="remove">"Remove"</button> }.into_any()
            };
            view! {
                <tr>
                    <td><a href=format!("/atomicdb/explore/{}/", d.key)>{if d.name.is_empty() { "(no name)".to_string() } else { d.name.clone() }}</a></td>
                    <td class="description-cell">{d.text.clone()}{link}{replaces}</td>
                    <td class="dim">{from}</td>
                    <td>
                        <form method="post" action="/atomicdb/suggestions/description/" class="suggest-actions">{csrf()}
                            <input type="hidden" name="description" value=d.id.to_string()/>
                            {buttons}
                        </form>
                    </td>
                </tr>
            }
        })
        .collect_view();
    view! {
        <div class="contrib-scroll"><table><tbody>
            <tr><th>"Opening"</th><th>"Description"</th><th>"From"</th><th></th></tr>
            {rows}
        </tbody></table></div>
    }
}

pub fn render(v: SuggestionsView, query: &HashMap<String, String>) -> Page {
    let review = status(query.get("review"), review_text);
    let hide = status(query.get("hide"), hide_text);
    let line = status(query.get("line"), line_text);
    let body = html(move || {
        let flags = if v.flags.is_empty() {
            view! { <p class="dim">"No name is under review."</p> }.into_any()
        } else {
            let rows = v
                .flags
                .iter()
                .map(|f| {
                    let mut spec = if f.community {
                        format!("community name \u{b7} named by {}", if f.named_by.is_empty() { "anonymous" } else { &f.named_by })
                    } else {
                        "catalogue name".to_string()
                    };
                    if !f.catalogue.is_empty() && f.catalogue != f.name {
                        spec.push_str(&format!(" \u{b7} catalogue: {}", f.catalogue));
                    }
                    let poll = if !f.poll_url.is_empty() {
                        view! { <a href=f.poll_url.clone() rel="noopener">"Discord poll"</a> }.into_any()
                    } else if !f.post_error.is_empty() {
                        view! { <span class="dim" title=f.post_error.clone()>{format!("not posted ({} tries)", f.post_attempts)}</span> }.into_any()
                    } else {
                        view! { <span class="dim">"waiting to be posted"</span> }.into_any()
                    };
                    let restore = f.can_restore.then(|| {
                        view! { " "<button class="reqbtn" name="action" value="restore" title=format!("Show '{}' again", f.catalogue)>"Restore catalogue name"</button> }
                    });
                    let remove = f.can_remove.then(|| view! { " "<button class="reqbtn" name="action" value="remove">"Remove"</button> });
                    let hide = f.can_hide.then(|| {
                        view! { " "<button class="reqbtn" name="action" value="hide" title="Show no name on this position, catalogue or community">"Hide name"</button> }
                    });
                    view! {
                        <tr>
                            <td><strong>{f.name.clone()}</strong>
                                <div class="dim contrib-spec">{spec}</div></td>
                            <td><a class="qline" href=f.url.clone() title=f.full.clone()>{f.san.clone()}</a></td>
                            <td class="n">{format!("\u{1f44d} {} / \u{1f44e} {}", f.up, f.down)}
                                <div class="dim contrib-spec">{format!("flagged {}", md_hm(f.flagged_at))}</div></td>
                            <td>{poll}</td>
                            <td>
                                <form method="post" action="/atomicdb/suggestions/flags/" class="review-actions">{csrf()}
                                    <input type="hidden" name="flag" value=f.id.to_string()/>
                                    <button class="reqbtn ghost" name="action" value="keep">"Keep"</button>
                                    {restore}{remove}{hide}
                                </form>
                                <form method="post" action="/atomicdb/suggestions/flags/" class="review-actions">{csrf()}
                                    <input type="hidden" name="flag" value=f.id.to_string()/>
                                    <input type="text" name="name" maxlength=v.name_max.to_string() placeholder="New name" aria-label=format!("New name for {}", f.name) required/>" "
                                    <button class="reqbtn" name="action" value="rename">"Rename"</button>
                                </form>
                            </td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <div class="contrib-scroll">
                    <table class="review-flags"><tbody>
                        <tr><th>"Name"</th><th>"Position"</th><th class="n">"Votes"</th><th>"Poll"</th><th></th></tr>
                        {rows}
                    </tbody></table>
                </div>
            }
            .into_any()
        };
        let hidden = (!v.hidden.is_empty()).then(|| {
            let rows = v
                .hidden
                .iter()
                .map(|h| {
                    let by = match h.at {
                        Some(at) => format!("{} \u{b7} {}", h.by, md_hm(at)),
                        None => h.by.clone(),
                    };
                    view! {
                        <tr>
                            <td><strong>{if h.name.is_empty() { "(no name)".to_string() } else { h.name.clone() }}</strong></td>
                            <td><a class="qline" href=format!("/atomicdb/explore/{}/", h.key) title=h.full.clone()>{h.san.clone()}</a></td>
                            <td class="dim">{by}</td>
                            <td>
                                <form method="post" action="/atomicdb/suggestions/hide/" class="review-actions">{csrf()}
                                    <input type="hidden" name="position" value=h.key.clone()/>
                                    <button class="reqbtn ghost" name="action" value="show">"Show again"</button>
                                </form>
                            </td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <div class="contrib-scroll"><table><tbody>
                    <tr><th>"Hidden name"</th><th>"Position"</th><th>"By"</th><th></th></tr>
                    {rows}
                </tbody></table></div>
            }
        });
        let routes = (!v.routes.is_empty()).then(|| {
            let rows = v
                .routes
                .iter()
                .map(|r| {
                    let by = match r.at {
                        Some(at) => format!("{} \u{b7} {}", r.by, md_hm(at)),
                        None => r.by.clone(),
                    };
                    view! {
                        <tr>
                            <td><strong>{if r.name.is_empty() { "(no name)".to_string() } else { r.name.clone() }}</strong></td>
                            <td><a class="qline" href=r.url.clone()>{r.line_san.clone()}</a></td>
                            <td class="dim">{by}</td>
                            <td>
                                <form method="post" action="/atomicdb/suggestions/line/" class="review-actions">{csrf()}
                                    <input type="hidden" name="position" value=r.key.clone()/>
                                    <button class="reqbtn ghost" name="action" value="clear">"Clear"</button>
                                </form>
                            </td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <div class="contrib-scroll"><table><tbody>
                    <tr><th>"Name"</th><th>"Line"</th><th>"By"</th><th></th></tr>
                    {rows}
                </tbody></table></div>
            }
        });
        let pending = if v.pending.is_empty() {
            view! { <p class="dim">"Nothing waiting for review."</p> }.into_any()
        } else {
            let rows = v
                .pending
                .iter()
                .map(|s| {
                    let from = if s.suggested_by.is_empty() {
                        view! { {format!("{} \u{b7} ", md_hm(s.created))}{s.ip.clone()} }.into_any()
                    } else {
                        view! { {format!("{} \u{b7} ", md_hm(s.created))}<strong>{s.suggested_by.clone()}</strong>{format!(" \u{b7} {}", s.ip)} }.into_any()
                    };
                    view! {
                        <tr>
                            <td>{pending_name(s)}</td>
                            <td>{position_link(s)}</td>
                            <td class="dim">{s.comment.clone()}</td>
                            <td class="dim">{from}</td>
                            <td>
                                <form method="post" action="/atomicdb/suggestions/" class="suggest-actions">{csrf()}
                                    <input type="hidden" name="suggestion" value=s.id.to_string()/>
                                    <button class="reqbtn" name="action" value="approve">"Approve"</button>" "
                                    <button class="reqbtn ghost" name="action" value="reject">"Reject"</button>
                                </form>
                            </td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <table><tbody>
                    <tr><th>"Proposed name"</th><th>"Position"</th><th>"Comment"</th><th>"From"</th><th></th></tr>
                    {rows}
                </tbody></table>
            }
            .into_any()
        };
        let history = if v.history.is_empty() {
            view! { <p class="dim">"Nothing resolved yet."</p> }.into_any()
        } else {
            let rows = v
                .history
                .iter()
                .map(|s| {
                    let state = if s.status == "APPROVED" {
                        view! { <span class="chip won"></span>"approved" }.into_any()
                    } else {
                        view! { <span class="chip lost"></span>"rejected" }.into_any()
                    };
                    let at = s.resolved_at.map(md_hm).unwrap_or_default();
                    view! {
                        <tr>
                            <td>{resolved_name(s)}</td>
                            <td>{position_link(s)}</td>
                            <td>{state}</td>
                            <td class="dim">{format!("{} \u{b7} {at}", s.resolved_by)}</td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <table><tbody>
                    <tr><th>"Name"</th><th>"Position"</th><th>"State"</th><th>"By"</th></tr>
                    {rows}
                </tbody></table>
            }
            .into_any()
        };
        view! {
            <h2 style="margin-top:0">"Opening name suggestions"</h2>
            <h2>"Pending "<span class="dim">{format!("({})", v.pending_total)}</span></h2>
            {pending}
            <p class="dim">"Visitors propose a name where a position has none ("<strong>"NEW"</strong>"), or a correction to the name a position already shows ("
                <strong>"EDIT"</strong>", written as "<em>"current \u{2192} proposed"</em>"), or ask for a position to have no name ("
                <strong>"HIDE NAME"</strong>", with their reason). Approving one publishes it on that position as a community name, or hides the name it shows. A NEW or an EDIT may carry a move order, shown as its position, and approving it makes that the line links to the name take. A NEW without one takes the moves its author came by."</p>
            <h2 id="descriptions">"Descriptions waiting "<span class="dim">{format!("({})", v.descriptions.len())}</span></h2>
            {if v.descriptions.is_empty() {
                view! { <p class="dim">"Nothing waiting for review."</p> }.into_any()
            } else {
                descriptions(&v.descriptions, true).into_any()
            }}
            <h2 id="review">"Names under review "<span class="dim">{format!("({})", v.flags_total)}</span></h2>
            <p class="dim">{format!("Names with at least {} votes on the ", v.flag_min_votes)}<a href="/atomicdb/roots/?sort=disputed#openings">"Openings page"</a>
                ", three quarters of them thumbs down, widest margin first. Each one is posted once as a poll in #opening-names. The votes and the poll only advise: each button below is an ordinary approval, recorded under your name."</p>
            {review}
            {flags}
            <h2 id="hidden">"Hidden names "<span class="dim">{format!("({})", v.hidden_total)}</span></h2>
            <p class="dim">"A hidden position shows no name of its own, catalogue or community, and the positions after it take the name of the one before it. A later approved name shows again."</p>
            {hide}
            <form method="post" action="/atomicdb/suggestions/hide/" class="review-actions">{csrf()}
                <input type="text" name="position" placeholder="Position key or explorer link" aria-label="Position key or explorer link" required/>" "
                <input type="text" name="comment" maxlength="280" placeholder="Reason (optional)" aria-label="Reason"/>" "
                <button class="reqbtn" name="action" value="hide">"Hide name"</button>
            </form>
            {hidden}
            <h2 id="lines">"Move orders "<span class="dim">{format!("({})", v.routes_total)}</span></h2>
            <p class="dim">"The line every link to a name opens the position by, instead of whatever order the tree reached it first. Without one, a catalogue name takes its catalogue line. Give the moves from the start position in SAN or UCI; the position can be left empty, and the line's last position is the one named. Every position along the line is added to the tree."</p>
            {line}
            <form method="post" action="/atomicdb/suggestions/line/" class="review-actions">{csrf()}
                <input type="text" name="position" placeholder="Position key or explorer link (optional)" aria-label="Position key or explorer link"/>" "
                <input type="text" name="line" maxlength="2000" placeholder="1. Nf3 f6 2. Nc3 c6 or g1f3,f7f6,..." aria-label="Move order" required/>" "
                <button class="reqbtn" name="action" value="set">"Set line"</button>
            </form>
            {routes}
            {(!v.described.is_empty()).then(|| view! {
                <h2>"Descriptions shown "<span class="dim">{format!("({})", v.described.len())}</span></h2>
                {descriptions(&v.described, false)}
            })}
            <h2>"Recently resolved"</h2>
            {history}
        }
    });
    Page { meta: Meta { title: "AtomicDB opening name suggestions".into(), ..Default::default() }, main_class: "", body, scripts: vec![] }
}
