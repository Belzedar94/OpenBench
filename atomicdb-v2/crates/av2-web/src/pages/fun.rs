//! v1 fun side quests (`funquests/views.py`): `fun/`, `fun/alice-atomic/`
//! and `fun/tictactoedb/`.  All three are static pages that hand out their
//! scripts (v1 `atomicdb/static/atomicdb/funquests/`, unchanged).  A game's
//! page (`fun/alice-atomic/play/<token>/`) is the Alice Atomic page with the
//! token filled in ([`alice_game`]), or [`alice_missing`] for an unknown one;
//! its API is `server/alice.rs`.

use super::{Page, html};
use crate::pages::shell::Meta;
use leptos::prelude::*;

const STATIC: &str = "/static/atomicdb/funquests/";

fn css(v: &str) -> String {
    format!("<link rel=\"stylesheet\" href=\"{STATIC}funquests.css{v}\">\n")
}

/// v1 `funquests.views.QUESTS`.
const QUESTS: [(&str, &str, bool, &str); 2] = [
    (
        "Alice Atomic",
        "/atomicdb/fun/alice-atomic/",
        false,
        "Atomic chess on two boards. Every move sends the piece through the looking glass to the other board, and a capturing piece explodes over there. Play the computer or send a link to a friend.",
    ),
    (
        "TicTacToeDB",
        "/atomicdb/fun/tictactoedb/",
        true,
        "Tic-tac-toe, solved. Every move shows whether it wins, draws or loses with best play, and how fast.",
    ),
];

/// `fun/` (funquests/index.html).  `v` is the `?v=<static version>` suffix.
pub fn index(v: &str) -> Page {
    let body = html(|| {
        let cards = QUESTS
            .iter()
            .map(|(title, url, ttt, blurb)| {
                let art = if *ttt {
                    view! {
                        <span class="fq-card-art" aria-hidden="true"><span class="fq-ttt-mini"><span>"X"</span><span></span><span>"O"</span><span></span><span>"X"</span><span></span><span>"O"</span><span></span><span>"X"</span></span></span>
                    }
                    .into_any()
                } else {
                    view! { <span class="fq-card-art" aria-hidden="true"><span class="fq-mini fq-mini-a"></span><span class="fq-mini fq-mini-b"></span></span> }.into_any()
                };
                view! {
                    <li class="fq-card">
                        <a class="fq-card-link" href=*url>
                            {art}" "
                            <span class="fq-card-body">
                                <strong>{*title}</strong>" "
                                <span class="dim">{*blurb}</span>
                            </span>
                        </a>
                    </li>
                }
            })
            .collect_view();
        view! {
            <h2 style="margin-top:0">"Fun side quests"</h2>
            <p class="dim fq-intro">"A break from solving: small games to play right here in the browser."</p>
            <ul class="fq-list">{cards}</ul>
        }
    });
    Page {
        meta: Meta {
            title: "Fun side quests \u{b7} AtomicDB".into(),
            description: Some(
                "Fun side quests on AtomicDB: small games to play in the browser, from an atomic chess variant to a solved tic-tac-toe."
                    .into(),
            ),
            extra_head: css(v),
            ..Default::default()
        },
        main_class: "",
        body,
        scripts: vec![],
    }
}

/// `fun/tictactoedb/` (funquests/tictactoedb.html).
pub fn tictactoedb(v: &str) -> Page {
    let body = html(|| {
        view! {
            <p class="fq-crumbs"><a href="/atomicdb/fun/">"Fun side quests"</a>" /"</p>
            <h2 style="margin-top:0">"TicTacToeDB"</h2>
            <p class="dim fq-intro">"Tic-tac-toe, solved: all "<span id="ttt-count">"5,478"</span>" positions, worked out in your browser. Click a square to play it."</p>
            <div id="ttt-app" class="ttt-layout">
                <div class="ttt-main">
                    <div class="ttt-board" id="ttt-board" role="grid" aria-label="Board"></div>
                    <div class="ttt-actions">
                        <button type="button" class="aa-btn" id="ttt-back" disabled>"Back"</button>" "
                        <button type="button" class="aa-btn" id="ttt-reset" disabled>"Reset"</button>
                    </div>
                </div>
                <aside class="ttt-side">
                    <p class="ttt-status" id="ttt-status" aria-live="polite"></p>
                    <ol class="ttt-list" id="ttt-list" aria-label="Moves, best first"></ol>
                    <ol class="ttt-history" id="ttt-history" aria-label="Moves played"></ol>
                    <p class="dim ttt-legend"><strong>"W3"</strong>": the player to move wins, and the game ends 3 moves from now. "
                        <strong>"D"</strong>": draw. "<strong>"L4"</strong>": a loss in 4 moves, holding out as long as possible. The outlined squares are the best moves. Squares are named like a chessboard: a1 is bottom left."</p>
                </aside>
            </div>
            <noscript><p>"This page needs JavaScript."</p></noscript>
        }
    });
    Page {
        meta: Meta {
            title: "TicTacToeDB \u{b7} AtomicDB".into(),
            description: Some("TicTacToeDB: tic-tac-toe, solved. Every move shows whether it wins, draws or loses with best play, and how many moves until the game ends.".into()),
            extra_head: format!("{}<script src=\"{STATIC}tictactoedb.js{v}\" defer></script>\n", css(v)),
            ..Default::default()
        },
        main_class: "",
        body,
        scripts: vec![],
    }
}

