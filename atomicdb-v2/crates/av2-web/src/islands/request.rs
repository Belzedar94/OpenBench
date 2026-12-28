//! The explorer's request row and live request line (v1 explore.html, the
//! request script, lines 333-781).
//!
//! Server side: the buttons, the hidden note and the live line, as v1 draws
//! them.  In the browser: the three POSTs (`request/`, `request-unexplored/`,
//! `pv-verify/`) with v1's texts for every answer, the retry on a busy
//! server, the watch on `api/query` that reloads when the analysis lands,
//! the live line polled from `api/live-request/` and the cascade line from
//! `api/frontier/`, and the depth slider of the accounts that may choose a
//! rung (v1 `depth.context`): its stop goes out as `budget`, the last stop
//! (the searches below the position) after a confirmation, with
//! `confirm=1`; index 0 sends nothing, so the POST is v1's default click.

use leptos::prelude::*;
use serde::{Deserialize, Serialize};

/// One stop of the depth slider (v1 `depth_rungs`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rung {
    pub nodes: u64,
    pub label: String,
    pub unit: String,
    pub subtree: bool,
    #[serde(default)]
    pub confirm: String,
}

/// The depth slider (v1 `depth_rungs`, `depth_default_label`,
/// `depth_spent_label`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepthProps {
    pub rungs: Vec<Rung>,
    pub default_label: String,
    pub spent_label: String,
}

impl DepthProps {
    /// The slider's tooltip for stop `i` (v1: label, unit, and what this
    /// position was already searched to).
    pub fn title(&self, i: usize) -> String {
        let (label, unit) = match (i, self.rungs.get(i)) {
            (0, _) | (_, None) => (self.default_label.clone(), "nodes".to_string()),
            (_, Some(r)) => (r.label.clone(), r.unit.clone()),
        };
        if self.spent_label.is_empty() {
            format!("{label} {unit}")
        } else {
            format!("{label} {unit} \u{b7} already searched to {}", self.spent_label)
        }
    }
}

/// What the row shows and sends (v1 explore context).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestProps {
    pub key: String,
    pub fen: String,
    pub visits: u64,
    pub status: String,
    /// v1 `frontier_exhausted`.
    pub exhausted: bool,
    /// v1 `request_due_label`.
    pub due_label: String,
    /// v1 `request_due_nodes` (sent as `expect`).
    pub due_nodes: u64,
    pub subtree_cap: u32,
    pub unexplored: u32,
    /// "Verify PV" is offered (v1 `pv_verify_plies`).
    pub pv_verify: bool,
    /// v1 `pv_verify_lines`, shown as a choice only with more than one.
    pub pv_lines: Vec<(u32, String)>,
    /// `(number, centipawns behind the first line)` of those lines.
    #[serde(default)]
    pub pv_losses: Vec<(u32, i64)>,
    /// The live line as the server rendered it: `(text, chip)`.
    pub live: Option<(String, String)>,
    /// The depth slider, for an account that may choose a rung.
    #[serde(default)]
    pub depth: Option<DepthProps>,
    /// A position proven lost for its side to move (seaside_cliff,
    /// 2-Dec-2026): the row offers only "Request N unanalysed", which
    /// searches the defences no engine has looked at so each gets its mate
    /// distance.  No request of the position itself, no PV walk, no slider.
    #[serde(default)]
    pub unexplored_only: bool,
    /// The account's default for "Request N unanalysed" (seaside_cliff,
    /// 9-Dec-2026): the button asks for at most this many replies and says
    /// so; `None` asks for all of them, as before.
    #[serde(default)]
    pub unanalysed_limit: Option<u32>,
    /// Replies "Add all replies" would put in the tree, 0 for no button
    /// (Black to move, signed in).
    #[serde(default)]
    pub add_missing: usize,
    /// "Upload a proof" is in "Advanced" too.
    pub proof: bool,
    /// "Sweep line" (`line-sweep.js`).
    #[serde(default)]
    pub sweep: bool,
}

/// The N of "Request N unanalysed": every unanalysed reply, or the
/// account's default when that is fewer (seaside_cliff, 9-Dec-2026).
pub fn unanalysed_shown(p: &RequestProps) -> u32 {
    p.unanalysed_limit.map_or(p.unexplored, |l| l.min(p.unexplored))
}

/// The lines one "Verify PV" click walks with the setting "Within N cp"
/// (seaside_cliff, 11-Dec-2026): those at most `within` centipawns behind
/// the first one.  Without the setting, and when only the first line is that
/// close, it is empty: the click stays the one it was.
pub fn close_lines(losses: &[(u32, i64)], within: Option<i64>) -> Vec<u32> {
    let Some(cp) = within else { return vec![] };
    let close: Vec<u32> = losses.iter().filter(|(_, loss)| *loss <= cp).map(|(n, _)| *n).collect();
    if close.len() > 1 { close } else { vec![] }
}

/// The words beside "Request N unanalysed" on a lost position.
pub const UNEXPLORED_ONLY_NOTE: &str = "searches each unanalysed defence so its mate distance can be measured";

/// The first word of the button that asks for an engine search.  With Black
/// to move it stands beside "Add all replies", which asks for none, so it
/// says "Search" (poll of 25-Dec-2026).
pub fn verb(fen: &str) -> &'static str {
    if fen.split(' ').nth(1) == Some("b") { "Search" } else { "Request" }
}

pub fn idle_label(p: &RequestProps) -> String {
    let verb = verb(&p.fen);
    if p.exhausted { format!("{verb} {}\u{d7}64M", p.subtree_cap) } else { format!("{verb} {}", p.due_label) }
}

