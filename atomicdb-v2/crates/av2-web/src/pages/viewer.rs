//! The signed-in parts of the explorer (v1 explore.html under `viewer`):
//! the depth slider of the request button (`depth.context`), the
//! move-to-front and withdraw controls of the visitor's own request
//! (`live_request.bump_control` / `withdraw_control`), the receipt of what
//! a queue button just did (`views._queue_receipt`), and the multi-select
//! bar under the move table (`multi_request`, `depth.bar_context`).
//!
//! These differ by account, so a signed-in visitor gets an explorer
//! rendered for the account (one cache entry per account and URL), and the
//! anonymous copy stays shared.

use crate::format::{human, thousands};
use crate::islands::request::{DepthProps, Rung};
use crate::read::{OwnRequest, ViewerExplorer};
use leptos::prelude::*;

/// v1 `ingest.REQUEST_BUDGET_LADDER`.
pub const LADDER: [u64; 4] = [64_000_000, 128_000_000, 512_000_000, 2_000_000_000];
/// `av2_queue::consts::SMALL_FIRST_NODES`, the smallest search one can pick.
pub const SMALL: u64 = 8_000_000;
/// v1 `ingest.SUBTREE_REQUEST_NODES`: the slider's last stop travels as the
/// old 10B rung.
pub const SUBTREE_REQUEST_NODES: u64 = 10_000_000_000;
/// v1 `views.MULTI_REQUEST_CAP`.
pub const MULTI_REQUEST_CAP: u32 = 64;
/// The deepest search several moves can be asked for at once (math_god,
/// 31-Dec-2026): the menu remembers its choice, and 64 searches of 2B in one
/// click were never meant.  2B is asked for on a position's own page.
pub const MULTI_REQUEST_NODES: u64 = 512_000_000;

/// v1 `depth.short_nodes`.
pub fn short_nodes(n: u64) -> String {
    for (size, suffix) in [(1_000_000_000, "B"), (1_000_000, "M")] {
        if n >= size && n.is_multiple_of(size) {
            return format!("{}{suffix}", n / size);
        }
    }
    crate::format::thousands(n)
}

/// v1 `depth.context`: the stops of the slider, or `None` (no slider: the
/// visitor may not choose, the position is closed, or its ladder is spent).
/// `due` is the rung the button buys by default, `completed_max` the deepest
/// search this position completed (`ingest.request_ladder_state`).
pub fn depth_props(v: &ViewerExplorer, open: bool, subtree_cap: u32) -> Option<DepthProps> {
    if !open || !v.may_choose {
        return None;
    }
    if v.completed_max.is_some_and(|c| c >= LADDER[LADDER.len() - 1]) {
        return None;
    }
    // 8M can be picked where nobody searched yet, also where the button buys 64M.
    let small = (v.due < LADDER[0] || v.small && v.completed_max.is_none()).then_some(SMALL);
    let mut rungs: Vec<Rung> = small
        .into_iter()
        .chain(LADDER.into_iter().filter(|&r| r >= v.due))
        .map(|r| Rung { nodes: r, label: human(r), unit: "nodes".into(), subtree: false, confirm: String::new() })
        .collect();
    let search = short_nodes(LADDER[0]);
    rungs.push(Rung {
        nodes: SUBTREE_REQUEST_NODES,
        label: format!("{subtree_cap}\u{d7}{search}"),
        unit: "spread over the lines below this position".into(),
        subtree: true,
        confirm: format!("This queues up to {subtree_cap} searches of {search} below this position. Sure?"),
    });
    let start = rungs.iter().position(|r| r.nodes == v.due).unwrap_or(0);
    Some(DepthProps { rungs, start, default_label: human(v.due), spent_label: v.completed_max.map(human).unwrap_or_default() })
}

fn hidden_back(back: &str) -> impl IntoView + use<> {
    view! { <input type="hidden" name="back" value=back.to_string()/> }
}

fn csrf() -> impl IntoView {
    view! { <input type="hidden" name="csrfmiddlewaretoken" value=""/> }
}

