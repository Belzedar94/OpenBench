//! `new/`: what changed, one line per change with a small picture and the
//! date (Max, 29-Dec-2026), so that nobody has to scroll Discord.  Every
//! release adds its lines at the top of [`CHANGES`]; the pictures are in
//! `static/atomicdb/new/`, 320 by 180.

use super::{Page, html};
use crate::pages::shell::Meta;
use leptos::prelude::*;

/// One change: a day, a line, the page to see it on and its picture.
struct Change {
    /// `2026-12-29`.
    day: &'static str,
    text: &'static str,
    /// Nothing to open: `""`.
    href: &'static str,
    /// The name of the picture, without `.webp`.
    picture: &'static str,
}

const fn change(day: &'static str, picture: &'static str, href: &'static str, text: &'static str) -> Change {
    Change { day, text, href, picture }
}

const START: &str = crate::pages::shell::START_EXPLORE_URL;
const NF3: &str = "/atomicdb/explore/05d0959198faa0410b36326cccb84d3b1f4ccbaf9824f9d5088bda723e97cf61/?play=g1f3";

/// Newest first.
const CHANGES: [Change; 50] = [
    change("2027-01-02", "big-button", NF3, "The orange button searches all the new moves in one click. It says how many, and how deep."),
    change(
        "2027-01-02",
        "phone-find",
        "/atomicdb/app/",
        "In the phone app, tap the name at the top to find an opening, or to paste a FEN or a PGN.",
    ),
    change(
        "2027-01-02",
        "queue-share",
        "/atomicdb/queue/",
        "The queue page shows how much of the fleet each person gets, and how long their oldest request waits.",
    ),
    change(
        "2027-01-02",
        "how-solved",
        "/atomicdb/docs/reading/#col-how",
        "A new column says how a move was solved: a search, a proof, the tables. Turn it on in Settings.",
    ),
    change(
        "2027-01-02",
        "open-proof",
        "/atomicdb/proofs/",
        "\"Open the proof\" shows the mate of every move the proof has, also of moves that are not in the tree.",
    ),
    change(
        "2027-01-02",
        "queue-turns",
        "/atomicdb/docs/queue/#settings",
        "Share your workers with \"house\": they take the main lines after your requests, before those of others.",
    ),
    change(
        "2027-01-01",
        "net",
        "",
        "With 12 pieces or fewer, a first search is now 8M nodes. If you run a worker, you can pick 8M anywhere.",
    ),
    change(
        "2027-01-01",
        "queue-top",
        "/atomicdb/queue/",
        "New list on the queue page: moves of the main lines that the new net has not seen. Adopt some, or subscribe.",
    ),
    change(
        "2027-01-01",
        "first-moves",
        "",
        "New in Settings: \"Search all new moves\" asks for every new move of each position that you play to.",
    ),
    change(
        "2026-12-31",
        "evals",
        "/atomicdb/docs/backing/#old-net",
        "As you voted, evals of the old net now count divided by 1.2, so old and new searches compare fairly.",
    ),
    change(
        "2026-12-31",
        "here",
        START,
        "Your own browser can search a position or look for a proof: \"On this computer\", under the board.",
    ),
    change(
        "2026-12-30",
        "browser-worker",
        "/atomicdb/docs/contributing/",
        "You can run a worker in your browser: one click, and nothing to install.",
    ),
    change(
        "2026-12-30",
        "notes",
        "/atomicdb/endgames/",
        "You can say who wins an ending, and why. The notes climb the tree next to the evals and do not change them.",
    ),
    change(
        "2026-12-30",
        "new-position",
        START,
        "The position page has a new look, with the best line on top. The old colours are in Settings: \"Classic\".",
    ),
    change(
        "2026-12-30",
        "first-moves",
        "/atomicdb/roots/",
        "The openings page starts with the 20 first moves: their evals today and in the last 30 days.",
    ),
    change(
        "2026-12-30",
        "contributors",
        "/atomicdb/contributors/",
        "The contributors page counts the positions that your searches solved, and shows the longest mate.",
    ),
    change(
        "2026-12-30",
        "queue-top",
        "/atomicdb/queue/",
        "The queue page says when your requests will be done, and who the workers searched for.",
    ),
    change(
        "2026-12-30",
        "top-bar",
        "/atomicdb/",
        "The top bar is tidier: everything to look at is in Browse, and \"Run a worker\" has its own place.",
    ),
    change(
        "2026-12-30",
        "upload",
        "/atomicdb/docs/method/#upload-proof",
        "You can upload proofs from provari 0.10, with up to 50 million positions.",
    ),
    change("2026-12-30", "plus-mate", NF3, "+M5: White wins in 5 moves. \u{2212}M5: Black wins in 5. It is the same on every page."),
    change("2026-12-30", "bars-best", START, "The bars compare every move with the best one. A move 3 pawns behind it has half a bar."),
    change("2026-12-30", "home-list", "/atomicdb/", "The moves on the home page stand in rows, and the page does not jump when they open."),
    change(
        "2026-12-30",
        "queue-turns",
        "/atomicdb/docs/queue/#order",
        "Searches on your own workers no longer take your turns on the workers of others.",
    ),
    change(
        "2026-12-29",
        "sweep-bell",
        "/atomicdb/docs/queue/#line-sweep",
        "The bell tells you when a sweep ends, and how many positions it solved.",
    ),
    change("2026-12-29", "endgames", "/atomicdb/endgames/", "Thousands of pawn endings were solved with tables, without a search."),
    change("2026-12-29", "proofs-sort", "/atomicdb/proofs/", "The proofs page has a board, and you can sort by mate length and size."),
    change(
        "2026-12-29",
        "sweep",
        "/atomicdb/docs/queue/#line-sweep",
        "A sweep goes on as soon as a result is in, and takes back the requests that it no longer needs.",
    ),
    change(
        "2026-12-29",
        "who-wins",
        "/atomicdb/explore/6afa7f5dba42ec7415e217ecd5a390f4cfb807baacf52bd064818a17da96273d/",
        "A mate from provari gets shorter when a search below it finds a shorter one.",
    ),
    change(
        "2026-12-29",
        "endgames",
        "/atomicdb/endgames/",
        "Endgames: solved endings on a board. Put a man anywhere, or play the moves, and see if White still wins.",
    ),
    change("2026-12-29", "net-mark", "/atomicdb/roots/#main-line", "The record chart shows when the workers got the new net."),
    change(
        "2026-12-29",
        "sweep-resume",
        "/atomicdb/docs/queue/#line-sweep",
        "A sweep that you stopped can go on: press Resume. The help says when to use a sweep.",
    ),
    change("2026-12-29", "home-board", "/atomicdb/", "Play moves on the big board of the home page and see the eval of every reply."),
    change("2026-12-29", "description", NF3, "Openings can have a short description. Anyone can suggest one."),
    change("2026-12-29", "bars", START, "The bars under the evals always show. Settings can compare them with the best move."),
    change(
        "2026-12-29",
        "sweep-ends",
        NF3,
        "Sweep line finds every end of a line below the eval you choose, and goes on only while it stays below.",
    ),
    change("2026-12-29", "who-wins", NF3, "A solved move says who wins, and in how many moves, in the place of the eval."),
    change("2026-12-29", "quiet-buttons", START, "The small buttons are only text until the pointer is on them."),
    change("2026-12-29", "map-strip", "/atomicdb/map/", "On the map the moves that matter get the room, the others are a thin strip."),
    change("2026-12-29", "proof", "/atomicdb/proofs/", "A position inside an uploaded proof has the download button too."),
    change("2026-12-28", "map", "/atomicdb/map/", "The conquest map: every opening as blocks, green for what is done."),
    change("2026-12-28", "sweep", START, "Sweep line asks for every Black reply that nobody searched, all the way down the best line."),
    change("2026-12-28", "home", "/atomicdb/", "A new home page with bigger boards and the biggest change of the day."),
    change("2026-12-28", "stop", "/atomicdb/workers/", "Stop a worker, or a whole computer, after its current search."),
    change(
        "2026-12-28",
        "quick-mates",
        "/atomicdb/queue/",
        "After a search, workers also look briefly at the other Black replies and save the mates they find.",
    ),
    change(
        "2026-12-27",
        "net",
        "/atomicdb/docs/contributing/",
        "The workers search with aiorla's new net. The first search of a position is 64M nodes.",
    ),
    change("2026-12-27", "top-bar", "", "A shorter top bar. Everything else is under Browse and More."),
    change("2026-12-27", "milestones", "/atomicdb/milestones/", "Milestones can be sorted by newest or by longest mate."),
    change("2026-12-26", "evals", START, "An eval is the best move's eval, followed down to the last searched position of the line."),
    change("2026-12-26", "upload", "/atomicdb/proofs/", "Upload a proof from provari. A correct one solves the position."),
    change("2026-12-26", "keys", START, "Keys: J goes one move back, L plays the best move."),
];