/// v1 button texts for each answer of `request/<key>/`.
pub fn request_text(status: &str, adopted: bool, ahead: Option<i64>, completed_budget: u64, idle: &str) -> String {
    let inline = ahead.map(|a| format!(" (~{a} ahead)")).unwrap_or_default();
    match status {
        "queued" => format!("Queued, waiting for a worker...{inline}"),
        "already-queued" => {
            if adopted {
                format!("Moved to your queue, waiting for a worker...{inline}")
            } else {
                format!("In the queue, waiting for a worker...{inline}")
            }
        }
        // The caller's own waiting request, asked for again (bmanbj, 1-Dec-2026).
        "moved-to-front" => format!("Moved to the front of your queue, waiting for a worker...{inline}"),
        "already-requested" => "Already requested, waiting...".into(),
        "rate-limited" => "Hourly limit reached, try later".into(),
        "queue-full" => "Queue is full, try later".into(),
        "queue-full-account" => "You have too many requests waiting".into(),
        "already-analyzed" => format!("Already searched to {}", human_nodes(completed_budget)),
        "already-solved" => "Already solved".into(),
        // Only a slider sends a rung (v1 `{% if depth_rungs %}`).
        "bad-budget" => "That depth is gone, reload the page".into(),
        "confirm-10b" => "That option needs the confirmation dialog".into(),
        "expanded" => "Queued below, waiting for a worker...".into(),
        "saturated" => idle.to_string(),
        _ => "Something went wrong".into(),
    }
}

/// v1 JS `humanNodes`.
pub fn human_nodes(n: u64) -> String {
    let f = n as f64;
    if f >= 1e9 { format!("{:.2}B", f / 1e9) } else { format!("{:.1}M", f / 1e6) }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// v1 JS `descentNote`.
pub fn descent_note(status: &str, subtree: bool, message: &str, plies: u64, queued: u64, exhausted_children: u64) -> String {
    if subtree {
        return message.to_string();
    }
    if status == "expanded" {
        let further = if plies > 0 { format!(" ({} further down)", plural(plies, "ply", "plies")) } else { String::new() };
        return format!(
            "Went wide instead: queued {} below{further}; a deep re-run auto-triggers if they disagree",
            plural(queued, "reply", "replies")
        );
    }
    if plies == 0 && exhausted_children == 0 {
        return "Frontier saturated: nothing left to request below this position".into();
    }
    format!(
        "Frontier saturated: walked {} past {} already at full depth, nothing left to request",
        plural(plies, "ply", "plies"),
        plural(exhausted_children, "reply", "replies")
    )
}

/// What one answer of `api/live-request` does to the live line.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "hydrate"), allow(dead_code))]
enum LiveStep {
    /// In flight: say so and ask again later.
    InFlight,
    /// It was in flight and now it is not: the analysis landed (v1's text).
    Landed,
    /// Not in flight and never seen in flight: the request was just sent and
    /// the queue the API reads has not caught up yet (v2 copies the queue
    /// asynchronously), so "landed" would be a lie 0.1 s after the click
    /// (arcg3 / Eclipsia, 30-Nov-2026).  Ask again later; a real landing is
    /// also caught by the `api/query` poll, which reloads.
    NotYet,
}

#[cfg_attr(not(feature = "hydrate"), allow(dead_code))]
fn live_step(live: bool, seen_in_flight: bool) -> LiveStep {
    match (live, seen_in_flight) {
        (true, _) => LiveStep::InFlight,
        (false, true) => LiveStep::Landed,
        (false, false) => LiveStep::NotYet,
    }
}

#[cfg_attr(not(feature = "hydrate"), allow(dead_code))]
fn analyses(n: u64) -> String {
    format!("Queued {n} analys{}", if n == 1 { "is" } else { "es" })
}

/// What one answer of `request-unexplored/<key>/` says beside the button
/// (seaside_cliff, 26-Dec-2026): what was queued, what went to the front of
/// the account's queue, what waited already and what is left to ask for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "hydrate"), allow(dead_code))]
pub struct AllAnswer {
    pub queued: u64,
    pub candidates: u64,
    pub moved: u64,
    pub waiting: u64,
    /// Queued from this page so far, this answer included.
    pub total: u64,
}

#[cfg_attr(not(feature = "hydrate"), allow(dead_code))]
pub fn all_note(a: AllAnswer) -> String {
    let mut parts = Vec::new();
    if a.queued > 0 {
        parts.push(if a.total > a.queued { format!("Queued {} more, {} in all", a.queued, a.total) } else { analyses(a.queued) });
    }
    if a.moved > 0 {
        parts.push(format!("{} moved to the front of your queue", a.moved));
    }
    if a.waiting > 0 {
        parts.push(format!("{} already in the queue", a.waiting));
    }
    let left = a.candidates.saturating_sub(a.queued + a.moved + a.waiting);
    if left > 0 {
        parts.push(format!("{left} left to request"));
    }
    format!("\u{2713} {}", parts.join(" \u{b7} "))
}

/// The largest proof file the server reads (`av2_prepare::provari_check::MAX_PROOF_BYTES`).
const PROOF_MAX_BYTES: usize = 4 << 20;

/// "Upload a proof" (seaside_cliff, 23-Dec-2026): a provari proof file of
/// this position, sent by `proof-upload.js` to `POST /atomicdb/api/proof`.
pub fn proof_box(fen: &str) -> impl IntoView + use<> {
    view! {
        <details id="proofup" data-fen=fen.to_string() data-max=PROOF_MAX_BYTES.to_string()>
            <summary>"Upload a proof"</summary>
            <p class="dim" style="font-size:.8rem;margin:.4rem 0">
                "A .pvr file that "<a href="https://github.com/aiorla/provari" rel="noopener">"provari"</a>
                " made for this position. The server checks the whole proof. If it is correct, the position closes. "
                <a href="/atomicdb/docs/method/#upload-proof">"How it works"</a>" \u{b7} "
                <a href="/atomicdb/proofs/">"Uploaded proofs"</a>
            </p>
            <p class="reqrow">
                <input type="file" id="prooffile" accept=".pvr" aria-label="Proof file"/>" "
                <button type="button" class="reqbtn" id="proofsend" disabled>"Upload and check"</button>
            </p>
            <p class="reqnote" id="proofnote" role="status" hidden></p>
        </details>
    }
}

/// Words that end in dots: something is on its way.
fn busy(words: &str) -> Option<&'static str> {
    words.ends_with("...").then_some("true")
}