/// The move-to-front / withdraw row of the visitor's own PENDING request
/// (withdraw only for who asked first; move to front only when it can move; the place when
/// the live line does not already say it).
pub fn own_request_row(own: &OwnRequest, back: &str) -> AnyView {
    let place = own.place.map(|p| {
        view! {
            <span class="dim">"Your request here is "
                <span title="Place in the visitor queue: how many requests are served before this one">{format!("#{p}")}</span>
                " in the visitor queue"</span>
        }
    });
    let sep = if own.place.is_some() { " \u{b7} " } else { "" };
    let wait = own.pace.map(|(started, waiting)| {
        view! { <span class="dim">{format!("{sep}{} of your requests started in the last hour, {} wait", thousands(started), thousands(waiting))}</span>" " }
    });
    let bump = own.can_move.then(|| {
        view! {
            <form class="queue-bump" method="post" action=format!("/atomicdb/queue/bump/{}/", own.task_id)>{csrf()}
                {hidden_back(back)}
                <button type="submit" title="Serve this one first out of everything you have waiting. It takes the place your own first request already held, so nobody else loses a place.">"Move to front"</button>
            </form>
        }
    });
    let withdraw = (!own.joined).then(|| {
        let tip = if own.backers > 0 {
            "Take your name off this request. Other people asked for the same position, so it stays in the queue under them."
        } else {
            "Take this request out of the queue. Nothing has been spent on it yet, and you can put it back."
        };
        view! {
            <form class="queue-cancel" method="post" action=format!("/atomicdb/queue/cancel/{}/", own.task_id)>{csrf()}
                {hidden_back(back)}
                <button type="submit" title=tip>"Withdraw"</button>
            </form>
        }
    });
    view! { <div class="livereq">{place}{wait}{bump}{withdraw}</div> }.into_any()
}

/// v1's queue receipt with its undo, on the page the click came back to.
pub fn receipt(text: &str, undo: Option<&str>, back: &str) -> AnyView {
    let form = undo.map(|id| {
        view! {
            <form method="post" action=format!("/atomicdb/queue/cancel/{id}/")>{csrf()}
                {hidden_back(back)}
                <input type="hidden" name="undo" value="1"/>
                <button type="submit">"Undo"</button>
            </form>
        }
    });
    view! { <div class="queue-receipt">{text.to_string()}" "{form}</div> }.into_any()
}

/// The multi-select bar under the move table (v1 `{% if multi_request %}`):
/// hidden until `multiselect.js` finds a box to tick.  `solved`: shown only in a browser with "Tick moves: Always".
pub fn multi_bar(key: &str, fen: &str, viewer: Option<&ViewerExplorer>, solved: bool) -> AnyView {
    let rungs = viewer.filter(|v| v.may_choose).map(|v| {
        let options = v.small.then_some(SMALL).into_iter().chain(LADDER).filter(|&n| n <= MULTI_REQUEST_NODES).map(|n| view! { <option value=n.to_string()>{short_nodes(n)}</option> }).collect_view();
        view! {
            <span class="pvlinechoice"><label class="pvlinelab" for="msdepth">"depth"</label>
                <select id="msdepth" class="pvline" autocomplete="off"
                    title="The depth for every ticked move. A depth is a target: a move already searched that deep is skipped, and every other move gets exactly that depth">
                    <option value="">"each move's next rung"</option>{options}
                </select></span>
        }
    });
    view! {
        <div class="reqrow" id="msbar" data-cap=MULTI_REQUEST_CAP.to_string() data-key=key.to_string() data-fen=fen.to_string()
            data-solved=solved.then_some("1")
            style="display:none">
            <button type="button" class="reqbtn go" id="msreq" disabled>"Request 0 selected"</button>" "
            {rungs}" "
            <span class="ms-picks">
                <button type="button" class="reqbtn ghost" id="msall" title="Ticks every move shown in the table (Ctrl+A or Cmd+A)">"Select all"</button>" "
                <button type="button" class="reqbtn ghost" id="msnew" style="display:none"
                    title=format!("Ticks every move no engine has searched yet and every reply not in the tree, folded rows included, up to {MULTI_REQUEST_CAP} per click")>"Select unanalysed"</button>" "
                <button type="button" class="reqbtn ghost" id="msunconf" style="display:none" title="Ticks every move marked unconfirmed mate or unconfirmed win, so one request searches them all again">"Select unconfirmed"</button>" "
                <button type="button" class="reqbtn ghost" id="msclear" disabled>"Clear"</button>
            </span>" "
            <button type="button" class="reqbtn ghost" id="msline" disabled
                title="From each ticked move, goes down the line that its eval comes from and finds the Black replies that no engine has searched. The first click counts them, the second click requests them">"Replies down the line"</button>" "
            <span class="dim" id="msnote" style="font-size:.8rem"></span>" "
            <span class="reqnote" id="msdone" hidden></span>
        </div>
    }
    .into_any()
}

