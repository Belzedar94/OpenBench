//! `proof/<key>/`: click through an uploaded proof on a board (math_god and
//! jean_heibig, 31-Dec-2026): the winner's move, then every reply with the
//! moves that are left after it.  `assets/proof-walk.js` asks
//! `proof/<key>/look/` for each position; nothing goes into the tree.

use super::{Page, html};
use crate::pages::shell::Meta;
use crate::read::{ProofHead, ProofSeen};
use leptos::prelude::*;

/// The page of one proof; `play`: the moves to begin after.
pub fn one(key: &str, h: &ProofHead, play: &str) -> Page {
    let (key, size) = (key.to_string(), crate::format::thousands(h.positions));
    let who = if h.white_wins { "White wins" } else { "Black wins" };
    let what = if h.tables { who.to_string() } else { format!("{who} in {}", h.moves) };
    let meta = Meta {
        title: format!("{what}: the proof \u{b7} AtomicDB"),
        description: Some(format!("Every reply, and the move that wins against it: a proof of {size} positions.")),
        ..Default::default()
    };
    let scripts = if h.closed.is_none() { vec!["proof-walk.js"] } else { vec![] };
    let (h, play) = (h.clone(), play.to_string());
    let body = html(move || {
        let head = view! {
            <div class="eg-head"><a href=format!("/atomicdb/explore/{key}/")>"The position"</a><h1>"Proof"</h1>
                <span class="dim">{format!("{size} positions")}</span></div>
        };
        if let Some(why) = h.closed {
            let file = format!("/atomicdb/api/proof?key={key}");
            return view! {
                {head}
                <p>{why}" You can "<a href=file download="">"download it"</a>"."</p>
            }
            .into_any();
        }
        view! {
            {head}
            <div class="eg" id="proof" data-key=key data-play=play data-fen=h.fen data-white=h.white_wins.then_some("") data-tables=h.tables.then_some("")>
                <div>
                    <div class="eg-board" role="application" aria-label="Board: click a man, then the square it goes to"></div>
                    <p class="eg-under"><span class="pw-keys">"\u{2190} and \u{2192} go through the line"</span>
                        <button type="button" class="reqbtn ghost" id="proof-start">"Start"</button>
                        <button type="button" class="reqbtn ghost" id="proof-back">"Take back"</button></p>
                </div>
                <div class="eg-side">
                    <p class="eg-say" role="status">"\u{a0}"</p>
                    <p class="pw-line"></p>
                    <h2 class="pw-what">"\u{a0}"</h2>
                    <ul class="eg-moves pw-moves"></ul>
                </div>
            </div>
            <noscript><p>"The board needs JavaScript."</p></noscript>
        }
        .into_any()
    });
    Page { meta, main_class: "", body, scripts }
}

/// The answer of `proof/<key>/look/`.
pub fn look_json(v: &ProofSeen) -> serde_json::Value {
    let moves: Vec<_> = v.moves.iter().map(|m| serde_json::json!([m.uci, m.san, m.length])).collect();
    serde_json::json!({"fen": v.fen, "winner": v.winner_to_move, "length": v.length, "table": v.table, "line": v.line, "moves": moves})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_proof_has_no_board() {
        let h = ProofHead {
            fen: "8/8/8/8/8/8/8/8 w - - 0 1".into(),
            white_wins: true,
            moves: 16,
            tables: false,
            positions: 19_000,
            closed: None,
        };
        let small = one("ab", &h, "e2e4");
        assert!(small.meta.title.starts_with("White wins in 16") && small.body.contains("19,000 positions"), "{}", small.body);
        assert!(small.body.contains("data-play=\"e2e4\"") && small.scripts == ["proof-walk.js"], "{}", small.body);
        let large =
            one("ab", &ProofHead { closed: Some("This proof is too large to open here."), white_wins: false, tables: true, ..h }, "");
        assert!(large.body.contains("too large") && large.body.contains("api/proof?key=ab") && large.scripts.is_empty(), "{}", large.body);
        assert!(large.meta.title.starts_with("Black wins:"), "{}", large.meta.title);
    }
}