/// The request row: one big button, and the rest in "Advanced" (Max,
/// 28-Dec-2026).
#[island]
pub fn RequestRow(props: RequestProps) -> impl IntoView {
    let idle = idle_label(&props);
    let req_text = RwSignal::new(idle.clone());
    let req_disabled = RwSignal::new(false);
    let all_text = RwSignal::new(format!("Request {} unanalysed", unanalysed_shown(&props)));
    let all_disabled = RwSignal::new(false);
    let pv_text = RwSignal::new("Verify PV".to_string());
    let pv_disabled = RwSignal::new(false);
    let note = RwSignal::new(String::new());
    let note_spent = RwSignal::new(false);
    let note_went = RwSignal::new(false);
    let (live_text0, live_chip0) = props.live.clone().unwrap_or_default();
    let live_shown = RwSignal::new(props.live.is_some());
    let live_text = RwSignal::new(live_text0);
    let live_chip = RwSignal::new(live_chip0);
    let pv_line = RwSignal::new("0".to_string());
    let then_verify = RwSignal::new(false);
    let depth_index = RwSignal::new(0usize);
    let more_open = RwSignal::new(false);

    #[cfg(feature = "hydrate")]
    let ctl = client::Controls {
        p: std::rc::Rc::new(props.clone()),
        idle: idle.clone(),
        req_text,
        req_disabled,
        all_text,
        all_disabled,
        pv_text,
        pv_disabled,
        note,
        note_spent,
        note_went,
        live_shown,
        live_text,
        live_chip,
        pv_line,
        then_verify,
        depth_index,
        more_open,
        state: Default::default(),
    };
    #[cfg(feature = "hydrate")]
    {
        let c = ctl.clone();
        Effect::new(move |_| c.start());
    }
    #[cfg(feature = "hydrate")]
    let (on_req, on_all, on_pv, on_verify, on_more) = {
        let (a, b, c, d, e) = (ctl.clone(), ctl.clone(), ctl.clone(), ctl.clone(), ctl.clone());
        (
            move |_| a.click_request(),
            // The second click of a double click is not one more request;
            // the U key, pressed twice, is (its clicks have no count).
            move |ev: leptos::ev::MouseEvent| {
                if ev.detail() < 2 {
                    b.click_all()
                }
            },
            move |_| c.click_pv(),
            move |ev: leptos::ev::Event| d.toggle_verify(event_target_checked(&ev)),
            move |_: leptos::ev::MouseEvent| e.toggle_more(),
        )
    };
    #[cfg(not(feature = "hydrate"))]
    let (on_req, on_all, on_pv, on_verify, on_more) =
        (|_| {}, |_: leptos::ev::MouseEvent| {}, |_| {}, |_: leptos::ev::Event| {}, |_: leptos::ev::MouseEvent| {});
    // v1's slider handler: the tooltip and the button name the chosen stop.
    let on_depth = {
        let rungs = props.depth.as_ref().map(|d| d.rungs.clone()).unwrap_or_default();
        let verb = verb(&props.fen);
        move |ev: leptos::ev::Event| {
            let i: usize = event_target_value(&ev).parse().unwrap_or(0);
            depth_index.set(i);
            if let Some(r) = rungs.get(i)
                && !req_disabled.get_untracked()
            {
                req_text.set(format!("{verb} {}", r.label));
            }
        }
    };

    let exhausted = props.exhausted;
    let req_title = exhausted.then(|| {
        format!("Searched to the top of the ladder already: this queues up to {} searches of 64M on the lines below it", props.subtree_cap)
    });
    let only = props.unexplored_only;
    let show_all = props.unexplored > 0;
    let show_pv = props.pv_verify && !only;
    let lines = props.pv_lines.clone();
    let depth = props.depth.clone().filter(|_| !only);
    let show_lines = lines.len() > 1 && !only;
    let all_title = if only {
        "Queues one engine search for each defence in the table that no engine has searched yet, so each gets its own mate distance. The position itself is already solved and is not searched again"
    } else {
        "Queues one engine search for each move that no engine has searched yet, the moves not in the tree included. Press U, or U twice for two clicks"
    };
    let then = !exhausted && !only;
    let missing = props.add_missing;
    let (sweep, sweep_key) = (props.sweep, props.key.clone());
    let has_more = then || sweep || (show_pv && show_lines) || depth.is_some() || props.proof;
    view! {
        <p class="reqrow">
            {(!only).then(|| view! {
                <button class="reqbtn main" class:sent=move || req_disabled.get() id="reqbtn" title=req_title aria-busy=move || busy(&req_text.get()) disabled=move || req_disabled.get() on:click=on_req>
                    {move || req_text.get()}
                </button>
            })}
            // Beside the request, by the poll of 25-Dec-2026.  `multiselect.js`
            // sends it, as it does the ticked moves.
            {(missing > 0).then(|| view! {
                <button type="button" class="reqbtn" id="msadd"
                    title="Puts every legal reply in the tree. It requests no search and uses no worker">{format!("Add all replies ({missing} missing)")}</button>
                <span class="reqnote" id="msaddnote" hidden></span>
            })}
            {show_all.then(|| view! {
                <button class=if only { "reqbtn main" } else { "reqbtn" } class:sent=move || all_disabled.get() id="allbtn" title=all_title
                    aria-busy=move || busy(&all_text.get()) disabled=move || all_disabled.get() on:click=on_all>{move || all_text.get()}</button>
            })}
            // In sight, and "Sweep line" in "Advanced" (math_god, 28-Dec-2026).
            {show_pv.then(|| view! {
                <button class="reqbtn" class:sent=move || pv_disabled.get() id="pvbtn" title="Walks down a line and queues engine analysis where it is still missing, skipping what is already verified. With no line picked it moves on to the next one when a line is covered end to end; pick a line and it walks that one only"
                    aria-busy=move || busy(&pv_text.get()) disabled=move || pv_disabled.get() on:click=on_pv>{move || pv_text.get()}</button>
            })}
            {only.then(|| view! { " "<span class="dim unexplored-only">{UNEXPLORED_ONLY_NOTE}</span> })}
            " "
            <span class="reqnote" id="reqnote" role="status" class:spent=move || note_spent.get() class:went=move || note_went.get() hidden=move || note.get().is_empty()>{move || note.get()}</span>
        </p>
        <p class="livereq" id="livereq" hidden=move || !live_shown.get()>
            <span class=move || format!("chip {}", live_chip.get()) id="livereq-chip"></span>
            <span id="livereq-text">{move || live_text.get()}</span>
        </p>
        {has_more.then(|| view! {
            <details class="reqmore" id="reqmore" prop:open=move || more_open.get()>
                <summary on:click=on_more>"Advanced"</summary>
                {sweep.then(|| view! {
                    <button type="button" class="reqbtn" id="sweepbtn" aria-expanded="false" aria-controls="sweepbox"
                        title="Asks for every search that is missing down the line from here, and goes on as results come in. Press S">"Sweep line"</button>
                })}
                {(show_pv && show_lines).then(|| view! {
                    <span class="pvlinechoice">
                        <label class="pvlinelab" for="pvline">"Verify PV line"</label>
                        <select id="pvline" class="pvline" title="Which line of the engine output to walk. The default buys the nearest gap, moving on when a line is covered end to end; pick a line to walk that one and no other"
                            on:change=move |ev| pv_line.set(event_target_value(&ev))>
                            <option value="0">"nearest gap"</option>
                            {lines.into_iter().map(|(i, label)| view! { <option value=i.to_string()>{format!("{i}. {label}")}</option> }).collect_view()}
                        </select>
                    </span>
                })}
                {depth.map(|d| {
                    let max = d.rungs.len().saturating_sub(1).to_string();
                    let spent = d.spent_label.clone();
                    let ticks = d.rungs.iter().map(|r| view! { <span title=format!("{} {}", r.label, r.unit)>{r.label.clone()}</span> }).collect_view();
                    let (d1, d2) = (d.clone(), d.clone());
                    view! {
                        <div class="depthrow">
                            <label class="depthlab" for="depth">"Depth"</label>
                            <span class="depthscale">
                                <input type="range" id="depth" min="0" max=max step="1" value="0"
                                    aria-valuetext=move || {
                                        let i = depth_index.get();
                                        match (i, d1.rungs.get(i)) {
                                            (0, _) | (_, None) => format!("{} nodes", d1.default_label),
                                            (_, Some(r)) => format!("{} {}", r.label, r.unit),
                                        }
                                    }
                                    title=move || d2.title(depth_index.get()) data-spent=spent on:input=on_depth/>
                                <span class="depthticks" aria-hidden="true">{ticks}</span>
                            </span>
                        </div>
                    }
                })}
                {then.then(|| view! {
                    <label class="then-verify" title="When this search lands, queue analysis along the line it finds, so the whole line gets checked">
                        <input type="checkbox" id="thenverify" autocomplete="off" prop:checked=move || then_verify.get() on:change=on_verify/>
                        " verify the line of my request when it lands"
                    </label>
                })}
                {props.proof.then(|| proof_box(&props.fen))}
            </details>
        })}
        // Outside, for the S key while "Advanced" is closed.
        {sweep.then(|| view! { <div class="sweepbox" id="sweepbox" data-key=sweep_key hidden></div> })}
    }
}

