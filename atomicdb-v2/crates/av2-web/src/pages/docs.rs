//! v1 `docs/` and `docs/<slug>/`: the site guide.  The bodies are v1's
//! templates copied as HTML (`docs/extract.py`), with the four constants they
//! print filled in here; the layout (side nav, pager) is v1's `_layout.html`.

use super::Page;
use crate::pages::explore::InBrowser;
use crate::pages::shell::{Meta, esc};

/// v1 `views.DOCS_PAGES`.
pub const PAGES: [(&str, &str); 8] = [
    ("method", "Method"),
    ("rows", "Position rows"),
    ("backing", "Backed values"),
    ("repetition", "Repetition"),
    ("queue", "The queue"),
    ("contributing", "Contributing"),
    ("api", "API"),
    ("reading", "The position page"),
];

/// Constants the docs print (v1 `ingest.SUBTREE_TASK_CAP`,
/// `views.MULTI_REQUEST_CAP`, `views.CHILDREN_REQUEST_CAP`,
/// `views.REQUEST_QUEUE_MAX`).
pub const SUBTREE_CAP: u32 = 78;
pub const MULTI_REQUEST_CAP: u32 = 64;
/// `av2_server::api::site::LINE_REPLIES_MAX`.
pub const LINE_REPLIES_MAX: u32 = 512;
pub const CHILDREN_CAP: u32 = 64;
pub const QUEUE_CAP: &str = "10000";
/// `av2_queue::consts::TRUSTED_REQUEST_QUEUE_MAX`: the cap of a trusted account.
pub const TRUSTED_QUEUE_CAP: &str = "50000";

fn body(slug: &str, plain: bool) -> Option<&'static str> {
    Some(match slug {
        "backing" if plain => include_str!("docs/backing_plain.html"),
        "repetition" if plain => include_str!("docs/repetition_plain.html"),
        "" => include_str!("docs/overview.html"),
        "method" => include_str!("docs/method.html"),
        "rows" => include_str!("docs/rows.html"),
        "backing" => include_str!("docs/backing.html"),
        "repetition" => include_str!("docs/repetition.html"),
        "queue" => include_str!("docs/queue.html"),
        "contributing" => include_str!("docs/contributing.html"),
        "api" => include_str!("docs/api.html"),
        "reading" => include_str!("docs/reading.html"),
        _ => return None,
    })
}

/// The page without the parts about the rule that is not in use: lines between
/// `<!--stored-->` and `<!--/stored-->` go with the evals of the database,
/// lines between `<!--plain-->` and `<!--/plain-->` with the plain minimax.
/// Those between `<!--browser-->` and `<!--/browser-->` stand only where the
/// site has the engine's browser build.
fn keep_rule(doc: &str, plain: bool, browser: bool) -> String {
    let (mut out, mut show) = (String::with_capacity(doc.len()), true);
    for line in doc.split_inclusive('\n') {
        match line.trim() {
            "<!--stored-->" => show = !plain,
            "<!--plain-->" => show = plain,
            "<!--browser-->" => show = browser,
            "<!--/stored-->" | "<!--/plain-->" | "<!--/browser-->" => show = true,
            _ if show => out.push_str(line),
            _ => {}
        }
    }
    out
}

/// The line on the first search of a position, where it is a small one
/// (`AV2_SMALL_FIRST`: the numbers of pieces it is for).
fn small_first_line(men: Option<(u32, u32)>) -> String {
    match men {
        None => String::new(),
        Some((_, hi)) if hi >= 32 => "<li>The first search of a position is a quick one, of 8M nodes.</li>\n".into(),
        Some((_, hi)) => format!(
            "<li>The first search of a position with {hi} pieces or fewer is a quick one, of 8M nodes. On other positions that nobody searched yet, 8M is one of the depths you can pick.</li>\n"
        ),
    }
}

