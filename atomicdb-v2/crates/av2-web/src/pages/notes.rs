//! What players say of an endgame, on its page (jean_heibig and Max,
//! 29-Dec-2026): one line under the board that takes five seconds, the rest
//! after the click, and the results the notes give beside the eval.

use crate::read::{NoteRow, NotesView, Status};
use leptos::prelude::*;

/// The most men of an ending, the kings among them: its page names them.
pub const MAX_MEN: usize = 12;
/// The most men of a position that takes notes while Black has a queen.
const MAX_WITH_QUEEN: usize = 16;
/// The most letters of a reason.
pub const WHY_MAX: usize = 600;
/// What only a person sees; the rest of jean_heibig's list is [`own_tags`].
pub const TAGS: [&str; 3] = ["Pawn race", "Pawn cluster", "Zugzwang"];
/// How sure, the surest first: the number a note keeps, and its word.
pub const SURE: [(u8, &str); 3] = [(3, "Provable"), (2, "Confident"), (1, "Intuition")];
pub const RESULTS: [(Status, &str); 3] = [(Status::WhiteWin, "White"), (Status::Draw, "Draw"), (Status::BlackWin, "Black")];

/// The note of a visitor without an account is kept under this and the
/// visitor's cookie; no page shows it.
pub const VISITOR: &str = "t:";

pub fn is_visitor(account: &str) -> bool {
    account.starts_with(VISITOR)
}

/// Notes on endgames are on: the server's own switch (`AV2_NOTES`, the
/// accounts whose notes come first), read once.
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("AV2_NOTES").is_ok_and(|v| !v.trim().is_empty()))
}

const ORDER: &str = "What players say, here or further down. Players who prove endings count first, then trusted accounts, \
    then other accounts, then visitors. The eval does not change.";

fn board(fen: &str) -> &str {
    fen.split(' ').next().unwrap_or_default()
}

pub fn men(fen: &str) -> usize {
    board(fen).chars().filter(char::is_ascii_alphabetic).count()
}

fn count(fen: &str, piece: char) -> usize {
    board(fen).chars().filter(|&c| c == piece).count()
}

/// The position takes notes (jean_heibig, 31-Dec-2026).
pub fn takes(fen: &str) -> bool {
    count(fen, 'q') == 0 || men(fen) <= MAX_WITH_QUEEN
}

/// The men of an ending; of a position with more of them, how many.
pub fn short(fen: &str) -> String {
    match men(fen) {
        n if n > MAX_MEN => format!("{n} pieces"),
        _ => ending(fen),
    }
}

/// `KPPPP v KPPP`.
pub fn ending(fen: &str) -> String {
    let white: String = "KQRBNP".chars().flat_map(|c| std::iter::repeat_n(c, count(fen, c))).collect();
    let black: String = "KQRBNP".chars().flat_map(|c| std::iter::repeat_n(c, count(fen, c.to_ascii_lowercase()))).collect();
    format!("{white} v {black}")
}

/// The files (0 to 7) and ranks (1 to 8) of one side's pawns.
fn pawns(fen: &str, pawn: char) -> Vec<(i32, i32)> {
    let mut out = Vec::new();
    for (i, row) in board(fen).split('/').enumerate() {
        let mut file = 0;
        for c in row.chars() {
            if let Some(n) = c.to_digit(10) {
                file += n as i32;
                continue;
            }
            if c == pawn {
                out.push((file, 8 - i as i32));
            }
            file += 1;
        }
    }
    out
}