#[cfg(feature = "hydrate")]
mod client {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Duration;
    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::*;
    use wasm_bindgen_futures::{JsFuture, spawn_local};

    const LIVE_EVERY: Duration = Duration::from_millis(20_000);
    const LIVE_MAX_ASKS: u32 = 200;
    const POLL_EVERY: Duration = Duration::from_millis(10_000);

    #[derive(Default)]
    pub struct State {
        below: RefCell<Option<String>>,
        live_asks: Cell<u32>,
        live_watching: Cell<bool>,
        /// `api/live-request` (or the server's render) has shown this
        /// position's request in flight at least once.
        live_seen: Cell<bool>,
        kids0: Cell<Option<i64>>,
        /// "Request N unanalysed": a click is on its way, the clicks that
        /// wait for it, and what this page queued so far.
        all_sending: Cell<bool>,
        all_again: Cell<u32>,
        all_total: Cell<u64>,
        /// The poll of its clicks runs.
        all_polling: Cell<bool>,
        /// `window.__av2Gen` when this row was hydrated: an in-place
        /// navigation bumps it, and this row's timers stop (explore-nav.js).
        generation: Cell<f64>,
    }

    #[derive(Clone)]
    pub struct Controls {
        pub p: Rc<RequestProps>,
        pub idle: String,
        pub req_text: RwSignal<String>,
        pub req_disabled: RwSignal<bool>,
        pub all_text: RwSignal<String>,
        pub all_disabled: RwSignal<bool>,
        pub pv_text: RwSignal<String>,
        pub pv_disabled: RwSignal<bool>,
        pub note: RwSignal<String>,
        pub note_spent: RwSignal<bool>,
        /// The note says that a request went through.
        pub note_went: RwSignal<bool>,
        pub live_shown: RwSignal<bool>,
        pub live_text: RwSignal<String>,
        pub live_chip: RwSignal<String>,
        pub pv_line: RwSignal<String>,
        pub then_verify: RwSignal<bool>,
        /// The depth slider's stop (0: the default rung, nothing sent).
        pub depth_index: RwSignal<usize>,
        /// "Advanced" is open: this browser keeps the choice.
        pub more_open: RwSignal<bool>,
        pub state: Rc<State>,
    }

    fn window() -> web_sys::Window {
        web_sys::window().expect("window")
    }

    fn get(o: &JsValue, k: &str) -> JsValue {
        js_sys::Reflect::get(o, &JsValue::from_str(k)).unwrap_or(JsValue::UNDEFINED)
    }
    fn get_str(o: &JsValue, k: &str) -> String {
        get(o, k).as_string().unwrap_or_default()
    }
    fn get_num(o: &JsValue, k: &str) -> f64 {
        get(o, k).as_f64().unwrap_or(0.0)
    }

    /// The token Django checks: the form inputs carry it (filled from the
    /// csrftoken cookie by the base script).
    fn csrf() -> String {
        window()
            .document()
            .and_then(|d| d.query_selector("[name=csrfmiddlewaretoken]").ok().flatten())
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
            .map(|i| i.value())
            .unwrap_or_default()
    }

