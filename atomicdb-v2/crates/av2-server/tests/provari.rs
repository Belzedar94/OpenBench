//! `POST /atomicdb/api/proof` (docs/specs/provari-certificates.md, phase 1)
//! end to end through `api::handle`: closed unless the door is configured;
//! open, jean's M<=16 seeds its position and closes it as SOLVE / PROVARI,
//! a byte-mutated copy is rejected and changes nothing.
//!
//! The open half needs the pinned binary: `AV2_PROVARI_BIN` (and its pin
//! `AV2_PROVARI_SHA256`, or the file's own hash); without it, it is skipped.

#![cfg(feature = "api")]

use av2_model::{Closure, GraphRead, Key, Proof, Status};
use av2_prepare::provari_check::{Checker, Sandbox, file_sha256};
use av2_server::api::http::Req;
use av2_server::api::proof::ProvariDoor;
use av2_server::api::{self, ApiState, django};
use av2_server::pipeline::PipelineRules;
use av2_server::{Service, ServiceConfig};
use std::path::PathBuf;
use std::sync::Arc;

const FEN: &str = "rnb1kbnr/pppp1ppp/5q2/4p3/3P4/5N2/PPP1PPPP/RNBQKB1R w KQkq - 1 3";

fn proof() -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../av2-prepare/tests/fixtures/provari/jean-m16.pvr");
    std::fs::read(path).unwrap()
}

fn upload(fields: &[(&str, &str)], file: &[u8]) -> Req {
    let b = "av2boundary7";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{b}\r\nContent-Disposition: form-data; name=\"proof\"; filename=\"proof.pvr\"\r\nContent-Type: application/octet-stream\r\n\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(file);
    body.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
    Req {
        method: "POST".into(),
        path: "/atomicdb/api/proof".into(),
        headers: vec![("content-type".into(), format!("multipart/form-data; boundary={b}"))],
        body,
        ..Req::default()
    }
}

struct World {
    st: ApiState,
    svc: Arc<api::Svc>,
    dir: tempfile::TempDir,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = av2_store::Store::create(
        &dir.path().join("db"),
        av2_store::Config { seg_bytes: 1 << 20, prealloc: false, initial_positions: 4096, shard_bits: 4, ..av2_store::Config::default() },
    )
    .unwrap();
    let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
    let (queue, _stale) = api::install_publisher(&mut rules);
    let svc: Arc<api::Svc> =
        Service::start(store, rules, ServiceConfig { max_batch: 16, metrics_addr: None, ..ServiceConfig::default() }).unwrap();
    let mut st = ApiState::new(svc.clone(), queue);
    let accounts = dir.path().join("accounts.sqlite3").to_string_lossy().into_owned();
    django::create_test_database(&accounts, &[("jean", "pw", true, false)]).unwrap();
    st.accounts = Arc::new(django::DjangoAccounts::open(&accounts, "s".into()).unwrap());
    World { st, svc, dir }
}

impl World {
    fn finish(self) {
        // The state (the service, the accounts file) before the directory:
        // Windows cannot delete files still open or mapped.
        drop(self.st);
        drop(self.svc);
        drop(self.dir);
    }
}

const AUTH: [(&str, &str); 2] = [("username", "jean"), ("password", "pw")];

#[test]
fn the_door_is_closed_by_default() {
    let w = world();
    let mut fields = AUTH.to_vec();
    fields.push(("fen", FEN));
    let r = api::handle(&w.st, &upload(&fields, &proof())).unwrap();
    assert_eq!(r.status, 404, "{}", String::from_utf8_lossy(&r.body));
    // The flag off (or anything but 1) keeps it closed whatever else is set.
    for flag in [None, Some("0"), Some("yes")] {
        let get = |k: &str| match k {
            "AV2_PROVARI" => flag.map(String::from),
            "AV2_PROVARI_BIN" => Some("provari".into()),
            "AV2_PROVARI_SHA256" => Some("0".repeat(64)),
            _ => None,
        };
        assert!(ProvariDoor::from_env(&get, None, 6).is_none());
    }
    // On, a binary that does not match its pin keeps it closed too.
    if let Ok(bin) = std::env::var("AV2_PROVARI_BIN") {
        let get = |k: &str| match k {
            "AV2_PROVARI" => Some("1".into()),
            "AV2_PROVARI_BIN" => Some(bin.clone()),
            "AV2_PROVARI_SHA256" => Some("0".repeat(64)),
            "AV2_PROVARI_SANDBOX" => Some("none".into()),
            _ => None,
        };
        assert!(ProvariDoor::from_env(&get, None, 6).is_none());
    }
    w.finish();
}

