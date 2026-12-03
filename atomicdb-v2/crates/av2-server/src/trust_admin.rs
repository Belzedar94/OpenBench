//! The operator's door to the trusted-account list (REV-2.1, the closure
//! trust gate), on the loopback-only admin listener (docs/ops.md):
//!
//! ```text
//! POST /admin/trust-add?username=NAME&note=TEXT
//! POST /admin/trust-remove?username=NAME
//! ```
//!
//! v1 had `manage.py atomicdb_trust add|remove`; until the cut-over the v1
//! follower mirrored v1's `TrustedAccount` rows into v2 (`follow.rs`).  Each
//! call is one people-door input (`MetaOp::TrustAdd` / `TrustRemove`): it is
//! logged, so a restart rebuilds it (`restart::restore_people`), and the
//! writer applies it to the same `SharedPeople` the lander reads at every
//! preparation, so the next landing prepared after the answer sees it.
//!
//! Usernames are trimmed and case-sensitive (as v1's filter).  With an
//! account source (`--django-db`), an add of a name that is not an active
//! account is refused with the case-insensitive near-matches.

use crate::Service;
use crate::people::{PeopleInput, SharedPeople};
use crate::pipeline::{PipelineInput, PipelineOutput};
use crate::selector::AccountsLook;
use av2_facts::meta::MetaOp;
use serde_json::{Value, json};
use std::sync::Arc;

type Svc = Service<PipelineInput, PipelineOutput>;

