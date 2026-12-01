//! SAN against the SAN pyffish printed for the av2-web fixture (41 positions
//! around the start position, every legal move; crates/av2-web/fixtures), and
//! SAN with check marks against python-chess (`tests/atomic_san.tsv`).

#[test]
fn san_matches_pyffish_on_the_web_fixture() {
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../av2-web/fixtures/explorer.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut n = 0;
    for p in v["positions"].as_array().unwrap() {
        let fen = p["fen"].as_str().unwrap();
        for pair in p["legal"].as_array().unwrap() {
            let (uci, san) = (pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
            assert_eq!(av2_chess::san(fen, uci).unwrap(), san, "{fen} {uci}");
            n += 1;
        }
    }
    assert!(n > 700, "{n} moves checked");
    assert!(av2_chess::san(&av2_chess::start_fen(), "e2e5").is_err());
}

/// 756 moves picked out of a 2.16M-move corpus (AtomicDB tree positions and
/// random playouts, every legal move) so that each kind shows up: checks,
/// checkmates, king explosions, en passant, castling, promotions, and kings
/// that touch while a piece attacks one of them (no check in atomic).  The
/// whole corpus agreed with python-chess but for one move whose FEN
/// python-chess itself wrote without its legal en-passant square.
#[test]
fn san_plus_matches_python_chess() {
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/atomic_san.tsv")).unwrap();
    let (mut n, mut checks, mut mates) = (0, 0, 0);
    for line in text.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        let (fen, uci, want) = (f[0], f[1], f[2]);
        assert_eq!(av2_chess::san_plus(fen, uci).unwrap(), want, "{fen} {uci}");
        let mark = &want[want.trim_end_matches(['+', '#']).len()..];
        assert_eq!(av2_chess::check_suffix(fen, uci).unwrap(), mark, "{fen} {uci}");
        n += 1;
        checks += usize::from(mark == "+");
        mates += usize::from(mark == "#");
    }
    assert!(n > 700 && checks > 100 && mates > 100, "{n} moves, {checks} checks, {mates} mates");
}

#[test]
fn check_marks_follow_the_atomic_rules() {
    let s = |fen: &str, uci: &str| av2_chess::san_plus(fen, uci).unwrap();
    // A plain check.
    assert_eq!(s("4k3/8/8/8/8/8/8/R3K3 w - - 0 1", "a1a8"), "Ra8+");
    // Checkmate (back rank, no capture can blow the checker up).
    assert_eq!(s("6k1/5ppp/8/8/8/8/8/R5K1 w - - 0 1", "a1a8"), "Ra8#");
    // The capture explodes the enemy king: the game is over.
    assert_eq!(s("4k3/4p3/8/8/8/8/8/4R1K1 w - - 0 1", "e1e7"), "Rxe7#");
    // Kings touching: the rook attacks e8 but it is no check.
    assert_eq!(s("8/8/8/8/8/8/3k4/R2K4 w - - 0 1", "a1a2"), "Ra2");
    // A threat to explode the king (capture next to it) carries no mark.
    assert_eq!(s("4k3/3p4/8/8/8/8/8/3R2K1 w - - 0 1", "d1d2"), "Rd2");
    // Castling that gives check.
    assert_eq!(s("5k2/8/8/8/8/8/8/4K2R w K - 0 1", "e1g1"), "O-O+");
    // Promotion that gives check.
    assert_eq!(s("4k3/1P6/8/8/8/8/8/4K3 w - - 0 1", "b7b8q"), "b8=Q+");
    // pyffish's SAN stays without marks.
    assert_eq!(av2_chess::san("4k3/8/8/8/8/8/8/R3K3 w - - 0 1", "a1a8").unwrap(), "Ra8");
    // Several moves of one position at once; an illegal one is None.
    let fen = "4k3/8/8/8/8/8/8/R3K3 w - - 0 1";
    assert_eq!(av2_chess::check_suffixes(fen, &["a1a8", "a1a2", "a1b2"]).unwrap(), vec![Some("+"), Some(""), None]);
    assert!(av2_chess::san_plus(fen, "a1b2").is_err());
}