    fn play_route() -> String {
        let search = window().location().search().unwrap_or_default();
        web_sys::UrlSearchParams::new_with_str(&search).ok().and_then(|p| p.get("play")).unwrap_or_default()
    }

    fn form_body(pairs: &[(&str, String)]) -> String {
        pairs.iter().map(|(k, v)| format!("{k}={}", js_sys::encode_uri_component(v))).collect::<Vec<_>>().join("&")
    }

    struct Answer {
        status: u16,
        retry_after: Option<f64>,
        data: Option<JsValue>,
    }

    async fn fetch(url: &str, post: Option<String>) -> Result<Answer, JsValue> {
        let init = web_sys::RequestInit::new();
        if let Some(body) = post {
            init.set_method("POST");
            let h = web_sys::Headers::new()?;
            h.set("Content-Type", "application/x-www-form-urlencoded")?;
            h.set("X-CSRFToken", &csrf())?;
            init.set_headers(&h);
            init.set_body(&JsValue::from_str(&body));
        }
        let resp: web_sys::Response = JsFuture::from(window().fetch_with_str_and_init(url, &init)).await?.dyn_into()?;
        let retry_after = resp.headers().get("Retry-After").ok().flatten().and_then(|s| s.parse::<f64>().ok());
        let data = match resp.json() {
            Ok(p) => JsFuture::from(p).await.ok(),
            Err(_) => None,
        };
        Ok(Answer { status: resp.status(), retry_after, data })
    }

    fn sleep_then(d: Duration, f: impl FnOnce() + 'static) {
        set_timeout(f, d);
    }

    fn kidsum(d: &JsValue) -> i64 {
        let moves = get(d, "moves");
        let arr: js_sys::Array = match moves.dyn_into() {
            Ok(a) => a,
            Err(_) => return 0,
        };
        arr.iter()
            .map(|m| {
                let visits = get_num(&m, "visits") as i64;
                let score = get(&m, "score");
                let scored = if score.is_null() || score.is_undefined() { 0 } else { 1 };
                let closed = if get_str(&m, "status") != "UNKNOWN" { 1 } else { 0 };
                visits + scored + closed
            })
            .sum()
    }

    fn generation() -> f64 {
        get(&window(), "__av2Gen").as_f64().unwrap_or(0.0)
    }

    impl Controls {
        /// False once the page moved on to another position in place.
        fn alive(&self) -> bool {
            generation() == self.state.generation.get()
        }

        pub fn start(&self) {
            self.state.generation.set(generation());
            if self.p.exhausted {
                *self.state.below.borrow_mut() = Some(self.p.key.clone());
            }
            if let Some(s) = window().local_storage().ok().flatten() {
                self.then_verify.set(s.get_item("atomicdb-then-verify").ok().flatten().as_deref() == Some("1"));
                self.more_open.set(s.get_item("atomicdb-advanced").ok().flatten().as_deref() == Some("1"));
            }
            if self.live_shown.get_untracked() {
                self.state.live_seen.set(true);
                self.live_watch(false);
            }
            let c = self.clone();
            spawn_local(async move {
                if let Ok(a) = fetch(&c.query_url(), None).await
                    && let Some(d) = a.data
                {
                    c.state.kids0.set(Some(kidsum(&d)));
                }
            });
            let close = self.close_lines().len();
            if close > 1 {
                self.pv_text.set(format!("Verify {close} lines"));
            }
            self.show_cascade();
        }

        /// The lines that the setting "Verify PV" adds to one click.
        fn close_lines(&self) -> Vec<u32> {
            let within = window()
                .local_storage()
                .ok()
                .flatten()
                .and_then(|s| s.get_item("atomicdb-pvwithin").ok().flatten())
                .and_then(|v| v.parse::<i64>().ok());
            close_lines(&self.p.pv_losses, within)
        }

        fn query_url(&self) -> String {
            format!("/atomicdb/api/query?fen={}", String::from(js_sys::encode_uri_component(&self.p.fen)))
        }

        fn show_note(&self, text: &str, spent: bool) {
            self.note.set(text.to_string());
            self.note_spent.set(spent);
            self.note_went.set(false);
        }

        pub fn toggle_verify(&self, on: bool) {
            self.then_verify.set(on);
            if let Some(s) = window().local_storage().ok().flatten() {
                let _ = s.set_item("atomicdb-then-verify", if on { "1" } else { "0" });
            }
        }

        /// A click on "Advanced": the browser opens or closes it itself, and
        /// the next position's page starts the same way.
        pub fn toggle_more(&self) {
            let doc = window().document();
            let was = doc.and_then(|d| d.get_element_by_id("reqmore")).is_some_and(|e| e.has_attribute("open"));
            if let Some(s) = window().local_storage().ok().flatten() {
                let _ = s.set_item("atomicdb-advanced", if was { "0" } else { "1" });
            }
        }

        fn show_cascade(&self) {
            let Some(below) = self.state.below.borrow().clone() else { return };
            spawn_local(async move {
                let Ok(a) = fetch(&format!("/atomicdb/api/frontier/{below}/"), None).await else { return };
                let Some(d) = a.data else { return };
                if !get(&d, "error").is_undefined() && !get(&d, "error").is_null() {
                    return;
                }
                let doc = window().document();
                if let Some(el) = doc.and_then(|d| d.get_element_by_id("cascade")) {
                    el.set_text_content(Some(&format!(
                        "Analyzing beneath this position: {} running, {} queued, {} done ({} children solved)",
                        get_num(&d, "running"),
                        get_num(&d, "queued"),
                        get_num(&d, "done"),
                        get_num(&d, "children_solved")
                    )));
                    let _ = el.remove_attribute("hidden");
                }
            });
        }

        fn live_say(&self, text: &str, chip: &str) {
            self.live_text.set(text.to_string());
            self.live_chip.set(chip.to_string());
            self.live_shown.set(true);
        }

        fn live_later(&self) {
            let c = self.clone();
            sleep_then(LIVE_EVERY, move || c.live_now());
        }