/// Install both routes on `svc`'s admin listener.  `people` is the writer's
/// people tables (`PipelineRules::people`), `accounts` the active accounts
/// (`api::django::accounts_look`), when the server has them.
pub fn register(svc: &Arc<Svc>, people: SharedPeople, accounts: Option<AccountsLook>) {
    let (weak, p, a) = (Arc::downgrade(svc), people.clone(), accounts);
    svc.add_admin(
        "/admin/trust-add",
        Box::new(move |q: &str| {
            let Some(s) = weak.upgrade() else { return Err((503, "stopping".into())) };
            add(&s, &p, a.as_ref(), q, now_ms())
        }),
    );
    let weak = Arc::downgrade(svc);
    svc.add_admin(
        "/admin/trust-remove",
        Box::new(move |q: &str| {
            let Some(s) = weak.upgrade() else { return Err((503, "stopping".into())) };
            remove(&s, &people, q, now_ms())
        }),
    );
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `POST /admin/trust-add?username=NAME&note=TEXT`.
pub fn add(svc: &Svc, people: &SharedPeople, accounts: Option<&AccountsLook>, query: &str, now: i64) -> Result<Value, (u16, String)> {
    let username = username(query)?;
    let note = param(query, "note").unwrap_or_default();
    if let Some(look) = accounts {
        let names = look().map_err(|e| (503, format!("cannot read the accounts: {e}")))?;
        if !names.iter().any(|n| *n == username) {
            let near = near_matches(&username, &names);
            let hint = if near.is_empty() { String::new() } else { format!(" (did you mean: {})", near.join(", ")) };
            return Err((404, format!("no active account named {username:?}{hint}")));
        }
    }
    if trusted(people).iter().any(|n| *n == username) {
        return Ok(answer(people, &username, false));
    }
    submit(svc, now, MetaOp::TrustAdd { username: username.clone(), note })?;
    Ok(answer(people, &username, true))
}

/// `POST /admin/trust-remove?username=NAME`.
pub fn remove(svc: &Svc, people: &SharedPeople, query: &str, now: i64) -> Result<Value, (u16, String)> {
    let username = username(query)?;
    let list = trusted(people);
    if !list.iter().any(|n| *n == username) {
        let mut v = answer(people, &username, false);
        v["note"] = json!("not in the trusted list");
        v["near"] = json!(near_matches(&username, &list));
        return Ok(v);
    }
    submit(svc, now, MetaOp::TrustRemove { username: username.clone() })?;
    Ok(answer(people, &username, true))
}

fn submit(svc: &Svc, now: i64, op: MetaOp) -> Result<(), (u16, String)> {
    let ack = svc.submit_wait(PipelineInput::People(Box::new(PeopleInput::Meta { now, op }))).map_err(|e| (503, e.to_string()))?;
    match ack.output {
        PipelineOutput::People(o) if o.logged() => Ok(()),
        PipelineOutput::People(o) => Err((409, format!("the writer refused it: {}", o.status))),
        other => Err((500, format!("unexpected writer output {other:?}"))),
    }
}

fn trusted(people: &SharedPeople) -> Vec<String> {
    people.read().unwrap_or_else(|e| e.into_inner()).trusted.iter().cloned().collect()
}

fn answer(people: &SharedPeople, username: &str, changed: bool) -> Value {
    json!({"ok": true, "username": username, "changed": changed, "trusted": trusted(people)})
}

fn username(query: &str) -> Result<String, (u16, String)> {
    let u = param(query, "username").map(|u| u.trim().to_string()).unwrap_or_default();
    if u.is_empty() { Err((400, "username=NAME is required".into())) } else { Ok(u) }
}

/// The value of `name` in a query string, URL-decoded (`+` is a space).
pub fn param(query: &str, name: &str) -> Option<String> {
    query.split('&').filter_map(|kv| kv.split_once('=').or(Some((kv, "")))).find(|(k, _)| decode(k) == name).map(|(_, v)| decode(v))
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() => {
                let hex = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
                out.push(hex(b[i + 1]) * 16 + hex(b[i + 2]));
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The names equal to `username` ignoring case, or containing it (or
/// contained in it) ignoring case: at most 10, sorted.
pub fn near_matches(username: &str, names: &[String]) -> Vec<String> {
    let u = username.to_lowercase();
    let mut exact: Vec<String> = names.iter().filter(|n| n.to_lowercase() == u).cloned().collect();
    let mut near: Vec<String> = names
        .iter()
        .filter(|n| {
            let l = n.to_lowercase();
            l != u && u.len() >= 3 && (l.contains(&u) || (l.len() >= 3 && u.contains(&l)))
        })
        .cloned()
        .collect();
    exact.sort();
    near.sort();
    exact.extend(near);
    exact.truncate(10);
    exact
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceConfig;
    use crate::pipeline::PipelineRules;
    use av2_store::{Config, Store};

    fn cfg() -> Config {
        Config {
            durable: false,
            background_checkpoint: false,
            prealloc: false,
            shard_bits: 2,
            initial_positions: 1024,
            ..Config::default()
        }
    }

    #[test]
    fn query_decoding_and_near_matches() {
        assert_eq!(param("username=%20neo+arc%2B&note=a%26b", "username").as_deref(), Some(" neo arc+"));
        assert_eq!(param("username=x&note=a%26b", "note").as_deref(), Some("a&b"));
        assert_eq!(param("note=x", "username"), None);
        assert_eq!(param("username=bad%zz%4", "username").as_deref(), Some("bad%zz%4"));
        let names: Vec<String> = ["NeoArcturus42", "neoarcturus", "alice", "neoarcturus42x"].iter().map(|s| s.to_string()).collect();
        assert_eq!(near_matches("neoarcturus42", &names), vec!["NeoArcturus42", "neoarcturus", "neoarcturus42x"]);
        assert!(near_matches("bob", &names).is_empty());
    }

    /// Add over the loopback listener: listed, the lander's closure gate
    /// trusts the account at once; remove: gone; a restart replays the log
    /// and keeps what was added.
    #[test]
    fn add_remove_and_restart() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::create(d.path(), cfg()).unwrap();
        let rules = PipelineRules::with_defaults(av2_model::PosId(0));
        let people = rules.people.clone();
        let scfg = ServiceConfig { metrics_addr: Some("127.0.0.1:0".into()), ..ServiceConfig::default() };
        let svc: Arc<Svc> = Service::start(store, rules, scfg).unwrap();
        let accounts: AccountsLook = Arc::new(|| Ok(vec!["neoarcturus42".into(), "NeoArc".into(), "alice".into(), "bob".into()]));
        register(&svc, people.clone(), Some(accounts));
        let addr = svc.metrics_addr().unwrap();
        let call = |path: &str| {
            let (code, body) = crate::http::call(addr, "POST", path).unwrap();
            (code, serde_json::from_str::<Value>(&body).unwrap_or(Value::Null))
        };
        let lander = crate::landing::Lander::new(svc.reader()).with_people(people.clone());
        assert!(!(lander.trust)("neoarcturus42"));

        let (code, v) = call("/admin/trust-add?username=%20neoarcturus42%20&note=owner+approved");
        assert_eq!(code, 200, "{v}");
        assert_eq!((v["ok"].as_bool(), v["username"].as_str(), v["changed"].as_bool()), (Some(true), Some("neoarcturus42"), Some(true)));
        assert_eq!(v["trusted"], json!(["neoarcturus42"]));
        assert!((lander.trust)("neoarcturus42"), "the closure gate trusts it at once");
        assert!(people.read().unwrap().trust_set().account_trusted("neoarcturus42"));
        assert!(!(lander.trust)("NeoArcturus42"), "case-sensitive");
        // Again: no second op.
        let (code, v) = call("/admin/trust-add?username=neoarcturus42");
        assert_eq!((code, v["changed"].as_bool()), (200, Some(false)));
        // Unknown account: refused with the near-matches; empty: refused.
        let (code, v) = call("/admin/trust-add?username=NEOARC");
        assert_eq!(code, 404);
        assert!(v["error"].as_str().unwrap().contains("NeoArc"), "{v}");
        assert_eq!(call("/admin/trust-add?username=%20%20").0, 400);
        assert_eq!(call("/admin/trust-remove").0, 400);
        // Add and remove bob.
        assert_eq!(call("/admin/trust-add?username=bob").0, 200);
        let (code, v) = call("/admin/trust-remove?username=bob");
        assert_eq!((code, v["changed"].as_bool()), (200, Some(true)));
        assert_eq!(v["trusted"], json!(["neoarcturus42"]));
        assert!(!(lander.trust)("bob"));
        let (code, v) = call("/admin/trust-remove?username=Bob");
        assert_eq!((code, v["changed"].as_bool(), v["near"].clone()), (200, Some(false), json!([])));
        drop(lander);
        drop(svc.shutdown());

        // A restart (no projection: every frame replayed) keeps them.
        let (restored, frames) = crate::restart::restore_people(d.path(), None).unwrap();
        assert!(frames >= 3);
        assert!(restored.trusted.contains("neoarcturus42") && !restored.trusted.contains("bob"));
        assert!(restored.trust_set().account_trusted("neoarcturus42"));
    }
}
