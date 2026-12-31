//! v1 `lite/` (lite.py + lite.html): the explorer without JavaScript, for
//! e-readers and old browsers.  One position and its moves, read only; the
//! way back rides in `?path=` (at most 40 keys), `?letters=1` draws pieces as
//! letters.  A standalone page: no base template, its own small stylesheet.
//!
//! Difference from v1: the engine line is printed in UCI when the page has
//! no SAN for it (the fixture has SAN only for the position's own moves).

use crate::format::mate_str;
use crate::pages::shell::esc;
use crate::read::{ExplorerView, Status};

const STYLE: &str = r#"body { background: #fff; color: #000; font-family: Georgia, serif; font-size: 18px; line-height: 1.4; margin: 8px; }
a { color: #000; text-decoration: underline; }
h1 { font-size: 22px; margin: 0 0 6px 0; }
p { margin: 6px 0; }
.nav a { margin-right: 14px; }
.board { border-collapse: collapse; border: 2px solid #000; margin: 8px 0; table-layout: fixed; width: 306px; }
.board td { width: 36px; height: 36px; padding: 0; text-align: center; vertical-align: middle; font-size: 30px; line-height: 36px; overflow: hidden; white-space: nowrap; }
.board td.l { background: #fff; }
.board td.d { background: #c8c8c8; }
.board td.lbl { width: 18px; font-size: 14px; background: #fff; }
.board tr.files td { height: 18px; line-height: 18px; font-size: 14px; background: #fff; }
.letters .board td { font-family: "Courier New", monospace; font-weight: bold; font-size: 24px; }
.letters .board td.w { text-decoration: underline; }
.moves { border-collapse: collapse; margin: 6px 0; }
.moves th, .moves td { border-bottom: 1px solid #000; padding: 4px 10px 4px 0; text-align: left; vertical-align: top; }
.small { font-size: 15px; }
.err { border: 2px solid #000; padding: 6px; font-weight: bold; }
input[type=text] { font-size: 16px; width: 95%; max-width: 560px; border: 1px solid #000; padding: 4px; }
input[type=submit] { font-size: 16px; border: 2px solid #000; background: #fff; padding: 3px 10px; }"#;

/// The back history kept in the URL (v1 `lite.PATH_MAX`).
pub const PATH_MAX: usize = 40;
/// Plies of a printed line (v1 caps at 16 with " ...").
const LINE_MAX: usize = 16;

fn glyph(c: char, letters: bool) -> String {
    if letters {
        return c.to_string();
    }
    match c {
        'K' => "\u{2654}",
        'Q' => "\u{2655}",
        'R' => "\u{2656}",
        'B' => "\u{2657}",
        'N' => "\u{2658}",
        'P' => "\u{2659}",
        'k' => "\u{265a}",
        'q' => "\u{265b}",
        'r' => "\u{265c}",
        'b' => "\u{265d}",
        'n' => "\u{265e}",
        'p' => "\u{265f}",
        _ => "",
    }
    .to_string()
}

fn board(fen: &str, letters: bool) -> String {
    let mut s = String::from("<table class=\"board\" summary=\"Board, White at the bottom\">\n");
    for (r, row) in fen.split(' ').next().unwrap_or("").split('/').enumerate() {
        let rank = 8 - r;
        s.push_str(&format!("<tr><td class=\"lbl\">{rank}</td>"));
        let mut file = 0;
        for c in row.chars() {
            if let Some(n) = c.to_digit(10) {
                for _ in 0..n {
                    let dark = (rank + file) % 2 == 1;
                    s.push_str(&format!("<td class=\"{}\"></td>", if dark { "d" } else { "l" }));
                    file += 1;
                }
            } else {
                let dark = (rank + file) % 2 == 1;
                let white = c.is_ascii_uppercase();
                s.push_str(&format!(
                    "<td class=\"{}{}\">{}</td>",
                    if dark { "d" } else { "l" },
                    if white { " w" } else { "" },
                    glyph(c, letters)
                ));
                file += 1;
            }
        }
        s.push_str("</tr>\n");
    }
    s.push_str("<tr class=\"files\"><td class=\"lbl\"></td><td>a</td><td>b</td><td>c</td><td>d</td><td>e</td><td>f</td><td>g</td><td>h</td></tr>\n</table>\n");
    s
}

fn capped(moves: &[&str]) -> String {
    let mut s = moves.iter().take(LINE_MAX).copied().collect::<Vec<_>>().join(" ");
    if moves.len() > LINE_MAX {
        s.push_str(" ...");
    }
    s
}

/// Render the page.  `path` is the back history (keys, oldest first),
/// `error` a message for a FEN or key that could not be opened.
pub fn render(e: Option<&ExplorerView>, path: &[String], letters: bool, error: Option<&str>, fen_value: &str) -> String {
    let lq = if letters { "&letters=1" } else { "" };
    let mut s = String::with_capacity(16 * 1024);
    s.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<meta name=\"robots\" content=\"noindex, nofollow\">\n<title>AtomicDB lite</title>\n<style>\n");
    s.push_str(STYLE);
    s.push_str(&format!(
        "\n</style>\n</head>\n<body{}>\n<h1>AtomicDB lite</h1>\n<p class=\"nav\">",
        if letters { " class=\"letters\"" } else { "" }
    ));
    if let Some(back) = path.last() {
        let rest = &path[..path.len() - 1];
        let p = if rest.is_empty() { String::new() } else { format!("&path={}", rest.join(",")) };
        s.push_str(&format!("<a href=\"/atomicdb/lite/?key={back}{p}{lq}\">&laquo; Back</a>"));
    }
    s.push_str(&format!("<a href=\"/atomicdb/lite/{}\">Start</a>", if letters { "?letters=1" } else { "" }));
    if let Some(e) = e {
        s.push_str(&format!("<a href=\"/atomicdb/explore/{}/\">Full explorer</a>", e.pos.key));
        let path_q = if path.is_empty() { String::new() } else { format!("&path={}", path.join(",")) };
        s.push_str(&format!(
            "<a href=\"/atomicdb/lite/?key={}{path_q}{}\">{}</a>",
            e.pos.key,
            if letters { "" } else { "&letters=1" },
            if letters { "Piece symbols" } else { "Piece letters" }
        ));
    }
    s.push_str("</p>\n\n");
    if let Some(err) = error {
        s.push_str(&format!("<p class=\"err\">{}</p>\n\n", esc(err)));
    }
    if let Some(e) = e {
        let p = &e.pos;
        let white = p.white_to_move();
        let stm = if white { "White" } else { "Black" };
        s.push_str(&board(&p.fen, letters));
        s.push_str(&format!(
            "<p><strong>{stm} to move.</strong>{}</p>\n\n",
            if letters { " <span class=\"small\">Capitals and underlined letters are White.</span>" } else { "" }
        ));
        let header = match p.status {
            Status::Unknown => match p.score {
                Some(cp) => format!(
                    "Eval for {stm}: <strong>{cp:+}cp</strong>{}",
                    p.backed.map(|b| format!(" (backed {})", b.plies)).unwrap_or_default()
                ),
                None => "Not analysed yet.".into(),
            },
            st => {
                let verdict = match st {
                    Status::WhiteWin => "White wins",
                    Status::BlackWin => "Black wins",
                    _ => "Draw",
                };
                let mate = p.mate_in.map(|m| format!(" &middot; <strong>{}</strong>", crate::format::verdict_mate(m))).unwrap_or_default();
                format!(
                    "<strong>{verdict}</strong> &middot; {}{mate}",
                    esc(&crate::format::closure_text(p.closure.as_deref(), p.trust.as_deref()))
                )
            }
        };
        s.push_str(&format!("<p>{header}</p>\n"));
        if let Some(b) = &p.best_move
            && let Some(m) = e.legal.iter().find(|m| &m.uci == b)
        {
            s.push_str(&format!("<p>Best move: <strong>{}</strong></p>\n", esc(&m.san)));
        }
        if !p.won_line_san.is_empty() {
            let w: Vec<&str> = p.won_line_san.split(' ').collect();
            s.push_str(&format!("<p>Winning line: {}</p>\n", esc(&capped(&w))));
        } else if let Some(l) = p.analysis.iter().find(|l| !l.prior) {
            let pv: Vec<&str> = l.raw.split(" pv ").nth(1).unwrap_or("").split(' ').filter(|m| !m.is_empty()).collect();
            let cp = l.raw.split(" score cp ").nth(1).and_then(|r| r.split(' ').next()).and_then(|v| v.parse::<i32>().ok());
            if !pv.is_empty() {
                s.push_str(&format!(
                    "<p>Engine line: {}{}</p>\n",
                    esc(&capped(&pv)),
                    cp.map(|c| format!(" ({c:+}cp)")).unwrap_or_default()
                ));
            }
        }
        let terminal = p.closure.as_deref() == Some("TERMINAL");
        if !e.rows.is_empty() {
            s.push_str("\n<table class=\"moves\">\n<tr><th>Move</th><th>Eval</th><th>Status</th></tr>\n");
            let mut back: Vec<String> = path.to_vec();
            back.push(p.key.clone());
            if back.len() > PATH_MAX {
                back.drain(..back.len() - PATH_MAX);
            }
            let win = Status::win_for(white);
            for r in &e.rows {
                let visited = (!r.outside && path.contains(&r.key)) || r.key == p.key;
                let san = esc(&r.san);
                let cell = if visited || r.blocked || r.outside {
                    san
                } else {
                    format!("<a href=\"/atomicdb/lite/?key={}&path={}{lq}\">{san}</a>", r.key, back.join(","))
                };
                let value = match (r.status, r.mate_plies, r.score) {
                    (s, Some(pl), _) if s.is_closed() && s != Status::Draw => mate_str(pl, s == win),
                    (s, None, _) if s.is_closed() && s != Status::Draw => {
                        crate::format::undistanced_str(r.closure.as_deref() == Some("TB"), s == win).0
                    }
                    (_, _, Some(cp)) => format!("{cp:+}"),
                    _ => "not analysed".into(),
                };
                let mut notes = Vec::new();
                if let Some(b) = r.backed {
                    notes.push(format!("{} {}", if b.light { "walked" } else { "backed" }, b.plies));
                }
                if r.borrowed {
                    notes.push("borrowed".into());
                }
                if r.repetition {
                    notes.push("repetition".into());
                }
                let notes = if notes.is_empty() { String::new() } else { format!("<br><span class=\"small\">{}</span>", notes.join(", ")) };
                let state = match r.status {
                    Status::Unknown => (if r.unexplored { "unexplored" } else { "unsolved" }).to_string(),
                    st => format!("{} {}", st.v1(), crate::format::closure_text(r.closure.as_deref(), r.trust.as_deref())),
                };
                s.push_str(&format!("<tr><td>{cell}</td><td>{value}{notes}</td><td class=\"small\">{}</td></tr>\n", esc(&state)));
            }
            s.push_str(&format!("</table>\n<p class=\"small\">Evals are in centipawns for {stm}. M3 means mate in 3.</p>\n"));
        } else if terminal {
            s.push_str("<p>The game is over in this position.</p>\n");
        } else {
            s.push_str("<p>No moves from here are in AtomicDB yet.</p>\n");
        }
        let in_tree: std::collections::HashSet<&str> = e.rows.iter().map(|r| r.uci.as_str()).collect();
        let off: Vec<String> = e.legal.iter().filter(|m| !in_tree.contains(m.uci.as_str())).map(|m| esc(&m.san)).collect();
        if !off.is_empty() {
            s.push_str(&format!("<p class=\"small\">Not in AtomicDB yet: {}</p>\n", off.join(", ")));
        }
    }
    let fen = if fen_value.is_empty() { e.map(|e| e.pos.fen.clone()).unwrap_or_default() } else { fen_value.to_string() };
    s.push_str(&format!(
        "\n<form method=\"get\" action=\"/atomicdb/lite/\">\n<p>Go to a FEN:<br>\n<input type=\"text\" name=\"fen\" value=\"{}\" autocomplete=\"off\" autocorrect=\"off\" autocapitalize=\"off\" spellcheck=\"false\">\n{}<input type=\"submit\" value=\"Go\"></p>\n</form>\n</body>\n</html>\n",
        esc(&fen),
        if letters { "<input type=\"hidden\" name=\"letters\" value=\"1\">\n" } else { "" }
    ));
    s
}