/// The docs page `slug` (`""` for the overview), or `None`.  `plain`: the
/// site shows the evals of the plain minimax, so the guide explains those.
/// `small_first`: the numbers of pieces whose first search is a small one.
/// `engine`: the build that the worker in the browser runs.
pub fn render(slug: &str, static_v: &str, plain: bool, small_first: Option<(u32, u32)>, engine: Option<&InBrowser>) -> Option<Page> {
    let raw = body(slug, plain)?;
    let (first, rest) = raw.split_once('\n').unwrap_or(("", raw));
    let title = first.trim().trim_start_matches("<!-- title:").trim_end_matches("-->").trim().to_string();
    let doc = keep_rule(rest, plain, engine.is_some())
        .replace("__ENGINE_BASE__", &engine.map_or(String::new(), |e| esc(&e.base)))
        .replace("__ENGINE_MB__", &engine.map_or(String::new(), |e| e.megabytes.to_string()))
        .replace("__SMALL_FIRST__\n", &small_first_line(small_first))
        .replace("__SMALL_SIZE__", if small_first.is_some() { "8M, " } else { "" })
        .replace("__SUBTREE_CAP__", &SUBTREE_CAP.to_string())
        .replace("__MULTI_REQUEST_CAP__", &MULTI_REQUEST_CAP.to_string())
        .replace("__LINE_REPLIES_MAX__", &LINE_REPLIES_MAX.to_string())
        .replace("__CHILDREN_CAP__", &CHILDREN_CAP.to_string())
        .replace("__TRUSTED_QUEUE_CAP__", TRUSTED_QUEUE_CAP)
        .replace("__QUEUE_CAP__", QUEUE_CAP)
        .replace("__V__", static_v);
    let current = PAGES.iter().position(|(s, _)| *s == slug);
    let mut nav = String::from("<div class=\"docs-layout\">\n  <nav class=\"docs-nav\" aria-label=\"Documentation\">\n");
    nav.push_str(&format!(
        "    <a href=\"/atomicdb/docs/\"{}>Overview</a>\n",
        if current.is_none() { " aria-current=\"page\"" } else { "" }
    ));
    for (i, (s, t)) in PAGES.iter().enumerate() {
        let cur = if current == Some(i) { " aria-current=\"page\"" } else { "" };
        nav.push_str(&format!("    <a href=\"/atomicdb/docs/{s}/\"{cur}>{}</a>\n", esc(t)));
    }
    nav.push_str("  </nav>\n  <article class=\"docs-body\">\n");
    nav.push_str(&doc);
    if let Some(i) = current {
        nav.push_str("\n    <p class=\"docs-pager\">\n      ");
        match i.checked_sub(1).map(|p| PAGES[p]) {
            Some((s, t)) => nav.push_str(&format!("<a href=\"/atomicdb/docs/{s}/\">&larr; {}</a>", esc(t))),
            None => nav.push_str("<a href=\"/atomicdb/docs/\">&larr; Overview</a>"),
        }
        if let Some((s, t)) = PAGES.get(i + 1) {
            nav.push_str(&format!("\n      <a href=\"/atomicdb/docs/{s}/\">{} &rarr;</a>", esc(t)));
        }
        nav.push_str("\n    </p>");
    }
    nav.push_str("\n  </article>\n</div>");
    let mut meta = Meta { title, ..Default::default() };
    if slug.is_empty() {
        // v1: an old link such as /atomicdb/docs/#queue goes on to the page
        // that section became.
        let slugs = PAGES.iter().map(|(s, _)| format!("\"{s}\"")).collect::<Vec<_>>().join(", ");
        meta.extra_head = format!(
            "<script>\n(function () {{\n  var pages = [{slugs}];\n  var hash = window.location.hash.slice(1);\n  if (hash && pages.indexOf(hash) !== -1) {{\n    window.location.replace(\"/atomicdb/docs/\" + hash + \"/\");\n  }}\n}}());\n</script>\n"
        );
    }
    let scripts = if slug == "contributing" && engine.is_some() { vec!["search-here.js", "browser-worker.js"] } else { vec![] };
    Some(Page { meta, main_class: "", body: nav, scripts })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_renders_without_placeholders() {
        let web = InBrowser { base: "/atomicdb/engines/engine-web/1/".into(), megabytes: 98 };
        for slug in std::iter::once("").chain(PAGES.iter().map(|(s, _)| *s)) {
            for plain in [false, true] {
                let p = render(slug, "?v=x", plain, plain.then_some((2, 12)), plain.then_some(&web)).unwrap();
                assert_eq!(p.scripts.contains(&"browser-worker.js"), plain && slug == "contributing", "{slug}");
                assert_eq!(
                    p.body.contains("data-engine=\"/atomicdb/engines/engine-web/1/\" data-emb=\"98\""),
                    plain && slug == "contributing"
                );
                assert!(!p.body.contains("__"), "{slug}: placeholder left");
                assert!(!p.meta.title.is_empty());
                assert!(!p.body.contains("<!--"), "{slug}: a mark left");
                for tag in ["ul", "table", "details", "p"] {
                    let (open, close) = (p.body.matches(&format!("<{tag}")).count(), p.body.matches(&format!("</{tag}>")).count());
                    assert!(open >= close && (tag == "p" || open == close), "{slug} {plain}: {tag} {open} {close}");
                }
            }
        }
        assert!(render("nope", "", false, None, None).is_none());
        // Each rule explains its own marks only.
        let has = |slug: &str, plain: bool, text: &str| render(slug, "", plain, None, None).unwrap().body.contains(text);
        for (slug, stored, plain) in [
            ("reading", "Muted, italic numbers (floors)", "It counts like any other eval"),
            ("api", "should skip those rows", "always <code>false</code>"),
        ] {
            assert!(has(slug, false, stored) && !has(slug, true, stored), "{slug}");
            assert!(has(slug, true, plain) && !has(slug, false, plain), "{slug}");
        }
        // The explorer's "Why?" goes to this section in both.
        for plain in [false, true] {
            assert!(render("backing", "", plain, None, None).unwrap().body.contains("id=\"held\""));
        }
        assert!(render("queue", "?v=x", false, None, None).unwrap().body.contains("queue-page.webp?v=x"));
    }

    #[test]
    fn a_small_first_search_is_said() {
        let has = |slug: &str, men, text: &str| render(slug, "", false, men, None).unwrap().body.contains(text);
        for slug in ["queue", "method"] {
            assert!(!has(slug, None, "quick one"), "{slug}");
            assert!(has(slug, Some((2, 12)), "with 12 pieces or fewer is a quick one, of 8M nodes. On other"), "{slug}");
            assert!(has(slug, Some((2, 32)), "The first search of a position is a quick one, of 8M nodes"), "{slug}");
        }
        assert!(has("reading", None, "(requests are\n64M, 128M") && has("reading", Some((2, 32)), "(requests are\n8M, 64M, 128M"));
    }
}
