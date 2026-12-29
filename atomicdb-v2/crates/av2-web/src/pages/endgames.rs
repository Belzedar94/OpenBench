//! `endgames/`: the finished tables of endings (Max, 29-Dec-2026).  The list
//! has a small board for each, only its pawns on it, and a line for how much of
//! it White wins; an ending has a big board on which every man can stand
//! anywhere (`endgame.js`, which asks `endgames/look/`).

use super::{Page, milestones::mini_board};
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

/// `agh/b` as "a g h - b", under a small board (Max, 29-Dec-2026).
fn files_short(of: &str) -> String {
    files(of).replace(" against ", " \u{2013} ")
}

/// Only the pawns, each where it begins.
fn pawns_fen(e: &Ending) -> String {
    let row = |black: bool| {
        let on: Vec<u8> = e.pawns().filter(|p| p.0 == black).map(|p| p.1).collect();
        (0..8).map(|f| if on.contains(&f) { if black { 'p' } else { 'P' } } else { '1' }).collect::<String>()
    };
    format!("8/{}/8/8/8/8/{}/8", row(true), row(false))
}

/// 100 only when White wins them all.
fn percent(e: &Ending) -> u32 {
    (e.share() * 100.0).floor() as u32
}

pub fn list(all: Option<&Endings>) -> Page {
    let mut names: Vec<&str> = all.map(|a| a.list.iter().map(|e| e.name.as_str()).collect()).unwrap_or_default();
    names.dedup();
    let mut groups: Vec<(&str, Vec<&Ending>)> =
        names.into_iter().map(|n| (n, all.map(|a| a.list.iter().filter(|e| e.name == n).collect()).unwrap_or_default())).collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.1.len()));
    let groups = groups
        .into_iter()
        .map(|(name, mut of)| {
            of.sort_by(|a, b| b.share().total_cmp(&a.share()));
            let tiles = of
                .into_iter()
                .map(|e| {
                    view! {
                        <li><a class="eg-tile" href=format!("/atomicdb/endgames/{}/", e.slug()) title=files(&e.files)>
                            <span class="eg-small">{mini_board(&pawns_fen(e))}</span>
                            <span class="eg-share"><i style=format!("width:{}%", percent(e))></i></span>
                            <span class="eg-what"><span>{files_short(&e.files)}</span><b>{format!("{}%", percent(e))}</b></span>
                        </a></li>
                    }
                })
                .collect_view();
            view! { <h2>{title(name)}</h2><ul class="eg-list">{tiles}</ul> }
        })
        .collect_view();
    let none = all.is_none_or(|a| a.list.is_empty());
    let body = view! {
        <h1>"Endgames"</h1>
        <p class="dim">{if none { "No table is finished yet." } else { "Solved endings, by the files of their pawns, and how many of their positions White wins." }}</p>
        {groups}
    };
    page(
        "Endgames",
        "Solved atomic chess endings: how many positions of each White wins, and a board to try them on.",
        body.to_html(),
        vec![],
    )
}

/// The big board of one ending.
pub fn one(all: &Endings, e: &Ending) -> Page {
    let (name, slug) = (title(&e.name), e.slug());
    let body = view! {
        <p class="eg-back"><a href="/atomicdb/endgames/">"Endgames"</a></p>
        <h1>{format!("{name}, {}", files(&e.files))}</h1>
        <div class="eg" id="endgame" data-ending=slug data-fen=all.example(e, 0).unwrap_or_default()>
            <div class="eg-board" role="application" aria-label="Board: drag the men"></div>
            <div class="eg-side">
                <p class="eg-say" role="status">"\u{a0}"</p>
                <div class="moves-tabs" role="group" aria-label="What the men do">
                    <button type="button" data-mode="put" aria-pressed="true">"Put anywhere"</button>
                    <button type="button" data-mode="play" aria-pressed="false">"Play"</button>
                </div>
                <div class="moves-tabs" role="group" aria-label="Side to move">
                    <button type="button" data-turn="w" aria-pressed="true">"White to move"</button>
                    <button type="button" data-turn="b" aria-pressed="false">"Black to move"</button>
                </div>
                <p class="cq-key">
                    <span><i class="eg-w"></i>"White wins"</span>
                    <span><i class="eg-n"></i>"White does not win"</span>
                    <span><i class="eg-u"></i>"not known yet"</span>
                </p>
                <p class="dim">{format!("White wins {}% of the positions of this ending.", percent(e))}</p>
                <form class="fenbox" method="post" action="/atomicdb/fen/">
                    <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                    <input name="fen" aria-label="FEN of the position on the board" spellcheck="false" autocomplete="off" readonly/>
                    <button class="reqbtn">"Analyze"</button>
                </form>
                <p class="eg-more">
                    <button type="button" class="reqbtn ghost" id="endgame-other">"Another position"</button>
                    <button type="button" class="reqbtn ghost" id="endgame-back" hidden>"Take back"</button>
                </p>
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
/// {"6": {"14": ["w", "the FEN after it"]}}}`.
pub fn look_json(fen: &str, l: &Look) -> serde_json::Value {
    let men: serde_json::Map<String, serde_json::Value> = l.men.iter().map(|(s, a)| (s.to_string(), a.clone().into())).collect();
    let mut play = serde_json::Map::new();
    for m in &l.play {
        play.entry(m.from.to_string()).or_insert_with(|| serde_json::json!({}))[m.to.to_string()] =
            serde_json::json!([m.say.letter().to_string(), m.fen]);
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
        assert_eq!((files_short("agh/b"), files_short("ab/")), ("a g h \u{2013} b".into(), "a b".into()));
    }

    #[test]
    fn without_tables_the_page_says_so() {
        let html = list(None).body;
        assert!(html.contains("No table is finished yet.") && !html.contains("eg-tile"), "{html}");
    }
}
