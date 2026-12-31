//! `endgames/`: the finished tables of endings (Max, 29-Dec-2026).  The list
//! has one board, with the pawns of the ending under the pointer
//! (`endgame.js`); an ending has a big board on which every man can stand
//! anywhere, or a game goes on (the same script, which asks `endgames/look/`).

use super::Page;
use crate::pages::shell::Meta;
use av2_tb::endings::{Ending, Endings, Look};
use leptos::prelude::*;

/// `BP` as "bishop and pawn", `PPP` as "3 pawns".
fn men(side: &str) -> String {
    let parts: Vec<String> = [('Q', "queen"), ('R', "rook"), ('B', "bishop"), ('N', "knight"), ('P', "pawn")]
        .iter()
        .filter_map(|(c, word)| match side.chars().filter(|x| x == c).count() {
            0 => None,
            1 => Some(word.to_string()),
            n => Some(format!("{n} {word}s")),
        })
        .collect();
    match parts.split_last() {
        None => "the king alone".into(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// `KBPvKPP` as "Bishop and pawn against 2 pawns".
fn title(name: &str) -> String {
    let (white, black) = name.split_once('v').unwrap_or((name, "K"));
    let words = format!("{} against {}", men(&white[1..]), men(&black[1..]));
    words[..1].to_uppercase() + &words[1..]
}

/// `agh/b` as "a g h against b".
fn files(files: &str) -> String {
    let spaced = |s: &str| s.chars().map(String::from).collect::<Vec<_>>().join(" ");
    let (white, black) = files.split_once('/').unwrap_or((files, ""));
    if black.is_empty() { spaced(white) } else { format!("{} against {}", spaced(white), spaced(black)) }
}

/// The files of the mirror image: `abf/ab` for `cgh/gh`.
fn mirrored(files: &str) -> String {
    let side = |s: &str| s.chars().rev().map(|c| char::from(b'a' + b'h' - c as u8)).collect::<String>();
    files.split('/').map(side).collect::<Vec<_>>().join("/")
}

/// `agh/b` as "a g h - b", in the list (Max, 29-Dec-2026).
fn files_short(of: &str) -> String {
    files(of).replace(" against ", " \u{2013} ")
}

/// A board with only the pawns, each where it begins.
fn pawns(e: &Ending) -> impl IntoView + use<> {
    let on: Vec<(bool, u8)> = e.pawns().collect();
    (0..64u8)
        .map(|i| {
            let man = [(true, 1, "bP"), (false, 6, "wP")].into_iter().find(|m| i / 8 == m.1 && on.contains(&(m.0, i % 8)));
            let img = man.map(|m| view! { <img src=format!("/static/atomicdb/pieces/{}.svg", m.2) alt=""/> });
            view! { <span class=if (i + i / 8) % 2 == 1 { "d" } else { "l" }>{img}</span> }
        })
        .collect_view()
}

fn mirror_fen(fen: &str) -> String {
    let (men, rest) = fen.split_once(' ').unwrap_or((fen, ""));
    let men: Vec<String> = men.split('/').map(|r| r.chars().rev().collect()).collect();
    format!("{} {rest}", men.join("/"))
}

/// 100 only when White wins them all.
fn percent(e: &Ending) -> u32 {
    (e.share() * 100.0).floor() as u32
}

const ABOUT: &str = "Solved atomic chess endings: how many positions of each White wins, and a board to try them on.";

/// `flags`: the positions where the notes of players disagree, key and men.
pub fn list(all: Option<&Endings>, flags: &[(String, String)]) -> Page {
    let mut names: Vec<&str> = all.map(|a| a.list.iter().map(|e| e.name.as_str()).collect()).unwrap_or_default();
    names.dedup();
    let mut groups: Vec<(&str, Vec<&Ending>)> =
        names.into_iter().map(|n| (n, all.map(|a| a.list.iter().filter(|e| e.name == n).collect()).unwrap_or_default())).collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.1.len()));
    groups.iter_mut().for_each(|g| g.1.sort_by(|a, b| b.share().total_cmp(&a.share())));
    let first = groups.first().and_then(|g| g.1.first().copied());
    let groups = groups
        .into_iter()
        .map(|(name, of)| {
            let rows = of
                .into_iter()
                .map(|e| {
                    view! {
                        <li><a href=format!("/atomicdb/endgames/{}/", e.slug()) data-pawns=e.files.clone() title=files(&e.files)>
                            <span>{files_short(&e.files)}</span><span>{format!("{}%", percent(e))}</span>
                        </a></li>
                    }
                })
                .collect_view();
            view! { <section><h2>{title(name)}</h2><ul class="eg-list">{rows}</ul></section> }
        })
        .collect_view();
    let flags = (!flags.is_empty()).then(|| {
        let rows = flags
            .iter()
            .take(24)
            .map(|(key, men)| view! { <li><a href=format!("/atomicdb/explore/{key}/")><span>{men.clone()}</span></a></li> })
            .collect_view();
        view! { <div class="eg-flags"><h2>"Players disagree: who wins?"</h2><ul class="eg-list">{rows}</ul></div> }
    });
    let Some(first) = first else {
        let body = view! { <h1>"Endgames"</h1><p class="dim">"No table is finished yet."</p>{flags} };
        return page("Endgames", ABOUT, body.to_html(), vec![]);
    };
    let body = view! {
        <div class="eg eg-all" id="endgames">
            <div class="eg-still">
                <div class="eg-board" role="group" aria-label="Pawns to look for">{pawns(first)}</div>
                <p class="eg-under"><span>"Click a file to see only the endings with a pawn there"</span>
                    <button type="button" class="reqbtn ghost" id="endgames-clear" hidden>"Clear"</button></p>
            </div>
            <div>
                <h1>"Endgames"</h1>
                <p class="dim">"Solved endings by the files of their pawns, and how many of the positions White wins."</p>
                {flags}
                {groups}
                <p class="dim" id="endgames-none" hidden>"No ending with these pawns is finished yet."</p>
            </div>
        </div>
    };
    page("Endgames", ABOUT, body.to_html(), vec!["endgame.js"])
}

/// The big board of one ending, or of its mirror image.
pub fn one(all: &Endings, e: &Ending, mirror: bool) -> Page {
    let name = title(&e.name);
    let start = all.example(e).unwrap_or_default();
    let (of, start) = if mirror { (mirrored(&e.files), mirror_fen(&start)) } else { (e.files.clone(), start) };
    let body = view! {
        <div class="eg-head"><a href="/atomicdb/endgames/">"Endgames"</a><h1>{format!("{name}, {}", files(&of))}</h1></div>
        <div class="eg" id="endgame" data-fen=start>
            <div>
                <div class="eg-board" role="application" aria-label="Board: drag the men"></div>
                <p class="eg-under">
                    <input name="fen" form="endgame-go" aria-label="FEN of the position on the board" spellcheck="false" autocomplete="off" readonly/>
                    <button type="button" class="reqbtn ghost" id="endgame-back" hidden>"Take back"</button>
                </p>
            </div>
            <div class="eg-side">
                <p class="eg-say" role="status">"\u{a0}"</p>
                <button type="button" class="eg-turn" title="Click to let the other side move">"White to move"</button>
                <div class="eg-how">
                    <div class="moves-tabs" role="group" aria-label="What the men do">
                        <button type="button" data-mode="play" aria-pressed="true">"Play"</button>
                        <button type="button" data-mode="put" aria-pressed="false">"Put anywhere"</button>
                    </div>
                    <form method="post" action="/atomicdb/fen/" id="endgame-go">
                        <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                        <button class="reqbtn">"Analyze"</button>
                    </form>
                </div>
                <ul class="eg-moves"></ul>
            </div>
        </div>
        <noscript><p>"The board needs JavaScript."</p></noscript>
    };
    page(&name, "A solved atomic chess ending: put the men anywhere and see whether White wins.", body.to_html(), vec!["endgame.js"])
}

fn page(title: &str, description: &str, body: String, scripts: Vec<&'static str>) -> Page {
    Page {
        meta: Meta { title: format!("{title} \u{b7} AtomicDB"), description: Some(description.into()), ..Default::default() },
        main_class: "",
        body,
        scripts,
    }
}

/// `endgames/look/`: `{"now": "w", "men": {"6": "64 letters"}, "play":
/// {"6": {"14": ["w", "the FEN after it", "Kg2"]}}}`.
pub fn look_json(fen: &str, l: &Look) -> serde_json::Value {
    let men: serde_json::Map<String, serde_json::Value> = l.men.iter().map(|(s, a)| (s.to_string(), a.clone().into())).collect();
    let mut play = serde_json::Map::new();
    for m in &l.play {
        play.entry(m.from.to_string()).or_insert_with(|| serde_json::json!({}))[m.to.to_string()] =
            serde_json::json!([m.say.letter().to_string(), m.fen, m.san]);
    }
    serde_json::json!({"fen": fen, "now": l.now.letter().to_string(), "men": men, "play": play})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ending_in_words() {
        assert_eq!(title("KPPPvKBP"), "3 pawns against bishop and pawn");
        assert_eq!(title("KQPPvKPP"), "Queen and 2 pawns against 2 pawns");
        assert_eq!(title("KQNPvK"), "Queen, knight and pawn against the king alone");
        assert_eq!(files("agh/b"), "a g h against b");
        assert_eq!(files("ab/"), "a b");
        assert_eq!((mirrored("abf/ab").as_str(), mirrored("ab/").as_str()), ("cgh/gh", "gh/"));
        assert_eq!(mirror_fen("7k/8/8/5PK1/pp6/P7/1P6/8 w - - 0 1"), "k7/8/8/1KP5/6pp/7P/6P1/8 w - - 0 1");
        assert_eq!((files_short("agh/b"), files_short("ab/")), ("a g h \u{2013} b".into(), "a b".into()));
    }

    #[test]
    fn without_tables_the_page_says_so() {
        let html = list(None, &[("ab".into(), "KPP v KP".into())]).body;
        assert!(html.contains("Players disagree") && html.contains("href=\"/atomicdb/explore/ab/\""), "{html}");
        let html = list(None, &[]).body;
        assert!(!html.contains("Players disagree"), "{html}");
        assert!(html.contains("No table is finished yet.") && !html.contains("eg-list"), "{html}");
    }
}