/// The tags the board itself gives.
pub fn own_tags(fen: &str) -> Vec<String> {
    let n = |c: char| count(fen, c) + count(fen, c.to_ascii_uppercase());
    let mut out = Vec::new();
    if n('q') > 0 {
        out.push("queens".to_string());
    } else if n('r') + n('b') + n('n') == 0 {
        out.push("only pawns".to_string());
    } else if n('r') == 0 {
        out.push("only minor pieces".to_string());
    }
    let (white, black) = (pawns(fen, 'P'), pawns(fen, 'p'));
    // No rival pawn in front, on its file or the next ones.
    let free = |p: &(i32, i32), rivals: &[(i32, i32)], up: i32| rivals.iter().all(|r| (r.0 - p.0).abs() > 1 || (r.1 - p.1) * up <= 0);
    if white.iter().any(|p| free(p, &black, 1)) || black.iter().any(|p| free(p, &white, -1)) {
        out.push("passed pawns".to_string());
    }
    let worth = |up: bool| -> i64 {
        let of = |c: char| count(fen, if up { c.to_ascii_uppercase() } else { c }) as i64;
        of('p') + 3 * of('n') + 3 * of('b') + 5 * of('r') + 9 * of('q')
    };
    out.push(match worth(true) - worth(false) {
        0 => "equal material".to_string(),
        d if d > 0 => format!("White {d} up"),
        d => format!("Black {} up", -d),
    });
    out
}

fn word(s: Status) -> &'static str {
    RESULTS.iter().find(|r| r.0 == s).map_or("\u{2013}", |r| r.1)
}

/// Under the title: the men, and the tags of the board.
pub fn kind(n: &NotesView) -> Option<impl IntoView + use<>> {
    (!n.ending.is_empty()).then(|| {
        let tags = n.tags.join(", ");
        view! { <p class="note-kind">{n.ending.clone()}<span>{tags}</span></p> }
    })
}

/// "Who wins here?", under the board.  Without an account (`user` is `None`)
/// there is no reason to write, and notes.js keeps what the visitor picked.
pub fn ask(n: &NotesView, key: &str, back: &str, user: Option<&str>) -> Option<impl IntoView + use<>> {
    if !n.ask {
        return None;
    }
    let mine = user.and_then(|u| n.rows.iter().find(|r| r.account == u)).cloned();
    let saved = mine.is_some();
    let mine = mine.unwrap_or(NoteRow { sure: 1, ..Default::default() });
    let results = RESULTS
        .iter()
        .map(|&(s, w)| {
            let on = s == mine.result;
            view! { <label><input type="radio" name="result" value=s.v1() checked=on/><span>{w}</span></label> }
        })
        .collect_view();
    let sure = SURE
        .iter()
        .map(|&(v, w)| {
            let on = v == mine.sure;
            view! { <label><input type="radio" name="sure" value=v.to_string() checked=on/><span>{w}</span></label> }
        })
        .collect_view();
    let tags = TAGS
        .iter()
        .enumerate()
        .map(|(i, &t)| {
            let on = mine.tags.iter().any(|m| m == t);
            view! { <label><input type="checkbox" name=format!("tag{i}") value="1" checked=on/><span>{t}</span></label> }
        })
        .collect_view();
    let next = n.next.then(|| {
        view! {
            <a class="note-next" href=format!("/atomicdb/note/next/?after={key}") title="A position where your note helps most">"Next one \u{203a}"</a>
        }
    });
    let gone = (saved || user.is_none())
        .then(|| view! { <button type="submit" class="reqbtn ghost" name="gone" value="1" hidden=!saved>"Delete"</button> });
    let why = match user {
        Some(_) => view! {
            <label for="note-why">"Why"</label>
            <textarea id="note-why" name="why" rows="2" maxlength=WHY_MAX.to_string()>{mine.why}</textarea>
        }
        .into_any(),
        None => view! { <span>"Why"</span><p><a href=format!("/login/?next={}", crate::format::query_value(back))>"Sign in"</a>" to say why."</p> }.into_any(),
    };
    Some(view! {
        <form class="note" method="post" action=format!("/atomicdb/note/{key}/") data-saved=saved.then_some("1")
            data-visitor=user.is_none().then(|| key.to_string())>
            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
            <input type="hidden" name="back" value=back.to_string()/>
            <div class="note-ask"><span>"Who wins here?"</span><div class="note-pick">{results}</div>{next}</div>
            <div class="note-more">
                <span>"How sure"</span><div class="note-pick">{sure}</div>
                <span>"Tags"</span><div class="note-pick">{tags}</div>
                {why}
                <span></span><div><button type="submit" class="reqbtn main">"Save"</button>{gone}</div>
            </div>
        </form>
    })
}