/// Follow the position, or stop (Max, 27-Dec-2026), next to its opening.
pub(super) fn follow_button(key: &str, play: &str, back: &str, following: bool) -> impl IntoView + use<> {
    let (star, word, title) = if following {
        ("\u{2605}", " Following", "Stop following this position")
    } else {
        ("\u{2606}", " Follow", "The bell tells you when its eval jumps or it is solved")
    };
    view! {
        <form class="follow" method="post" action=format!("/atomicdb/follow/{key}/")>
            <input type="hidden" name="csrfmiddlewaretoken" value=""/>
            <input type="hidden" name="on" value=if following { "0" } else { "1" }/>
            <input type="hidden" name="play" value=play.to_string()/>
            <input type="hidden" name="back" value=back.to_string()/>
            <button type="submit" class=if following { "reqbtn on" } else { "reqbtn" } title=title>{star}<span class="follow-word">{word}</span></button>
        </form>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_stops_like_v1() {
        let mut v = ViewerExplorer { may_choose: true, due: 512_000_000, completed_max: Some(128_000_000), ..Default::default() };
        let d = depth_props(&v, true, 78).unwrap();
        let labels: Vec<_> = d.rungs.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, ["512.0M", "2.00B", "78\u{d7}64M"]);
        assert!(d.rungs[2].subtree && d.rungs[2].nodes == SUBTREE_REQUEST_NODES);
        assert_eq!(d.rungs[2].confirm, "This queues up to 78 searches of 64M below this position. Sure?");
        let small = depth_props(&ViewerExplorer { due: 8_000_000, completed_max: None, ..v.clone() }, true, 78).unwrap();
        assert_eq!((small.rungs.len(), small.start, small.rungs[0].nodes, small.default_label.as_str()), (6, 0, 8_000_000, "8.0M"));
        // More pieces: the button buys 64M, and 8M is one stop below.
        let mut many = ViewerExplorer { due: 64_000_000, completed_max: None, small: true, ..v.clone() };
        let d8 = depth_props(&many, true, 78).unwrap();
        assert_eq!((d8.rungs.len(), d8.start, d8.rungs[0].nodes, d8.default_label.as_str()), (6, 1, 8_000_000, "64.0M"));
        assert_eq!((d8.title(0).as_str(), d8.title(1).as_str()), ("8.0M nodes", "64.0M nodes"));
        let bar = multi_bar("k", "f", Some(&many), false).to_html();
        assert!(bar.contains("<option value=\"8000000\">8M<") && bar.contains(">512M<") && !bar.contains("2B"));
        many.completed_max = Some(8_000_000);
        let d8 = depth_props(&many, true, 78).unwrap();
        assert_eq!((d8.rungs.len(), d8.start, d8.rungs[0].nodes), (5, 0, 64_000_000), "searched at 8M");
        many.small = false;
        assert!(!multi_bar("k", "f", Some(&many), false).to_html().contains("\"8000000\""));
        assert_eq!((d.default_label.as_str(), d.spent_label.as_str()), ("512.0M", "128.0M"));
        assert!(depth_props(&v, false, 78).is_none(), "closed position");
        v.completed_max = Some(2_000_000_000);
        assert!(depth_props(&v, true, 78).is_none(), "ladder spent");
        v.completed_max = None;
        v.may_choose = false;
        assert!(depth_props(&v, true, 78).is_none());
        assert_eq!(short_nodes(128_000_000), "128M");
        assert_eq!(short_nodes(2_000_000_000), "2B");
        assert_eq!(short_nodes(1_500), "1,500");
    }
}
