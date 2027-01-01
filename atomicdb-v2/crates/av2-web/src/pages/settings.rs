//! v1 `notifications/settings/` (`preferences.notification_settings`,
//! notification_settings.html, _worker_serving_row.html): the account's
//! settings.  Signed-in only; the form posts to the same URL, which stays
//! on Django (or v2's writer) for POST.

use super::{Page, html};
use crate::pages::shell::Meta;
use crate::read::{AccountSettings, SettingsWorker};
use leptos::prelude::*;

/// v1 `preferences.WORKER_RECENT_DAYS`.
pub const RECENT_DAYS: u32 = 30;

/// "Discreet requests" (jean_heibig, 21-Dec-2026).
pub const DISCREET_TITLE: &str =
    "Your requests are not listed on your profile, and the public pages do not tie them to your name or to the machine searching them";
pub const DISCREET_HINT: &str = "Your profile shows your counts but not your queue. The Workers page shows your searches as a private request, past ones too. Results still go into the tree for everyone.";

/// v1 `preferences.SERVE_ORDER_NAMES`.
pub fn serve_order_name(order: &str) -> &'static str {
    match order {
        "queue" => "Queue order",
        "others" => "Others first",
        "mine" => "Mine, then shared",
        _ => "Mine first",
    }
}

/// v1 `preferences.SERVE_FOR_MAX`.
pub const SERVE_FOR_MAX: usize = 20;

/// v1 `preferences.parse_serve_for`: names split on commas and whitespace,
/// cut at 64 characters, deduplicated without case, at most 20.
pub fn parse_serve_for(raw: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for part in raw.replace(',', " ").split_whitespace() {
        let name: String = part.chars().take(64).collect();
        if !name.is_empty() && !names.iter().any(|n| n.to_lowercase() == name.to_lowercase()) {
            names.push(name);
        }
    }
    names.truncate(SERVE_FOR_MAX);
    names
}

/// What a machine's share field means: blank follows the account (`None`),
/// `nobody` (or `none`) is an empty list of its own, names are its own list.
pub fn parse_machine_share(raw: &str) -> Option<Vec<String>> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("nobody") || raw.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let names = parse_serve_for(raw);
    if names.is_empty() { None } else { Some(names) }
}

/// The share field's value for a machine (the inverse of `parse_machine_share`).
pub fn machine_share_text(list: Option<&[String]>) -> String {
    match list {
        None => String::new(),
        Some([]) => "nobody".into(),
        Some(names) => names.join(", "),
    }
}

/// The default of "Request N unanalysed" as typed (seaside_cliff,
/// 9-Dec-2026): a positive whole number, at most the click's cap; blank,
/// zero or anything else is `None`, every reply.
pub fn parse_unanalysed(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok().filter(|&n| n > 0).map(|n| n.min(UNANALYSED_MAX))
}

/// The most replies one click of "Request N unanalysed" queues
/// (`av2_queue::consts::UNEXPLORED_CLICK_CAP`).
pub const UNANALYSED_MAX: u32 = 64;

/// Where the settings are explained at length (seaside_cliff, 9-Dec-2026:
/// the page keeps one line each).
pub const DOCS: &str = "/atomicdb/docs/queue/#settings";

/// v1 `preferences._parse_pick`: a campaign select's value: `''` follows the
/// account (`None`) where that exists, `0` (or anything unreadable) is none,
/// a number is that campaign.
pub fn parse_pick(raw: &str, allow_inherit: bool) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() && allow_inherit {
        return None;
    }
    match raw.parse::<i64>() {
        Ok(v) => Some(if v > 0 { v } else { 0 }),
        Err(_) if allow_inherit => None,
        Err(_) => Some(0),
    }
}

