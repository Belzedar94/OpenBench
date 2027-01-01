//! Phase 1 of docs/specs/provari-certificates.md against the real pinned
//! binary: jean's two proofs (M<=16, M<=84) are accepted, byte-mutated
//! copies are rejected, a binary that does not match the pin is refused,
//! and the wall clock and the memory cap are enforced.
//!
//! The binary is `AV2_PROVARI_BIN` (provari 0.10.0, commit e9cfa8a3); its pin
//! is `AV2_PROVARI_SHA256`, or the file's own hash when that is unset.
//! Without `AV2_PROVARI_BIN` every test here returns at once (skipped).

use av2_prepare::provari_check::{Checker, Limits, PROVARI_COMMIT, PROVARI_VERSION, Sandbox, Verdict, file_sha256};
use std::path::PathBuf;
use std::time::Duration;

const M16_FEN: &str = "rnb1kbnr/pppp1ppp/5q2/4p3/3P4/5N2/PPP1PPPP/RNBQKB1R w KQkq - 1 3";
const M84_FEN: &str = "r3k2r/1p5p/2np2pB/p4b2/1PPP3b/5Q2/P4PPP/2KR3R w kq - 0 16";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/provari").join(name)).unwrap()
}

fn binary() -> Option<PathBuf> {
    let bin = std::env::var("AV2_PROVARI_BIN").ok().filter(|s| !s.is_empty())?;
    Some(PathBuf::from(bin))
}

fn checker() -> Option<Checker> {
    let Some(bin) = binary() else {
        eprintln!("skipped: AV2_PROVARI_BIN is not set");
        return None;
    };
    let pin = std::env::var("AV2_PROVARI_SHA256").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| file_sha256(&bin).unwrap());
    let mut c = Checker::new(bin, &pin, Sandbox::None).expect("the pinned binary");
    c.work_dir = tempfile_dir();
    Some(c)
}

fn tempfile_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("av2-provari-test-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn accepted(v: Verdict) -> av2_prepare::provari_check::Report {
    match v {
        Verdict::Accepted(r) => r,
        Verdict::Rejected(e) => panic!("rejected: {e}"),
    }
}

fn rejected(v: Verdict) -> String {
    match v {
        Verdict::Accepted(r) => panic!("accepted: {r:?}"),
        Verdict::Rejected(e) => e,
    }
}

#[test]
fn jeans_two_proofs_are_accepted() {
    let Some(c) = checker() else { return };
    let r = accepted(c.check(&fixture("jean-m16.pvr"), M16_FEN));
    assert_eq!((r.attacker_white, r.moves, r.tablebases, r.won_positions), (true, 16, 0, 19_000));
    assert_eq!(r.bound(), Some(16));
    assert_eq!((r.version.as_str(), r.commit.as_str()), (PROVARI_VERSION, PROVARI_COMMIT));
    assert_eq!(r.sha256, c.sha256);
    // A proof of format version 3.
    let r = accepted(c.check(&fixture("turned-v3.pvr"), "7K/4k3/8/8/2P5/8/8/6R1 w - - 44 1"));
    assert_eq!((r.attacker_white, r.moves, r.won_positions), (true, 8, 249));
    // The tree's canonical FEN (counters 0 1) is the same position.
    let r = accepted(c.check(&fixture("jean-m84.pvr"), &av2_chess::canonical_fen(M84_FEN)));
    assert_eq!((r.attacker_white, r.moves, r.won_positions), (true, 84, 651_124));
    assert_eq!(r.bound(), Some(84));
}