#[test]
fn an_accepted_proof_seeds_and_closes_its_position() {
    let Some(bin) = std::env::var("AV2_PROVARI_BIN").ok().filter(|s| !s.is_empty()) else {
        eprintln!("skipped: AV2_PROVARI_BIN is not set");
        return;
    };
    let pin = std::env::var("AV2_PROVARI_SHA256").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| file_sha256(bin.as_ref()).unwrap());
    let mut w = world();
    let mut checker = Checker::new(PathBuf::from(&bin), &pin, Sandbox::None).unwrap();
    checker.work_dir = w.dir.path().to_path_buf();
    w.st.provari = Some(Arc::new(ProvariDoor::new(checker)));
    let key = Key::of_canonical_fen(&av2_chess::canonical_fen(FEN));

    // Without an account: refused before any check.
    let r = api::handle(&w.st, &upload(&[("fen", FEN)], &proof())).unwrap();
    assert_eq!(r.status, 403, "{}", String::from_utf8_lossy(&r.body));

    let mut fields = AUTH.to_vec();
    fields.push(("fen", FEN));
    // A byte-mutated copy: rejected, nothing written to the tree.
    let mut bad = proof();
    let at = bad.len() / 2;
    bad[at] ^= 0x5a;
    let r = api::handle(&w.st, &upload(&fields, &bad)).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(v["status"], "rejected", "{v}");
    assert!(w.st.reader.read(|g| g.lookup(&key.fingerprint())).is_none());

    let r = api::handle(&w.st, &upload(&fields, &proof())).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["status"], "accepted", "{v}");
    assert_eq!((v["seeded"].as_bool(), v["outcome"].as_str(), v["bound"].as_i64()), (Some(true), Some("closed"), Some(16)));
    assert_eq!(v["mate_in"], 31);
    let core = w.st.reader.read(|g| g.lookup(&key.fingerprint()).map(|id| g.core(id))).unwrap();
    assert_eq!((core.status(), core.closure(), core.proof(), core.mate()), (Status::WhiteWin, Closure::Solve, Proof::Provari, Some(31)));
    w.finish();
}

struct Sessions;
impl django::Sessions for Sessions {
    fn user(&self, key: &str) -> Option<django::Account> {
        (key == "ana-session").then(|| django::Account { id: 1, username: "ana".into(), is_staff: false })
    }
}

/// The page's button (`proof-upload.js`): no password, the site's session
/// and Django's token in `X-CSRFToken`.
#[test]
fn the_page_uploads_with_its_session() {
    let Some(bin) = std::env::var("AV2_PROVARI_BIN").ok().filter(|s| !s.is_empty()) else {
        eprintln!("skipped: AV2_PROVARI_BIN is not set");
        return;
    };
    const CSRF: &str = "abcdefghijklmnopqrstuvwxyzABCDEF";
    let mut w = world();
    let mut checker = Checker::new(PathBuf::from(&bin), &file_sha256(bin.as_ref()).unwrap(), Sandbox::None).unwrap();
    checker.work_dir = w.dir.path().to_path_buf();
    w.st.provari = Some(Arc::new(ProvariDoor::new(checker)));
    w.st.sessions = Arc::new(Sessions);
    w.st.origin = "https://atomicdb.test".into();
    let from_page = |token: &str, session: &str| {
        let mut r = upload(&[("fen", FEN)], &proof());
        r.headers.push(("origin".into(), "https://atomicdb.test".into()));
        r.headers.push(("cookie".into(), format!("csrftoken={CSRF}; sessionid={session}")));
        r.headers.push(("x-csrftoken".into(), token.into()));
        r
    };
    let other = "ABCDEFabcdefghijklmnopqrstuvwxyz";
    for (token, session) in [(other, "ana-session"), (CSRF, "nobody")] {
        let r = api::handle(&w.st, &from_page(token, session)).unwrap();
        assert_eq!(r.status, 403, "{}", String::from_utf8_lossy(&r.body));
    }
    let r = api::handle(&w.st, &from_page(CSRF, "ana-session")).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!((r.status, v["status"].as_str(), v["outcome"].as_str()), (200, Some("accepted"), Some("closed")), "{v}");
    // The same file again: correct, and it changes nothing.
    let r = api::handle(&w.st, &from_page(CSRF, "ana-session")).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!((v["status"].as_str(), v["outcome"].as_str()), (Some("accepted"), Some("unchanged")), "{v}");
    w.finish();
}