/// v1 `preferences._worker_label`: `lesha-desk-atomicdb` -> `desk`.
pub fn worker_label(user: &str, machine: &str) -> String {
    let mut label = machine;
    let prefix = format!("{user}-");
    if label.starts_with(&prefix) && label.len() > prefix.len() {
        label = &label[prefix.len()..];
    }
    if label.ends_with("-atomicdb") && label.len() > "-atomicdb".len() {
        label = &label[..label.len() - "-atomicdb".len()];
    }
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let l = squash(label);
    if !l.is_empty() {
        return l;
    }
    let m = squash(machine);
    if m.is_empty() { "(no name)".into() } else { m }
}

/// A machine's order choices, said on hover (the page's old definitions).
const MODE_QUEUE: &str = "This machine takes the shared queue with no preference for you or the share list.";
const MODE_MINE: &str = "Only your requests and the share list's, then the campaign. It waits idle when there is nothing of those.";
const MODE_HOUSE: &str = "Serves the server's own tasks first, then the normal queue.";

fn worker_row(w: &SettingsWorker, s: &AccountSettings) -> AnyView {
    let label = worker_label(&s.user, &w.machine);
    let order_name = serve_order_name(&s.serve_order);
    let account_campaign =
        s.serve_campaign.and_then(|id| s.campaigns.iter().find(|c| c.0 == id)).map(|c| c.1.clone()).unwrap_or_else(|| "no campaign".into());
    let seen = if w.seen.is_empty() { "not seen lately".to_string() } else { format!("seen {}", w.seen) };
    let account_share = if s.serve_for.trim().is_empty() { "nobody".to_string() } else { s.serve_for.clone() };
    let options = s
        .campaigns
        .iter()
        .map(|(id, name)| {
            let id_s = id.to_string();
            view! { <option value=id_s.clone() selected={w.campaign == id_s}>{name.clone()}</option> }
        })
        .collect_view();
    view! {
        <li>
            <input type="hidden" name="worker" value=w.machine.clone()/>
            <div class="worker-serving-head">
                <span class="worker-serving-name" title=w.machine.clone()>{label.clone()}</span>" "
                <span class="worker-serving-seen">{seen}</span>
            </div>
            <div class="worker-serving-picks">
                <label class="worker-serving-pick"><span>"Order"</span>" "
                    <select name=format!("mode:{}", w.machine) aria-label=format!("{label}: order")>
                        <option value="" selected=w.mode.is_empty()>{format!("Same as account ({order_name})")}</option>
                        <option value="server" selected={w.mode == "server"} title=MODE_QUEUE>"Queue order"</option>
                        <option value="personal" selected={w.mode == "personal"} title=MODE_MINE>"Mine only"</option>
                        <option value="house" selected={w.mode == "house"} title=MODE_HOUSE>"House first"</option>
                    </select></label>" "
                <label class="worker-serving-pick"><span>"Campaign"</span>" "
                    <select name=format!("campaign:{}", w.machine) aria-label=format!("{label}: campaign")>
                        <option value="" selected=w.campaign.is_empty()>{format!("Same as account ({account_campaign})")}</option>
                        <option value="0" selected={w.campaign == "0"}>"No campaign"</option>
                        {options}
                    </select></label>" "
                <label class="worker-serving-pick worker-serving-share"><span>"Share with"</span>" "
                    <input type="text" name=format!("share:{}", w.machine) value=w.share.clone() maxlength="500"
                        placeholder=format!("Same as account ({account_share})") autocomplete="off" spellcheck="false"
                        list="acct-names" data-names="" aria-label=format!("{label}: share with")/></label>
            </div>
        </li>
    }
    .into_any()
}

/// Centipawns as the settings form shows them: `100 -> "1"`, `120 -> "1.2"`.
fn pawns(cp: u32) -> String {
    format!("{}", f64::from(cp) / 100.0)
}

/// The form's pawns in centipawns, 0.1 to 50; anything unreadable is 1.
pub fn parse_pawns(v: &str) -> u32 {
    let p: f64 = v.trim().replace(',', ".").parse().unwrap_or(1.0);
    if p.is_finite() { (p.clamp(0.1, 50.0) * 100.0).round() as u32 } else { 100 }
}

