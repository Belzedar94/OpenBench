//! The one row of every list of lines (Max, 28-Dec-2026): a flat card with
//! the board, the name in white, the moves under it, and below them whatever
//! the page has to say, across the whole width.  Campaigns, followed lines,
//! milestones, queue batches and openings all use it.

use super::milestones::mini_board;
use leptos::prelude::*;

/// The position a row is about.
#[derive(Default)]
pub(super) struct Line {
    /// The row's `id`, for a link to it.
    pub id: Option<String>,
    pub href: String,
    pub name: String,
    /// The moves under the name; left out when they are the name.
    pub moves: String,
    /// What the pointer shows.
    pub title: String,
    pub fen: Option<String>,
    /// The board is drawn when the row is near the screen (a list of
    /// hundreds): the page adds [`BOARDS_JS`].
    pub lazy: bool,
    /// Set in under the row above.
    pub reply: bool,
}

/// `tag` goes beside the name, `side` at the right end, `under` below.
pub(super) fn line_row(line: Line, tag: Option<AnyView>, side: Option<AnyView>, under: AnyView) -> AnyView {
    let board = match line.fen.as_deref() {
        Some(fen) if line.lazy => {
            let men = fen.split(' ').next().unwrap_or_default().to_string();
            view! { <span class="mini-board" aria-hidden="true" data-men=men></span> }.into_any()
        }
        fen => mini_board(fen.unwrap_or_default()).into_any(),
    };
    let moves = (!line.moves.is_empty() && line.moves != line.name).then(|| view! { <p class="line-moves">{line.moves}</p> });
    let title = (!line.title.is_empty()).then_some(line.title);
    view! {
        <li class=if line.reply { "line-row reply" } else { "line-row" } id=line.id title=title>
            <a class="line-board" href=line.href.clone() tabindex="-1" aria-hidden="true">{board}</a>
            <div class="line-main">
                <p class="line-top"><a class="line-name" href=line.href>{line.name}</a>{tag}</p>
                {moves}
            </div>
            {side.map(|s| view! { <div class="line-side">{s}</div> })}
            <div class="line-under">{under}</div>
        </li>
    }
    .into_any()
}

/// A share of something done, as a bar and its words (the first in bold).
pub(super) fn bar(percent: f64, aria: &'static str, strong: String, words: String) -> AnyView {
    let percent = format!("{percent:.1}");
    view! {
        <div class="line-progress">
            <div class="line-bar" role="progressbar" aria-valuemin="0" aria-valuemax="100" aria-valuenow=percent.clone() aria-label=aria>
                <span style=format!("width:{percent}%")></span>
            </div>
            <span class="line-share"><strong>{strong}</strong>{words}</span>
        </div>
    }
    .into_any()
}

/// Draws the boards of the lazy rows as they come near the screen.
pub(super) const BOARDS_JS: &str = r##"(function () {
  function draw(b) {
    var out = "";
    b.dataset.men.split("/").forEach(function (rank, r) {
      var col = 1;
      rank.split("").forEach(function (c) {
        if (c >= "1" && c <= "8") { col += +c; return; }
        if (!/[a-z]/i.test(c)) return;
        var up = c.toUpperCase();
        out += '<img src="/static/atomicdb/pieces/' + (c === up ? "w" : "b") + up + '.svg" alt="" style="grid-area:' + (r + 1) + "/" + col + '">';
        col += 1;
      });
    });
    b.innerHTML = out;
  }
  var boards = document.querySelectorAll(".mini-board[data-men]");
  if (!window.IntersectionObserver) { boards.forEach(draw); return; }
  var io = new IntersectionObserver(function (seen) {
    seen.forEach(function (e) {
      if (e.isIntersecting) { io.unobserve(e.target); draw(e.target); }
    });
  }, { rootMargin: "400px" });
  boards.forEach(function (b) { io.observe(b); });
}());"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_has_its_board_name_moves_and_the_rest() {
        let line = |lazy, moves: &str| Line {
            href: "/x/".into(),
            name: "Nf3".into(),
            moves: moves.into(),
            fen: Some("4k3/8/8/8/8/8/8/4K3 w - - 0 1".into()),
            lazy,
            ..Default::default()
        };
        let row = line_row(line(false, "1. Nf3"), None, None, bar(12.34, "Done", "12.3%".into(), " solved".into())).to_html();
        assert!(row.contains("bK.svg") && row.contains(">Nf3</a>") && row.contains("1. Nf3</p>"), "{row}");
        assert!(row.contains("width:12.3%") && !row.contains("line-side"), "{row}");
        // The name says the moves already; the board waits for the script.
        let row = line_row(line(true, "Nf3"), None, None, ().into_any()).to_html();
        assert!(!row.contains("line-moves") && !row.contains(".svg") && row.contains(r#"data-men="4k3/8/8/8/8/8/8/4K3""#), "{row}");
    }
}