        fn live_now(&self) {
            if !self.alive() {
                return;
            }
            let hidden = window().document().map(|d| d.hidden()).unwrap_or(false);
            if hidden {
                self.live_later();
                return;
            }
            if self.state.live_asks.get() >= LIVE_MAX_ASKS {
                self.live_say("Reload for the latest on this request", "cold");
                return;
            }
            self.state.live_asks.set(self.state.live_asks.get() + 1);
            let c = self.clone();
            spawn_local(async move {
                match fetch(&format!("/atomicdb/api/live-request/{}/", c.p.key), None).await {
                    Ok(Answer { data: Some(d), .. }) => {
                        if !get(&d, "error").is_undefined() && !get(&d, "error").is_null() {
                            return;
                        }
                        match live_step(get(&d, "live").is_truthy(), c.state.live_seen.get()) {
                            LiveStep::InFlight => {
                                c.state.live_seen.set(true);
                                c.live_say(&get_str(&d, "text"), &get_str(&d, "chip"));
                                c.live_later();
                            }
                            LiveStep::Landed => c.live_say("Analysis landed here \u{b7} reload to see it", "won"),
                            LiveStep::NotYet => c.live_later(),
                        }
                    }
                    _ => c.live_later(),
                }
            });
        }

        fn live_watch(&self, ask_now: bool) {
            if self.state.live_watching.get() {
                return;
            }
            self.state.live_watching.set(true);
            if ask_now { self.live_now() } else { self.live_later() }
        }

        fn poll(&self, tries: u32) {
            if !self.alive() {
                return;
            }
            if tries == 0 {
                self.req_text.set("Still queued, check back in a while".into());
                self.state.all_polling.set(false);
                return;
            }
            self.show_cascade();
            let c = self.clone();
            spawn_local(async move {
                let again = {
                    let c = c.clone();
                    move || sleep_then(POLL_EVERY, move || c.poll(tries - 1))
                };
                match fetch(&c.query_url(), None).await {
                    Ok(Answer { data: Some(d), .. }) => {
                        let kids = c.state.kids0.get();
                        let kids_changed = kids.is_some_and(|k| kidsum(&d) != k);
                        if get_num(&d, "visits") as u64 > c.p.visits || get_str(&d, "status") != c.p.status || kids_changed {
                            c.req_text.set("Analysis arrived, reloading...".into());
                            let _ = window().location().reload();
                        } else {
                            again();
                        }
                    }
                    _ => again(),
                }
            });
        }

        /// v1 `window.atomicdbReloadStale` (explore.js): reload once a minute
        /// at most, saying so on the button.
        fn reload_stale(&self, set: impl Fn(String) + 'static) -> bool {
            let f = get(&window(), "atomicdbReloadStale");
            let Ok(f) = f.dyn_into::<js_sys::Function>() else { return false };
            let cb = Closure::<dyn Fn(String)>::new(set);
            let r = f.call1(&JsValue::NULL, cb.as_ref()).map(|v| v.is_truthy()).unwrap_or(false);
            cb.forget();
            r
        }

        pub fn click_request(&self) {
            self.req_disabled.set(true);
            self.show_note("", false);
            self.request(0);
        }

        fn request(&self, attempt: u32) {
            if !self.alive() {
                return;
            }
            let mut body = vec![("route", play_route())];
            if self.then_verify.get_untracked() {
                body.push(("then_verify", "1".into()));
            }
            if !self.p.exhausted {
                body.push(("expect", self.p.due_nodes.to_string()));
            }
            // The slider's stop (v1: index 0 sends nothing).  The searches
            // below the position ask first, once per click: a retry after a
            // busy server does not ask again, and "no" leaves the button ready.
            let i = self.depth_index.get_untracked();
            if let Some(r) = self.p.depth.as_ref().and_then(|d| d.rungs.get(i)).filter(|_| i > 0) {
                body.push(("budget", r.nodes.to_string()));
                if r.subtree {
                    if attempt == 0 && !window().confirm_with_message(&r.confirm).unwrap_or(false) {
                        self.req_disabled.set(false);
                        return;
                    }
                    body.push(("confirm", "1".into()));
                }
            }
            let body = form_body(&body);
            let c = self.clone();
            spawn_local(async move {
                let r = fetch(&format!("/atomicdb/request/{}/", c.p.key), Some(body)).await;
                match r {
                    Ok(a) if a.status == 503 && a.data.as_ref().is_some_and(|d| get_str(d, "status") == "busy") => {
                        c.retry(attempt, a.retry_after.unwrap_or(2.0), false);
                    }
                    Ok(Answer { data: Some(d), .. }) => c.answered(&d),
                    Ok(Answer { data: None, .. }) => {
                        c.req_text.set("Server error, try again".into());
                        c.req_disabled.set(false);
                    }
                    Err(_) => c.retry(attempt, 0.0, true),
                }
            });
        }

        fn retry(&self, attempt: u32, retry_after: f64, network: bool) {
            if !network && attempt < 9 {
                let delay = (retry_after * 1000.0).max(f64::from((1000 + attempt * 1000).min(5000)));
                self.req_text.set("Server busy, retrying...".into());
                let c = self.clone();
                sleep_then(Duration::from_millis(delay as u64), move || c.request(attempt + 1));
            } else {
                self.req_text.set("Network error, try again".into());
                self.req_disabled.set(false);
            }
        }

        fn answered(&self, d: &JsValue) {
            let status = get_str(d, "status");
            let ahead = get(d, "ahead").as_f64().map(|a| a as i64);
            let text = request_text(&status, get(d, "adopted").is_truthy(), ahead, get_num(d, "completed_budget") as u64, &self.idle);
            self.req_text.set(text);
            if ["already-analyzed", "already-solved", "bad-budget"].contains(&status.as_str()) {
                let t = self.req_text;
                if self.reload_stale(move |s| t.set(s)) {
                    return;
                }
            }
            let descent = status == "expanded" || status == "saturated";
            let note = if descent {
                descent_note(
                    &status,
                    get(d, "subtree").is_truthy(),
                    &get_str(d, "message"),
                    get_num(d, "descent_plies") as u64,
                    get_num(d, "children_queued") as u64,
                    get_num(d, "children_exhausted") as u64,
                )
            } else {
                String::new()
            };
            self.show_note(&note, status == "saturated");
            let dk = get_str(d, "descent_key");
            if !dk.is_empty() {
                *self.state.below.borrow_mut() = Some(dk);
            }
            if status == "saturated" {
                self.show_cascade();
            }
            if ["queued", "already-queued", "moved-to-front", "already-requested"].contains(&status.as_str()) {
                self.live_watch(true);
            }
            if ["queued", "already-queued", "moved-to-front", "already-requested", "expanded"].contains(&status.as_str()) {
                self.poll(36);
            } else if status != "already-analyzed" {
                self.req_disabled.set(false);
            }
        }

