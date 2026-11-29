//! v1 `clubs/` and `clubs/<slug>/` (`contributors.present_clubs`,
//! clubs.html): the node clubs, and the members of one.

use super::{Page, html};
use crate::format::{human, query_value};
use crate::pages::shell::Meta;
use crate::read::ClubView;
use leptos::prelude::*;

fn s(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// `None` when `slug` names no club (the caller answers 404 with
/// "There is no club with that name.").
pub fn render(clubs: Vec<ClubView>, slug: Option<&str>) -> Option<Page> {
    let current = match slug {
        Some(sl) => Some(clubs.iter().position(|c| c.slug == sl)?),
        None => None,
    };
    let title = match current {
        Some(i) => format!("{} \u{b7} AtomicDB", clubs[i].label),
        None => "Node clubs \u{b7} AtomicDB".into(),
    };
    let body = html(move || {
        let club = current.map(|i| &clubs[i]);
        let heading = club.map(|c| c.label.clone()).unwrap_or_else(|| "Node clubs".into());
        let intro = match club {
            Some(c) => format!(
                "Accounts whose highest club is the {}: their workers have searched at least {} engine nodes, all time.",
                c.label,
                c.label.split(' ').next().unwrap_or("")
            ),
            None => "Each account sits in the highest club it has reached: 1B, 10B, 100B, 1T, 10T or 100T engine nodes, all time.".into(),
        };
        let picker = clubs
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let on = current == Some(i);
                let n = c.members.len();
                view! {
                    <a class=if on { "contrib-badge club-pick current" } else { "contrib-badge club-pick" }
                        href=format!("/atomicdb/clubs/{}/", c.slug) aria-current=on.then_some("page")
                        title=format!("{n} account{} whose highest club is this one", s(n))>{c.label.clone()}" "<span class="club-count">{n}</span></a>
                }
            })
            .collect_view();
        let content = match club {
            None => view! { <p class="dim">"Pick a club to see who is in it."</p> }.into_any(),
            Some(c) if c.members.is_empty() => view! { <p class="dim">{format!("Nobody has reached the {} yet.", c.label)}</p> }.into_any(),
            Some(c) => {
                let rows = c
                    .members
                    .iter()
                    .map(|(nodes, tasks, name)| {
                        // A place is shared on ties (v1 `ladder.index(nodes) + 1`).
                        let rank = c.members.iter().position(|m| m.0 == *nodes).unwrap_or(0) + 1;
                        let medal = match rank {
                            1 => "lb-medal first",
                            2 => "lb-medal second",
                            3 => "lb-medal third",
                            _ => "lb-medal ",
                        };
                        view! {
                            <tr>
                                <td class="lb-place"><span class=medal>{rank}</span></td>
                                <td><a class="lb-name" href=format!("/atomicdb/user/{}/", query_value(name))>{name.clone()}</a></td>
                                <td class="n">{human(*nodes)}</td>
                                <td class="n">{human(*tasks)}</td>
                            </tr>
                        }
                    })
                    .collect_view();
                let n = c.members.len();
                view! {
                    <div class="contrib-scroll">
                        <table class="lb-table club-table"><tbody>
                            <tr><th class="lb-place"><span class="visually-hidden">"Place"</span><span aria-hidden="true">"#"</span></th>
                                <th>"Contributor"</th><th class="n">"Nodes"</th><th class="n">"Analyses"</th></tr>
                            {rows}
                        </tbody></table>
                    </div>
                    <p class="dim lb-foot">{format!("{n} account{} in the {}.", s(n), c.label)}</p>
                }
                .into_any()
            }
        };
        view! {
            <h2 id="clubs" style="margin-top:0">{heading}" "<a href="/atomicdb/contributors/" style="font-size:.8rem;font-weight:400" title="Every account, ranked by engine nodes">"contributors"</a></h2>
            <p class="dim club-intro">{intro}</p>
            <nav class="club-picker" aria-label="Node clubs">{picker}</nav>
            {content}
        }
    });
    Some(Page { meta: Meta { title, suggestions_link: true, ..Default::default() }, main_class: "", body, scripts: vec![] })
}