/// jean_heibig, 31-Dec-2026: a proof whose lines end in our own pawn tables of
/// 7 and 8 men.  The released provari refuses it; ours (`AV2_PROVARI_OWN_BIN`,
/// `AV2_PROVARI_OWN_TABLES` with `:` between the folders) reads the tables,
/// next to the Syzygy ones (`AV2_PROVARI_SYZYGY`).
#[test]
fn a_proof_that_ends_in_our_own_tables() {
    let Some(mut c) = checker() else { return };
    let (proof, fen) = (fixture("own-tables.pvr"), "8/8/1p1P3p/pP3Pp1/P5PP/8/8/2K2k2 b - - 0 1");
    assert!(rejected(c.check(&proof, fen)).contains("ends lines in 8-piece tablebases"));
    let own = |name: &str| std::env::var_os(name).filter(|s| !s.is_empty());
    let (Some(bin), Some(tables)) = (own("AV2_PROVARI_OWN_BIN"), own("AV2_PROVARI_OWN_TABLES")) else {
        eprintln!("skipped: AV2_PROVARI_OWN_BIN or AV2_PROVARI_OWN_TABLES is not set");
        return;
    };
    let bin = PathBuf::from(bin);
    c = Checker::new(bin.clone(), &file_sha256(&bin).unwrap(), Sandbox::None).unwrap();
    c.work_dir = tempfile_dir();
    let folders = |v: &std::ffi::OsStr| std::env::split_paths(v).collect::<Vec<PathBuf>>();
    let syzygy = own("AV2_PROVARI_SYZYGY").expect("AV2_PROVARI_SYZYGY goes with them");
    (c.tb_max_men, c.tablebases, c.own_tables) = (16, folders(&syzygy), folders(&tables));
    let r = accepted(c.check(&proof, fen));
    assert_eq!((r.attacker_white, r.moves, r.tablebases, r.bound()), (true, 10, 8, None));
    assert_eq!(r.version, format!("{PROVARI_VERSION}+own"));
    // Another position, and a changed line.
    assert!(rejected(c.check(&proof, "8/8/1p1P3p/pP3Pp1/P5PP/8/8/2K1k3 b - - 0 1")).contains("is not this position"));
    let mut bad = proof.clone();
    let at = bad.len() - 40;
    bad[at] ^= 0x5a;
    rejected(c.check(&bad, fen));
}

#[test]
fn byte_mutated_copies_are_rejected() {
    let Some(c) = checker() else { return };
    for (name, fen) in [("jean-m16.pvr", M16_FEN), ("jean-m84.pvr", M84_FEN)] {
        let good = fixture(name);
        let body = good.iter().position(|&b| b == b'\n').unwrap() + 1;
        let n = good.len() - body;
        // Bytes spread over the compressed move indices, each flipped alone.
        for k in 0..8 {
            let at = body + (n * k + n / 2) / 8;
            let mut bad = good.clone();
            bad[at] ^= 0x5a;
            let e = rejected(c.check(&bad, fen));
            assert!(!e.is_empty(), "{name} byte {at}");
        }
        // A truncated body.
        let e = rejected(c.check(&good[..good.len() - 7], fen));
        assert!(!e.is_empty());
        // A header that claims a shorter mate than its lines.
        let text = String::from_utf8_lossy(&good[..body]).into_owned();
        let moves = if name == "jean-m16.pvr" { "\"moves\":16" } else { "\"moves\":84" };
        let mut bad = text.replace(moves, "\"moves\":3").into_bytes();
        bad.extend_from_slice(&good[body..]);
        let e = rejected(c.check(&bad, fen));
        assert!(e.contains("provari"), "{e}");
    }
    // The right proof for another position.
    let e = rejected(c.check(&fixture("jean-m16.pvr"), M84_FEN));
    assert!(e.contains("is not this position"), "{e}");
}