        /// "Request N unanalysed".  The button stays ready: with a default
        /// count the next click takes the next moves, and once all of them
        /// wait it brings the account's own to the front.  A click made
        /// while another is on its way (U pressed twice) waits for it.
        pub fn click_all(&self) {
            if self.state.all_sending.replace(true) {
                self.state.all_again.set((self.state.all_again.get() + 1).min(9));
                return;
            }
            self.show_note("", false);
            self.send_all(0);
        }

        fn all_done(&self, text: Option<&str>, closed: bool) {
            self.state.all_sending.set(false);
            self.state.all_again.set(0);
            self.all_text.set(text.map_or_else(|| format!("Request {} unanalysed", unanalysed_shown(&self.p)), str::to_string));
            self.all_disabled.set(closed);
        }

        fn send_all(&self, attempt: u32) {
            if !self.alive() {
                return;
            }
            self.all_text.set("Queueing...".into());
            let limit = self.p.unanalysed_limit.map(|l| l.to_string()).unwrap_or_default();
            let body = form_body(&[("route", play_route()), ("limit", limit), ("missing", "1".into())]);
            let c = self.clone();
            spawn_local(async move {
                let a = fetch(&format!("/atomicdb/request-unexplored/{}/", c.p.key), Some(body)).await;
                let (code, wait, data) = match a {
                    Ok(a) => (a.status, a.retry_after.unwrap_or(2.0), a.data),
                    Err(_) => return c.all_done(Some("Network error, try again"), false),
                };
                let Some(d) = data else { return c.all_done(Some("Server error, try again"), false) };
                let status = get_str(&d, "status");
                match status.as_str() {
                    "queued" => {}
                    "busy" if code == 503 && attempt < 9 => {
                        c.all_text.set("Server busy, retrying...".into());
                        let delay = (wait * 1000.0).max(f64::from((1000 + attempt * 1000).min(5000)));
                        let again = c.clone();
                        return sleep_then(Duration::from_millis(delay as u64), move || again.send_all(attempt + 1));
                    }
                    "busy" => return c.all_done(Some("Server busy, try again"), false),
                    "queue-full-account" => return c.all_done(Some("You have too many requests waiting"), false),
                    "nothing-to-do" => return c.all_done(Some("Nothing left unexplored here"), true),
                    "already-solved" => return c.all_done(Some("Already solved"), true),
                    "rate-limited" => return c.all_done(Some("Daily limit reached, try tomorrow"), true),
                    _ => return c.all_done(Some("Something went wrong"), true),
                }
                let queued = get_num(&d, "queued") as u64;
                c.state.all_total.set(c.state.all_total.get() + queued);
                let note = all_note(AllAnswer {
                    queued,
                    candidates: get_num(&d, "candidates") as u64,
                    moved: get_num(&d, "moved_to_front") as u64,
                    waiting: get_num(&d, "waiting") as u64,
                    total: c.state.all_total.get(),
                });
                c.show_note(&note, false);
                c.note_went.set(true);
                if !c.state.all_polling.replace(true) {
                    c.poll(36);
                }
                match c.state.all_again.get() {
                    0 => c.all_done(None, false),
                    n => {
                        c.state.all_again.set(n - 1);
                        c.send_all(0);
                    }
                }
            });
        }

        pub fn click_pv(&self) {
            self.pv_disabled.set(true);
            self.pv_text.set("Queueing...".into());
            self.show_note("", false);
            let has_choice = self.p.pv_lines.len() > 1;
            let line = if has_choice { self.pv_line.get_untracked() } else { "0".into() };
            let close = if line == "0" { self.close_lines() } else { vec![] };
            if !close.is_empty() {
                return self.verify_close(close, has_choice);
            }
            let body = form_body(&[("route", play_route()), ("line", line)]);
            let c = self.clone();
            spawn_local(async move {
                match fetch(&format!("/atomicdb/pv-verify/{}/", c.p.key), Some(body)).await {
                    Ok(Answer { data: Some(d), .. }) => {
                        let status = get_str(&d, "status");
                        c.show_note(&get_str(&d, "message"), status == "nothing-to-do" || status == "unknown-line");
                        if status == "queued" {
                            c.pv_text.set(analyses(get_num(&d, "queued") as u64));
                            c.poll(36);
                        } else {
                            c.pv_text.set(
                                match status.as_str() {
                                    "nothing-to-do" => "Nothing left to verify here",
                                    "queue-full" => "Queue is full, try later",
                                    "queue-full-account" => "You have too many requests waiting",
                                    "already-solved" => "Already solved",
                                    "unknown-line" => "That line is gone, reload",
                                    _ => "Something went wrong",
                                }
                                .into(),
                            );
                            if status == "already-solved" || status == "unknown-line" {
                                let t = c.pv_text;
                                if c.reload_stale(move |s| t.set(s)) {
                                    return;
                                }
                            }
                        }
                        if has_choice {
                            c.pv_disabled.set(false);
                        }
                    }
                    _ => {
                        c.pv_text.set("Network error, try again".into());
                        c.pv_disabled.set(false);
                    }
                }
            });
        }