/// `fun/alice-atomic/` (funquests/alice_atomic.html with no token).  The
/// game script reads the CSRF token from `data-csrf`, filled in by the
/// shell's script (decision W2).
pub fn alice(v: &str) -> Page {
    alice_page(v, "")
}

/// `fun/alice-atomic/play/<token>/`: the same page for one side of a game
/// between two people (v1 `alice_game_page`): the token in `data-token`, the
/// setup cards hidden, and kept out of search engines.
pub fn alice_game(v: &str, token: &str) -> Page {
    alice_page(v, token)
}

/// `alice_missing.html`: a link that leads to no game (404).
pub fn alice_missing() -> Page {
    let body = html(|| {
        view! {
            <h2 style="margin-top:0">"Game not found"</h2>
            <p>"This link does not lead to an Alice Atomic game. Check that it was copied whole, or "<a href="/atomicdb/fun/alice-atomic/">"start a new game"</a>"."</p>
        }
    });
    Page { meta: Meta { title: "Game not found \u{b7} AtomicDB".into(), ..Default::default() }, main_class: "", body, scripts: vec![] }
}

fn alice_page(v: &str, token: &str) -> Page {
    let v = v.to_string();
    let token = token.to_string();
    let robots = if token.is_empty() { "" } else { "<meta name=\"robots\" content=\"noindex, nofollow\">\n" };
    let head = format!(
        "{robots}{}<script src=\"{STATIC}alice_atomic.js{v}\" defer></script>\n<script src=\"{STATIC}alice_atomic_ui.js{v}\" defer></script>\n",
        css(&v)
    );
    let body = html(move || {
        view! {
            <p class="fq-crumbs"><a href="/atomicdb/fun/">"Fun side quests"</a>" /"</p>
            <h2 style="margin-top:0">"Alice Atomic"</h2>
            <div id="alice-app" data-token=token.clone() data-api="/atomicdb/fun/alice-atomic/api/" data-home="/atomicdb/fun/alice-atomic/" data-csrf=""
                data-pieces="/static/atomicdb/pieces/" data-rules-url=format!("{STATIC}alice_atomic.js{v}") data-ai-url=format!("{STATIC}alice_atomic_ai.js{v}")>
                <p class="aa-error" id="aa-error" role="alert" hidden></p>
                <section class="aa-setup" id="aa-setup" hidden=!token.is_empty()>
                    <div class="aa-setup-card">
                        <h3>"Play the computer"</h3>
                        <p class="dim">"It thinks for about a second a move, in your browser."</p>
                        <label>"Your colour "
                            <select id="aa-ai-color">
                                <option value="white">"White"</option>
                                <option value="black">"Black"</option>
                                <option value="random">"Random"</option>
                            </select>
                        </label>" "
                        <button type="button" class="aa-btn aa-btn-primary" id="aa-ai-start">"Start"</button>
                    </div>
                    <div class="aa-setup-card">
                        <h3>"Play a friend"</h3>
                        <p class="dim">"You get your own private link and one to send to your friend. No account needed."</p>
                        <label>"Your colour "
                            <select id="aa-friend-color">
                                <option value="white">"White"</option>
                                <option value="black">"Black"</option>
                                <option value="random">"Random"</option>
                            </select>
                        </label>" "
                        <button type="button" class="aa-btn aa-btn-primary" id="aa-friend-create">"Create game"</button>
                        <div id="aa-friend-result" hidden></div>
                    </div>
                </section>
                <section class="aa-game" id="aa-game" hidden>
                    <div class="aa-invite" id="aa-invite" hidden>
                        <p><strong>"Send this link to your opponent."</strong>" The game starts when they open it. Keep the address of this page: it is your own way back into the game."</p>
                        <div class="aa-invite-row">
                            <input type="text" id="aa-invite-url" readonly aria-label="Link for your opponent"/>" "
                            <button type="button" class="aa-btn" id="aa-invite-copy">"Copy"</button>
                        </div>
                    </div>
                    <div class="aa-banner" id="aa-banner" role="status" hidden></div>
                    <div class="aa-layout">
                        <div class="aa-boards">
                            <div class="aa-player" id="aa-player-top"></div>
                            <div class="aa-board-pair" id="aa-board-pair">
                                <figure class="aa-board-wrap">
                                    <figcaption id="aa-caption-a">"Board A"</figcaption>
                                    <div class="aa-board" id="aa-board-a" role="grid" aria-label="Board A"></div>
                                </figure>
                                <figure class="aa-board-wrap" id="aa-board-wrap-b">
                                    <figcaption>"Board B"</figcaption>
                                    <div class="aa-board" id="aa-board-b" role="grid" aria-label="Board B"></div>
                                </figure>
                            </div>
                            <div class="aa-player" id="aa-player-bottom"></div>
                            <div class="aa-promo" id="aa-promo" hidden></div>
                        </div>
                        <aside class="aa-side">
                            <p class="aa-status" id="aa-status" aria-live="polite"></p>
                            <ol class="aa-moves" id="aa-moves" aria-label="Moves"></ol>
                            <div class="aa-actions">
                                <button type="button" class="aa-btn" id="aa-flip">"Flip boards"</button>" "
                                <button type="button" class="aa-btn" id="aa-view" aria-pressed="false" title="Show both boards on one board, or side by side">"One board"</button>" "
                                <button type="button" class="aa-btn" id="aa-focus" hidden title="Choose which board is drawn solid in the one-board view">"Focus board B"</button>" "
                                <button type="button" class="aa-btn" id="aa-draw" hidden>"Offer draw"</button>" "
                                <button type="button" class="aa-btn aa-btn-primary" id="aa-draw-accept" hidden>"Accept draw"</button>" "
                                <button type="button" class="aa-btn" id="aa-draw-decline" hidden>"Decline draw"</button>" "
                                <button type="button" class="aa-btn aa-btn-danger" id="aa-resign">"Resign"</button>" "
                                <button type="button" class="aa-btn" id="aa-new">"New game"</button>
                            </div>
                            <p class="dim aa-legend">"Moves are written as the board letter and the move: "<code>"Ae2e4"</code>" is the pawn on e2 of board A going to e4."</p>
                            <p class="dim aa-legend" id="aa-legend-two">"Dots show where the selected piece can go; a faint ring on the other board shows where it will land, and pieces a capture would blow up turn red (deep red for the capture you point at)."</p>
                            <p class="dim aa-legend" id="aa-legend-one" hidden>"One board: no square is ever taken on both boards, so both fit on one. Pieces on the board out of focus are faint, with its letter ("<span class="aa-legend-badge">"B"</span>"); the focus button swaps which board is drawn solid. The letter on a move dot is the board the piece lands on, and pieces a capture would blow up turn red (deep red for the capture you point at)."</p>
                        </aside>
                    </div>
                </section>
            </div>
            <section class="aa-rules" id="rules">
                <h3>"The rules"</h3>
                <ul>
                    <li><strong>"Two boards."</strong>" Board A starts with the usual chess position; board B starts empty. White moves first."</li>
                    <li><strong>"Through the looking glass."</strong>" A piece moves on the board it stands on, following the normal chess moves of that board; only pieces on that same board get in its way. A move to an empty square also needs that square to be empty on the other board. After the move the piece passes through to that square of the other board. Because every piece arrives on a square that is empty on both boards, a square is never occupied on both boards at once."</li>
                    <li><strong>"Capture here, explode there."</strong>" A capture removes the captured piece from the board where the move is made. The capturing piece then passes through to the same square of the other board (always empty: no square is occupied on both boards) and explodes there: the capturing piece and every piece except pawns on the eight squares around it are removed from that other board. Nothing explodes on the board where the capture was made. Kings cannot capture."</li>
                    <li><strong>"No en passant."</strong>" There is no en passant in Alice Atomic, as is usual in Alice chess. A pawn may make its double step from its starting square when both squares in front of it are empty on both boards, and it then passes through to the other board like any other move."</li>
                    <li><strong>"Promotion"</strong>" works as usual. A promotion passes through to the other board like any move; a capturing promotion explodes there."</li>
                    <li><strong>"Castling."</strong>" King and rook must not have moved, the squares between them must be empty, and the king must not be in check on its square, on the square it crosses or on the square it lands on, all on their board (see Check). The squares where the king and the rook land must also be empty on the other board, and both pass through to it."</li>
                    <li><strong>"Check."</strong>" A king is in check when an enemy piece on the same board attacks it, unless the attacker's own king stands next to that square on the other board: the capture would explode there and take that king too, so it cannot be made. Standing next to the enemy king on the same board gives no protection. You may not leave your king in check, and you may not make a capture that blows up your own king."</li>
                    <li><strong>"Winning."</strong>" Blowing up the enemy king wins at once, even if your own king is left attacked. Checkmate also wins."</li>
                    <li><strong>"Draws."</strong>" Stalemate, the same position three times with the same player to move, fifty moves by each side without a capture or a pawn move, or a draw agreed between the players."</li>
                </ul>
            </section>
        }
    });
    Page {
        meta: Meta {
            title: "Alice Atomic \u{b7} AtomicDB".into(),
            description: Some("Alice Atomic: atomic chess on two boards. Every move passes through to the other board, and a capturing piece explodes over there. Play the computer or a friend in the browser.".into()),
            extra_head: head,
            ..Default::default()
        },
        main_class: "",
        body,
        scripts: vec![],
    }
}