/// Beside the eval: the result with the notes of each level, and the flag.
pub fn levels(n: &NotesView) -> Option<impl IntoView + use<>> {
    let flag = n.flag.then(|| view! { <p class="note-flag">"\u{2691} Players disagree here, so no note counts yet."</p> });
    let cells = n.levels.map(|l| {
        let cells = SURE
            .iter()
            .zip(l)
            .enumerate()
            .map(|(i, (&(_, w), s))| {
                let label = if i == 0 { w.to_string() } else { format!("+ {w}") };
                view! { <div><small>{label}</small><b>{word(s)}</b></div> }
            })
            .collect_view();
        view! {
            <div class="note-levels" title=ORDER>
                <span>"With the notes"</span>{cells}
            </div>
        }
    });
    (cells.is_some() || flag.is_some()).then(|| view! { {cells}{flag} })
}

/// The notes of the position, below its moves.  `viewer`: the account, and
/// whether it moderates.  Its own note is deleted here once the position is
/// solved and has no line under the board.
pub fn list(n: &NotesView, key: &str, back: &str, viewer: Option<(&str, bool)>) -> Option<impl IntoView + use<>> {
    let visitors: u32 = n.visitors.iter().sum();
    if n.rows.is_empty() && visitors == 0 {
        return None;
    }
    let sure = |v: u8| SURE.iter().find(|s| s.0 == v).map_or("", |s| s.1);
    let rows = n
        .rows
        .iter()
        .map(|r| {
            let mine = viewer.is_some_and(|v| v.0 == r.account);
            let who = if mine { "You".to_string() } else { r.account.clone() };
            let gone = viewer.filter(|v| if mine { !n.ask } else { v.1 }).map(|_| {
                view! {
                    <form method="post" action=format!("/atomicdb/note/{key}/")>
                        <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                        <input type="hidden" name="back" value=back.to_string()/>
                        <input type="hidden" name="account" value=r.account.clone()/>
                        <button type="submit" class="reqbtn ghost" name="gone" value="1">"Delete"</button>
                    </form>
                }
            });
            let how: Vec<String> = std::iter::once(sure(r.sure)).chain(r.tags.iter().map(String::as_str)).map(str::to_lowercase).collect();
            let right = r.right.map(|(all, right)| {
                view! { <i title="Notes on positions that are solved now">{format!("right in {right} of {all}")}</i> }
            });
            let why = (!r.why.is_empty()).then(|| view! { <p>{r.why.clone()}</p> });
            let page = super::shell::quote_path(&format!("/atomicdb/user/{}/", r.account));
            view! {
                <li><div><a href=page>{who}</a><b>{word(r.result)}</b><span>{how.join(", ")}</span>{right}{gone}</div>{why}</li>
            }
        })
        .collect_view();
    let visitors = (visitors > 0).then(|| {
        let say =
            RESULTS.iter().zip(n.visitors).filter(|(_, k)| *k > 0).map(|(r, k)| format!("{} {k}", r.1)).collect::<Vec<_>>().join(", ");
        view! { <li><div><span>"Without an account"</span><b>{say}</b></div></li> }
    });
    Some(view! { <section class="notes"><h3>"Notes"</h3><ul>{rows}{visitors}</ul></section> })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ending_and_its_own_tags() {
        let f = "8/1p6/1P1k4/3P2Pp/p7/8/P7/2K5 b - - 0 1";
        assert_eq!((men(f), ending(f).as_str()), (9, "KPPPP v KPPP"));
        assert_eq!(own_tags(f), ["only pawns", "passed pawns", "White 1 up"]);
        assert_eq!(own_tags("4k3/8/8/3q4/8/8/8/3QK3 w - - 0 1"), ["queens", "equal material"]);
        assert_eq!(own_tags("4k3/4p3/8/8/8/8/3PP3/1N2K3 w - - 0 1"), ["only minor pieces", "White 4 up"]);
        assert_eq!(own_tags("4k3/r7/8/8/8/8/8/4K3 w - - 0 1"), ["Black 5 up"]);
        assert!(takes(f) && short(f) == "KPPPP v KPPP");
        // Every man on the board, without Black's queen and with it.
        let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        assert!(!takes(start) && takes(&start.replace('q', "1")) && short(start) == "32 pieces");
        // 16 men with the queen, and 17.
        assert!(takes("3qk3/pppppp2/8/8/8/8/PPPPPP2/3QK3 w - - 0 1") && !takes("3qk3/pppppp2/8/8/8/8/PPPPPPP1/3QK3 w - - 0 1"));
        // The rival pawn on the next file is behind it already.
        assert_eq!(own_tags("4k3/8/3P4/2p5/8/8/8/4K3 w - - 0 1"), ["only pawns", "passed pawns", "equal material"]);
    }

    fn view(user_note: bool) -> NotesView {
        let row = |a: &str, sure| NoteRow {
            account: a.into(),
            result: Status::Draw,
            sure,
            tags: vec!["Pawn race".into()],
            why: "Only ...h4 holds".into(),
            right: Some((14, 12)),
        };
        NotesView {
            ask: true,
            next: true,
            ending: "KP v K".into(),
            tags: vec!["only pawns".into()],
            levels: Some([Status::Unknown, Status::Draw, Status::WhiteWin]),
            flag: false,
            visitors: [2, 0, 1],
            rows: if user_note { vec![row("Rookie", 2), row("Fusebox", 1)] } else { vec![] },
        }
    }

    #[test]
    fn the_line_the_levels_and_the_list() {
        let html = |v: AnyView| Owner::new().with(|| v.to_html()).replace("<!>", "");
        let n = view(true);
        let h = html(ask(&n, "ab", "/atomicdb/explore/ab/", Some("Rookie")).unwrap().into_any());
        assert!(h.contains("data-saved=\"1\"") && h.contains(">Delete<") && h.contains("Only ...h4 holds</textarea>"), "{h}");
        assert!(h.contains("value=\"DRAW\" checked") && h.contains("name=\"tag0\" value=\"1\" checked"), "{h}");
        let h = html(ask(&view(false), "ab", "/", Some("Rookie")).unwrap().into_any());
        assert!(!h.contains("data-saved") && !h.contains(">Delete<") && !h.contains("data-visitor"), "{h}");
        let h = html(ask(&n, "ab", "/atomicdb/explore/ab/", None).unwrap().into_any());
        assert!(!h.contains("textarea") && !h.contains("value=\"DRAW\" checked") && h.contains("data-visitor=\"ab\""), "{h}");
        assert!(h.contains("href=\"/login/?next=%2Fatomicdb%2Fexplore%2Fab%2F\"") && h.contains("hidden") && h.contains(">Delete<"), "{h}");
        let h = html(levels(&n).unwrap().into_any());
        assert!(h.contains("<small>Provable</small><b>\u{2013}</b>") && h.contains("<small>+ Intuition</small><b>White</b>"), "{h}");
        assert!(!h.contains("disagree"), "{h}");
        let flag = NotesView { flag: true, levels: None, ..n.clone() };
        let h = html(levels(&flag).unwrap().into_any());
        assert!(h.contains("Players disagree here") && !h.contains("With the notes"), "{h}");
        assert!(levels(&NotesView { levels: None, ..n.clone() }).is_none());
        let h = html(list(&n, "ab", "/", Some(("Rookie", false))).unwrap().into_any());
        assert!(h.contains("Without an account</span><b>White 2, Black 1</b>"), "{h}");
        assert!(h.contains(">You</a><b>Draw</b><span>confident, pawn race</span>") && h.contains("right in 12 of 14"), "{h}");
        assert!(h.contains("href=\"/atomicdb/user/Fusebox/\""), "{h}");
        assert!(!h.contains(">Delete<"), "{h}");
        let h = html(list(&n, "ab", "/", Some(("Rookie", true))).unwrap().into_any());
        assert_eq!(h.matches(">Delete<").count(), 1, "a moderator, on the notes of others: {h}");
        let solved = NotesView { ask: false, levels: None, ..n };
        let h = html(list(&solved, "ab", "/", Some(("Rookie", false))).unwrap().into_any());
        assert!(h.matches(">Delete<").count() == 1 && h.contains("name=\"account\" value=\"Rookie\""), "its own: {h}");
        assert!(list(&NotesView { visitors: [0; 3], ..view(false) }, "ab", "/", None).is_none());
    }
}