        /// One click, several lines: each is walked as if it had been picked
        /// alone, one after the other, until the queue is full.
        fn verify_close(&self, lines: Vec<u32>, has_choice: bool) {
            let c = self.clone();
            spawn_local(async move {
                let mut queued = 0;
                let mut said: Vec<String> = vec![];
                let mut stop = None;
                for n in lines {
                    let body = form_body(&[("route", play_route()), ("line", n.to_string())]);
                    let Ok(Answer { data: Some(d), .. }) = fetch(&format!("/atomicdb/pv-verify/{}/", c.p.key), Some(body)).await else {
                        stop = Some("Network error, try again");
                        break;
                    };
                    let message = get_str(&d, "message");
                    if !message.is_empty() {
                        said.push(message);
                    }
                    c.show_note(&said.join(" "), false);
                    match get_str(&d, "status").as_str() {
                        "queued" => queued += get_num(&d, "queued") as u64,
                        "nothing-to-do" => {}
                        "queue-full" => stop = Some("Queue is full, try later"),
                        "queue-full-account" => stop = Some("You have too many requests waiting"),
                        "already-solved" => stop = Some("Already solved"),
                        "unknown-line" => stop = Some("That line is gone, reload"),
                        _ => stop = Some("Something went wrong"),
                    }
                    if stop.is_some() {
                        break;
                    }
                }
                if queued > 0 {
                    // Why it stopped early stays beside the button.
                    if let Some(why) = stop {
                        said.push(format!("{why}."));
                        c.show_note(&said.join(" "), false);
                    }
                    c.pv_text.set(analyses(queued));
                    c.poll(36);
                } else {
                    c.pv_text.set(stop.unwrap_or("Nothing left to verify here").into());
                }
                if has_choice || stop.is_some() {
                    c.pv_disabled.set(false);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// seaside_cliff, 26-Dec-2026: what one click on "Request N unanalysed" did.
    #[test]
    fn the_unanalysed_button_says_what_went_through() {
        let a = |queued, candidates, moved, waiting, total| all_note(AllAnswer { queued, candidates, moved, waiting, total });
        assert_eq!(a(18, 18, 0, 0, 18), "\u{2713} Queued 18 analyses");
        assert_eq!(a(1, 1, 0, 0, 1), "\u{2713} Queued 1 analysis");
        // A default count of 5, clicked twice.
        assert_eq!(a(5, 18, 0, 0, 5), "\u{2713} Queued 5 analyses \u{b7} 13 left to request");
        assert_eq!(a(5, 18, 0, 5, 10), "\u{2713} Queued 5 more, 10 in all \u{b7} 5 already in the queue \u{b7} 8 left to request");
        // Everything waits already.
        assert_eq!(a(0, 3, 3, 0, 0), "\u{2713} 3 moved to the front of your queue");
        assert_eq!(a(0, 4, 3, 1, 0), "\u{2713} 3 moved to the front of your queue \u{b7} 1 already in the queue");
    }

    #[test]
    fn texts_match_v1() {
        assert_eq!(request_text("queued", false, Some(3), 0, "x"), "Queued, waiting for a worker... (~3 ahead)");
        assert_eq!(request_text("already-queued", true, None, 0, "x"), "Moved to your queue, waiting for a worker...");
        assert_eq!(request_text("moved-to-front", false, None, 0, "x"), "Moved to the front of your queue, waiting for a worker...");
        assert_eq!(
            request_text("moved-to-front", true, Some(0), 0, "x"),
            "Moved to the front of your queue, waiting for a worker... (~0 ahead)"
        );
        assert_eq!(request_text("already-analyzed", false, None, 512_000_000, "x"), "Already searched to 512.0M");
        assert_eq!(request_text("saturated", false, None, 0, "Request 78\u{d7}64M"), "Request 78\u{d7}64M");
        assert_eq!(request_text("nonsense", false, None, 0, "x"), "Something went wrong");
        assert_eq!(human_nodes(2_000_000_000), "2.00B");
    }

    #[test]
    fn descent_notes() {
        assert_eq!(
            descent_note("expanded", false, "", 2, 1, 0),
            "Went wide instead: queued 1 reply below (2 plies further down); a deep re-run auto-triggers if they disagree"
        );
        assert_eq!(descent_note("saturated", false, "", 0, 0, 0), "Frontier saturated: nothing left to request below this position");
        assert_eq!(descent_note("saturated", true, "server says", 0, 0, 0), "server says");
    }

    #[test]
    fn landed_only_after_seen_in_flight() {
        assert_eq!(live_step(false, false), LiveStep::NotYet, "right after the click, before the queue copy has the task");
        assert_eq!(live_step(true, false), LiveStep::InFlight);
        assert_eq!(live_step(false, true), LiveStep::Landed);
    }

    /// seaside_cliff, 9-Dec-2026.
    #[test]
    fn the_unanalysed_button_names_the_default() {
        let mut p = RequestProps { unexplored: 12, ..Default::default() };
        assert_eq!(unanalysed_shown(&p), 12, "no default: every reply");
        p.unanalysed_limit = Some(5);
        assert_eq!(unanalysed_shown(&p), 5);
        p.unanalysed_limit = Some(40);
        assert_eq!(unanalysed_shown(&p), 12, "never more than there are");
    }

    /// seaside_cliff, 11-Dec-2026.
    #[test]
    fn one_click_verifies_the_lines_close_to_the_best() {
        let losses = [(1, 0), (2, 12), (3, 50), (4, 678)];
        assert!(close_lines(&losses, None).is_empty(), "no setting: the click it was");
        assert_eq!(close_lines(&losses, Some(50)), [1, 2, 3]);
        assert_eq!(close_lines(&losses, Some(12)), [1, 2]);
        assert!(close_lines(&losses, Some(11)).is_empty(), "only the first line is that close");
        assert!(close_lines(&[], Some(50)).is_empty());
    }

    #[test]
    fn idle_labels() {
        let mut p = RequestProps { due_label: "128M".into(), subtree_cap: 78, ..Default::default() };
        assert_eq!(idle_label(&p), "Request 128M");
        p.exhausted = true;
        assert_eq!(idle_label(&p), "Request 78\u{d7}64M");
        p.fen = "4k3/8/8/8/8/8/8/R3K3 b - - 0 1".into();
        assert_eq!(idle_label(&p), "Search 78\u{d7}64M", "Black to move: beside \"Add all replies\"");
        p.exhausted = false;
        assert_eq!(idle_label(&p), "Search 128M");
    }
}