/// The shortest mate worth a notice, in moves: blank, or anything that is not
/// a whole number above 1, is every mate.
pub fn parse_moves(v: &str) -> u32 {
    v.trim().parse::<u32>().ok().filter(|&n| n > 1).map_or(0, |n| n.min(999))
}

pub fn render(s: AccountSettings, saved: bool) -> Page {
    let mut names = s.names.clone();
    for word in ["anonymous", "house"] {
        if !names.iter().any(|n| n == word) {
            names.push(word.into());
        }
    }
    let names_json = super::json_script(&serde_json::to_string(&names).unwrap_or_else(|_| "[]".into()));
    let body = html(move || {
        let order = s.serve_order.clone();
        let campaign = s.serve_campaign.map(|c| c.to_string()).unwrap_or_default();
        let campaign_options = s
            .campaigns
            .iter()
            .map(|(id, name)| {
                let id_s = id.to_string();
                view! { <option value=id_s.clone() selected={campaign == id_s}>{name.clone()}</option> }
            })
            .collect_view();
        let recent: Vec<&SettingsWorker> = s.workers.iter().filter(|w| w.recent).collect();
        let older: Vec<&SettingsWorker> = s.workers.iter().filter(|w| !w.recent).collect();
        let per_machine = (!s.workers.is_empty()).then(|| {
            let recent_list = if recent.is_empty() {
                view! { <p class="acct-hint">{format!("No machine of yours has connected in the last {RECENT_DAYS} days.")}</p> }.into_any()
            } else {
                view! { <ul class="worker-serving-list">{recent.iter().map(|w| worker_row(w, &s)).collect_view()}</ul> }.into_any()
            };
            let older_list = (!older.is_empty()).then(|| {
                view! {
                    <details class="worker-serving-older">
                        <summary>{format!("Older machines ({})", older.len())}</summary>
                        <p class="acct-hint">{format!("Not seen in the last {RECENT_DAYS} days. Their settings apply again if they reconnect.")}</p>
                        <ul class="worker-serving-list">{older.iter().map(|w| worker_row(w, &s)).collect_view()}</ul>
                    </details>
                }
            });
            // Folded by default (seaside_cliff, 9-Dec-2026): Save stays in
            // reach; the definitions moved to the options' hover and the docs.
            view! {
                <details class="acct-group worker-serving">
                    <summary>{format!("Per machine ({})", s.workers.len())}</summary>
                    <p class="acct-hint acct-intro">"Each machine follows the account unless changed here. "<code>"nobody"</code>" shares it with no one. "
                        <a href=DOCS>"Details"</a></p>
                    {recent_list}
                    {older_list}
                </details>
            }
        });
        let tick = saved.then(|| {
            view! {
                " "<span class="acct-saved" role="status" aria-label="Saved"><svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"><path d="M5 12.5l4.5 4.5L19 7.5" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"></path></svg></span>
            }
        });
        view! {
            <h2 style="margin-top:0">"Account settings"</h2>
            <form class="notif-settings acct-settings" method="post" action="/atomicdb/notifications/settings/">
                <input type="hidden" name="csrfmiddlewaretoken" value=""/>
                <fieldset class="acct-group" title="About the positions you request. Low-priority requests made through the API never notify">
                    <legend>"Notify me when"</legend>
                    <input type="hidden" name="n_mate" value="0"/>
                    <div class="acct-unanalysed"><label class="acct-check" style="display:inline-flex" title="A position you requested is solved: a mate, or a draw"><input type="checkbox" name="n_mate" value="1" checked=s.notices.mate/>
                        " A mate is found, of at least"</label>" "
                        <input type="number" name="n_mate_min" min="1" max="999" step="1" inputmode="numeric" aria-label="Moves"
                            title="Shorter mates are not told. Blank is every mate. Draws, and the lines you follow, are always told"
                            value=Some(s.notices.mate_min).filter(|&n| n > 0).map(|n| n.to_string()).unwrap_or_default() placeholder="1" style="width:5em"/>" moves"</div>
                    <input type="hidden" name="n_eval" value="0"/>
                    <div class="acct-unanalysed"><label class="acct-check" style="display:inline-flex" title="The eval of a position you requested, before and after the search. The same number of pawns counts for the lines you follow"><input type="checkbox" name="n_eval" value="1" checked=s.notices.eval/>
                        " The eval moves by at least"</label>" "
                        <input type="number" name="n_eval_by" min="0.1" max="50" step="0.1" inputmode="decimal" aria-label="Pawns"
                            value=pawns(s.notices.eval_cp) style="width:5em"/>" pawns"</div>
                    <input type="hidden" name="n_batch" value="0"/>
                    <label class="acct-check" title="All the positions you requested one after another are done, or a sweep of yours ended"><input type="checkbox" name="n_batch" value="1" checked=s.notices.batch/>
                        " A batch of requests or a sweep is done"</label>
                    <input type="hidden" name="n_single" value="0"/>
                    <label class="acct-check"><input type="checkbox" name="n_single" value="1" checked=s.notices.single/>
                        " Any single analysis is done"</label>
                    <input type="hidden" name="n_workers" value="0"/>
                    <label class="acct-check" title="A worker of yours has sent nothing for 30 minutes. One notice for all of them"><input type="checkbox" name="n_workers" value="1" checked=s.notices.workers/>
                        " The workers on one of my computers stop"</label>
                </fieldset>
                <fieldset class="acct-group">
                    <legend>"My requests"</legend>
                    <input type="hidden" name="lifo" value="0"/>
                    <label class="acct-check" title="Each new request goes ahead of your older ones. Other people's requests keep their turn"><input type="checkbox" name="lifo" value="1" id="lifo-queue" checked=s.lifo/>
                        " Newest first in my queue"</label>
                    <input type="hidden" name="discreet" value="0"/>
                    <div class="with-help">
                    <label class="acct-check" title=DISCREET_TITLE><input type="checkbox" name="discreet" value="1" id="discreet" checked=s.discreet/>
                        " Discreet requests"</label>
                        {super::help("About discreet requests", DISCREET_HINT)}
                    </div>
                    <div class="with-help acct-unanalysed"><label for="unanalysed">"\"Request N unanalysed\" asks for"</label>" "
                        <input type="number" id="unanalysed" name="unanalysed" min="1" max=UNANALYSED_MAX.to_string() step="1" inputmode="numeric"
                            value=s.unanalysed.map(|n| n.to_string()).unwrap_or_default() placeholder="all" style="width:5em"/>
                        " replies"
                        {super::help("About this number", format!("Blank asks for all of them, up to {UNANALYSED_MAX} a click. Replies already waiting are skipped."))}</div>
                </fieldset>
                <fieldset class="acct-group serve-order">
                    <legend>"What my workers take first"</legend>
                    <p class="acct-hint acct-intro">"The order among people's requests. "<a href=DOCS>"How each choice works"</a></p>
                    <div class="serve-order-choices">
                        <label title="Your requests and the accounts you share with, then everyone else's"><input type="radio" name="serve_order" value="own" checked={order == "own"}/><span>"Mine first"</span></label>" "
                        <label title="Your requests, then the accounts you share with, then everyone else's"><input type="radio" name="serve_order" value="mine" checked={order == "mine"}/><span>"Mine, then shared"</span></label>" "
                        <label title="The shared queue as everyone sees it. Yours wait their turn and the share list is not used"><input type="radio" name="serve_order" value="queue" checked={order == "queue"}/><span>"Queue order"</span></label>" "
                        <label title="The accounts you share with, then everyone else's, yours last"><input type="radio" name="serve_order" value="others" checked={order == "others"}/><span>"Others first"</span></label>
                    </div>
                    <div class="serve-for">
                        <div class="with-help"><label for="serve-for">"Share my workers with"</label>{super::help("About sharing", view! {
                            <p><strong>"Mine first"</strong>": their requests count like yours."</p>
                            <p><strong>"Mine, then shared"</strong>": they get a machine only when none of yours waits."</p>
                            <p>"Write "<code>"anonymous"</code>" for requests made without an account, and "<code>"house"</code>" for the server's own lists, like the main lines."</p>
                        })}</div>
                        <input id="serve-for" name="serve_for" value=s.serve_for.clone() maxlength="500" placeholder="Account names, comma separated"
                            autocomplete="off" spellcheck="false" list="acct-names" data-names=""/>
                    </div>
                    <p class="serve-campaign" title="When none of the requests above is waiting, your workers take this campaign's positions before the server's other exploration work"><label for="serve-campaign">"With no request to take, explore"</label>" "
                        <select id="serve-campaign" name="serve_campaign">
                            <option value="0">"No campaign"</option>
                            {campaign_options}
                        </select></p>
                </fieldset>
                {per_machine}
                <p class="acct-save"><button type="submit" class="reqbtn">"Save"</button>{tick}</p>
            </form>
            // The names the share fields complete to (seaside_cliff,
            // 9-Dec-2026): share-names.js completes the last name typed.
            <datalist id="acct-names"></datalist>
            <script type="application/json" id="acct-names-data" inner_html=names_json></script>
        }
    });
    Page {
        meta: Meta { title: "Account settings \u{b7} AtomicDB".into(), ..Default::default() },
        main_class: "",
        body,
        scripts: vec!["share-names.js"],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pawns_and_back() {
        assert_eq!((pawns(100), pawns(120), pawns(50)), ("1".into(), "1.2".into(), "0.5".into()));
        for (v, cp) in [("1", 100), ("1.2", 120), (" 0,5 ", 50), ("0", 10), ("999", 5_000), ("x", 100), ("NaN", 100)] {
            assert_eq!(parse_pawns(v), cp, "{v}");
        }
    }

    #[test]
    fn the_shortest_mate_to_tell() {
        for (v, n) in [("10", 10), (" 7 ", 7), ("", 0), ("1", 0), ("0", 0), ("-3", 0), ("x", 0), ("5000", 999)] {
            assert_eq!(parse_moves(v), n, "{v}");
        }
    }

    #[test]
    fn labels_like_v1() {
        assert_eq!(worker_label("lesha", "lesha-desk-atomicdb"), "desk");
        assert_eq!(worker_label("lesha", "lesha-atomicdb"), "atomicdb");
        assert_eq!(worker_label("lesha", "box  two\tthree"), "box two three");
        assert_eq!(worker_label("lesha", "   "), "(no name)");
    }

    #[test]
    fn machine_share_round_trips() {
        assert_eq!(parse_machine_share("  "), None);
        assert_eq!(parse_machine_share(" , "), None);
        assert_eq!(parse_machine_share("Nobody"), Some(vec![]));
        assert_eq!(parse_machine_share("none"), Some(vec![]));
        assert_eq!(parse_machine_share("ally, Bob ally"), Some(vec!["ally".to_string(), "Bob".to_string()]));
        assert_eq!(machine_share_text(None), "");
        assert_eq!(machine_share_text(Some(&[])), "nobody");
        assert_eq!(machine_share_text(Some(&["ally".to_string(), "Bob".to_string()])), "ally, Bob");
    }

    #[test]
    fn each_machine_has_a_share_field() {
        let s = AccountSettings {
            user: "jean".into(),
            serve_for: String::new(),
            workers: vec![
                SettingsWorker {
                    machine: "jean-a".into(),
                    recent: true,
                    seen: "1 minute ago".into(),
                    share: "Friend".into(),
                    ..Default::default()
                },
                SettingsWorker { machine: "jean-b".into(), recent: true, seen: "1 minute ago".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let html = render(s, false).body;
        assert!(html.contains(r#"name="share:jean-a""#), "{html}");
        assert!(html.contains(r#"value="Friend""#), "{html}");
        assert!(html.contains(r#"name="share:jean-b""#), "{html}");
        assert!(html.contains("Same as account (nobody)"), "{html}");
    }

    /// seaside_cliff, 9-Dec-2026.
    #[test]
    fn the_unanalysed_default_parses_and_renders() {
        assert_eq!(parse_unanalysed(""), None);
        assert_eq!(parse_unanalysed(" 0 "), None);
        assert_eq!(parse_unanalysed("-3"), None);
        assert_eq!(parse_unanalysed("abc"), None);
        assert_eq!(parse_unanalysed(" 5 "), Some(5));
        assert_eq!(parse_unanalysed("1000"), Some(UNANALYSED_MAX));
        let html = render(AccountSettings { user: "sea".into(), unanalysed: Some(5), ..Default::default() }, false).body;
        assert!(html.contains(r#"name="unanalysed""#) && html.contains(r#"value="5""#), "{html}");
        let blank = render(AccountSettings { user: "sea".into(), ..Default::default() }, false).body;
        assert!(blank.contains(r#"placeholder="all""#), "{blank}");
    }

    /// jean_heibig, 21-Dec-2026: the checkbox, with its hidden twin.
    #[test]
    fn the_discreet_checkbox_shows_the_setting() {
        let on = render(AccountSettings { user: "jean".into(), discreet: true, ..Default::default() }, false).body;
        assert!(on.contains(r#"<input type="hidden" name="discreet" value="0">"#), "{on}");
        let tag = on.split(r#"id="discreet""#).nth(1).and_then(|t| t.split('>').next()).unwrap_or_default().to_string();
        assert!(tag.contains("checked"), "{on}");
        assert!(on.contains("Discreet requests") && on.contains(DISCREET_HINT), "{on}");
        let off = render(AccountSettings { user: "jean".into(), ..Default::default() }, false).body;
        let tag = off.split(r#"id="discreet""#).nth(1).and_then(|t| t.split('>').next()).unwrap_or_default().to_string();
        assert!(!tag.contains("checked"), "{off}");
    }

    /// seaside_cliff, 9-Dec-2026: the machines fold, the definitions go to
    /// the docs, the share fields complete to known names.
    #[test]
    fn machines_fold_and_share_fields_complete() {
        let s = AccountSettings {
            user: "jean".into(),
            names: vec!["Torom".into(), "seaside_cliff".into()],
            workers: vec![SettingsWorker { machine: "jean-a".into(), recent: true, seen: "1 minute ago".into(), ..Default::default() }],
            ..Default::default()
        };
        let page = render(s, false);
        assert_eq!(page.scripts, vec!["share-names.js"]);
        let html = page.body;
        assert!(html.contains("<details class=\"acct-group worker-serving\"") && html.contains("Per machine (1)"), "{html}");
        assert!(!html.contains("acct-defs"), "{html}");
        assert!(html.contains(DOCS), "{html}");
        assert!(
            html.contains(r#"id="acct-names-data""#) && html.contains("seaside_cliff") && html.contains(r#""anonymous","house"]"#),
            "{html}"
        );
        assert_eq!(html.matches(r#"list="acct-names""#).count(), 2, "account and machine share fields: {html}");
    }

    #[test]
    fn a_machine_can_be_set_to_house_first() {
        let s = AccountSettings {
            user: "jean".into(),
            workers: vec![SettingsWorker {
                machine: "jean-a".into(),
                mode: "house".into(),
                recent: true,
                seen: "1 minute ago".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let html = render(s, false).body;
        assert!(html.contains("House first"), "{html}");
        assert!(
            html.contains("Serves the server&#x27;s own tasks first, then the normal queue.")
                || html.contains("Serves the server's own tasks first, then the normal queue."),
            "{html}"
        );
        let at = html.find(r#"value="house""#).expect("a House option");
        assert!(html[at..].split('>').next().unwrap().contains("selected"), "{html}");
    }
}
