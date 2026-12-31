//! The pages: each renders its `<main>` with Leptos (escaping included) and
//! hands it to [`shell::document`].
//!
//! Rendering happens once per (URL, graph epoch) in the page cache
//! (`server.rs`); a page is a pure function of what `SiteRead` returns, so
//! two renders at the same epoch are byte-identical and share one `ETag`.

pub mod account_queue;
pub mod app;
pub mod backlog;
pub mod clubs;
pub mod contributor;
pub mod contributors;
pub mod docs;
pub mod endgames;
pub mod explore;
pub mod feeds;
mod first_moves;
pub mod fun;
pub mod home;
mod line_row;
pub mod lite;
pub mod map;
pub mod milestones;
pub mod notes;
pub mod proof_walk;
pub mod queue;
pub mod root_chart;
pub mod roots;
pub mod settings;
pub mod shell;
pub mod suggestions;
pub mod viewer;
pub mod whats_new;
pub mod workers;

use leptos::prelude::*;
use shell::{Assets, Meta, Rendered};

/// A rendered page before the shell: its head data, `<main>` class and HTML,
/// and the v2 scripts it needs (served from `/static/atomicdb/v2/`).
pub struct Page {
    pub meta: Meta,
    pub main_class: &'static str,
    pub body: String,
    pub scripts: Vec<&'static str>,
}

/// Django `json_script`: JSON safe inside `<script>` (`<`, `>`, `&` escaped).
pub fn json_script(json: &str) -> String {
    json.replace('<', "\\u003C").replace('>', "\\u003E").replace('&', "\\u0026")
}

/// Wrap a page in the document.
pub fn finish(mut page: Page, assets: &Assets) -> Rendered {
    let v = assets.v();
    for s in &page.scripts {
        let path = if s.starts_with('/') { s.to_string() } else { format!("/static/atomicdb/v2/{s}") };
        page.meta.extra_scripts.push_str(&format!("<script src=\"{path}{v}\" defer></script>\n"));
    }
    shell::document(&page.meta, assets, page.main_class, &page.body)
}

/// The "?" beside a heading: what the page used to say in a paragraph
/// (seaside_cliff, 27-Dec-2026).  A `<details>`, so it works by touch, by
/// keyboard and without JavaScript; shell.rs closes it on Escape or a click
/// elsewhere.
pub fn help(label: &'static str, text: impl IntoView + 'static) -> impl IntoView {
    view! {
        <details class="help" name="help">
            <summary aria-label=label title=label><span class="help-mark">"?"</span></summary>
            <div>{text}</div>
        </details>
    }
}

/// Render a view to HTML inside a reactive owner (what Leptos's SSR expects).
pub fn html<V: IntoView>(f: impl FnOnce() -> V) -> String {
    let owner = Owner::new();
    owner.with(|| f().to_html())
}

/// v1 `missing.html`: the 404 page.
/// The header search when several accounts match (Eclipsia, 18-Dec-2026).
pub fn user_matches(names: Vec<String>) -> Page {
    Page {
        meta: Meta { title: "Find a user \u{b7} AtomicDB".into(), ..Default::default() },
        main_class: "",
        body: html(move || {
            let links = names
                .into_iter()
                .map(|n| {
                    let href = format!("/atomicdb/user/{}/", crate::format::query_value(&n));
                    view! { <li><a href=href>{n}</a></li> }
                })
                .collect_view();
            view! { <h1>"Find a user"</h1><p class="dim">"Several accounts match that name:"</p><ul>{links}</ul> }
        }),
        scripts: vec![],
    }
}

pub fn missing(note: Option<&str>) -> Page {
    let note = note.unwrap_or("Position not in the tree (yet).").to_string();
    Page {
        meta: Meta { title: "AtomicDB".into(), ..Default::default() },
        main_class: "",
        body: html(move || view! { <p class="dim">{note}" "<a href="/atomicdb/">"Back to the home page"</a></p> }),
        scripts: vec![],
    }
}