#[test]
fn a_binary_that_does_not_match_the_pin_is_refused() {
    let Some(bin) = binary() else { return };
    // Refused at once.
    let e = Checker::new(bin.clone(), &"0".repeat(64), Sandbox::None).unwrap_err();
    assert!(e.contains("does not match the pinned sha256"), "{e}");
    // A copy pinned, then changed on disk: the next check refuses to run it.
    let dir = tempfile_dir().join("swap");
    std::fs::create_dir_all(&dir).unwrap();
    let copy = dir.join(bin.file_name().unwrap());
    std::fs::copy(&bin, &copy).unwrap();
    let mut c = Checker::new(copy.clone(), &file_sha256(&copy).unwrap(), Sandbox::None).unwrap();
    c.work_dir = dir.clone();
    accepted(c.check(&fixture("jean-m16.pvr"), M16_FEN));
    let mut bytes = std::fs::read(&copy).unwrap();
    bytes.push(0);
    std::fs::write(&copy, bytes).unwrap();
    let e = rejected(c.check(&fixture("jean-m16.pvr"), M16_FEN));
    assert!(e.contains("does not match the pinned sha256"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_wall_clock_is_enforced() {
    let Some(mut c) = checker() else { return };
    // The M84 check takes about 5 s.
    c.limits = Limits { wall: Duration::from_millis(500), ..Limits::default() };
    let t = std::time::Instant::now();
    let e = rejected(c.check(&fixture("jean-m84.pvr"), M84_FEN));
    assert!(e.contains("did not finish within 0.5 s"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    // Another one for a single check, as the operator's files have it.
    accepted(c.check_within(&fixture("jean-m84.pvr"), M84_FEN, Duration::from_secs(120)));
}

#[test]
fn the_memory_cap_is_enforced() {
    let Some(mut c) = checker() else { return };
    // The operating system's cap on the whole process, provari told it may
    // walk 10 GB: the process cannot get the memory and stops.
    c.limits = Limits { process_cap_mb: 40, ..Limits::default() };
    let e = rejected(c.check(&fixture("jean-m84.pvr"), M84_FEN));
    assert!(e.contains("without a verdict"), "{e}");
    // provari's own walk memory (`--memory`): 5,000 positions a MB.
    c.limits = Limits { memory_mb: 20, ..Limits::default() };
    let e = rejected(c.check(&fixture("jean-m84.pvr"), M84_FEN));
    assert!(e.contains("provari"), "{e}");
    // With the default limits the same proof passes.
    c.limits = Limits::default();
    accepted(c.check(&fixture("jean-m84.pvr"), M84_FEN));
}

/// The checks of the live service: in the namespaces, and with the same caps.
#[cfg(target_os = "linux")]
#[test]
fn the_sandbox_of_the_service() {
    let Some(mut c) = checker() else { return };
    c.sandbox = Sandbox::Namespaces;
    accepted(c.check(&fixture("jean-m16.pvr"), M16_FEN));
    let line = c.line(&fixture("jean-m16.pvr"), Duration::from_secs(60)).unwrap();
    assert!(line.is_object(), "{line}");
    c.limits = Limits { process_cap_mb: 40, ..Limits::default() };
    let e = rejected(c.check(&fixture("jean-m84.pvr"), M84_FEN));
    assert!(e.contains("without a verdict"), "{e}");
    c.limits = Limits { wall: Duration::from_millis(500), ..Limits::default() };
    let e = rejected(c.check(&fixture("jean-m84.pvr"), M84_FEN));
    assert!(e.contains("did not finish within 0.5 s"), "{e}");
}

#[test]
fn tablebase_proofs_past_the_servers_tables_are_refused() {
    // No binary needed: refused before provari runs.
    let c = Checker {
        bin: PathBuf::from("unused"),
        sha256: "0".repeat(64),
        sandbox: Sandbox::None,
        limits: Limits::default(),
        tablebases: Vec::new(),
        tb_max_men: 0,
        own_tables: Vec::new(),
        work_dir: std::env::temp_dir(),
    };
    let mut blob =
        format!("{{\"provari\":2,\"variant\":\"atomic\",\"root\":\"{M16_FEN}\",\"tablebases\":7,\"moves\":3,\"positions\":9}}\n")
            .into_bytes();
    blob.extend_from_slice(b"\x28\xb5\x2f\xfd");
    let e = rejected(c.check(&blob, M16_FEN));
    assert!(e.contains("7-piece tablebases"), "{e}");
    let e = rejected(c.check(&blob.iter().copied().chain(std::iter::repeat_n(0, 5 << 20)).collect::<Vec<_>>(), M16_FEN));
    assert!(e.contains("at most"), "{e}");
}