/// Names the newest change: a browser that has not opened the page since
/// shows a dot next to "More" (`shell.rs`).
pub fn newest() -> String {
    format!("{}-{}", CHANGES[0].day, CHANGES[0].picture)
}

/// `2026-12-29` as "29 December".
fn day_name(day: &str) -> String {
    const MONTHS: [&str; 12] =
        ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let mut parts = day.split('-').skip(1).filter_map(|p| p.parse::<usize>().ok());
    let (month, date) = (parts.next().unwrap_or(1), parts.next().unwrap_or(1));
    format!("{date} {}", MONTHS[(month - 1) % 12])
}

/// `v` is the `?v=<static version>` suffix.
pub fn render(v: &str) -> Page {
    let body = html(|| {
        let days = CHANGES
            .chunk_by(|a, b| a.day == b.day)
            .map(|day| {
                let rows = day
                    .iter()
                    .map(|c| {
                        let src = format!("/static/atomicdb/new/{}.webp{v}", c.picture);
                        let row = view! {
                            <img src=src width="160" height="90" alt="" loading="lazy"/>
                            <span>{c.text}</span>
                        };
                        match c.href {
                            "" => view! { <li><div>{row}</div></li> }.into_any(),
                            href => view! { <li><a href=href>{row}</a></li> }.into_any(),
                        }
                    })
                    .collect_view();
                view! { <h2>{day_name(day[0].day)}</h2><ul class="news">{rows}</ul> }
            })
            .collect_view();
        view! { <h1 class="news-title">"What's new"</h1>{days} }
    });
    Page {
        meta: Meta {
            title: "What's new \u{b7} AtomicDB".into(),
            description: Some("The latest changes on AtomicDB, one line each.".into()),
            ..Default::default()
        },
        main_class: "",
        body,
        scripts: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_changes_stand_by_day_with_their_pictures() {
        let page = render("?v=1");
        assert!(page.body.contains("<h2>29 December</h2>") && page.body.contains("<h2>26 December</h2>"));
        assert_eq!(page.body.matches("<li>").count(), CHANGES.len());
        assert!(page.body.contains("src=\"/static/atomicdb/new/home-board.webp?v=1\""));
        assert!(CHANGES.windows(2).all(|w| w[0].day >= w[1].day), "newest first");
        let pictures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../atomicdb/static/atomicdb/new/");
        for c in &CHANGES {
            assert!(std::path::Path::new(&format!("{pictures}{}.webp", c.picture)).exists(), "{}", c.picture);
            assert!(c.text.len() <= 110, "one line: {}", c.text);
        }
    }

    #[test]
    fn a_day_has_its_name() {
        assert_eq!(day_name("2026-12-09"), "9 December");
        assert_eq!(day_name("2027-01-31"), "31 January");
    }
}
