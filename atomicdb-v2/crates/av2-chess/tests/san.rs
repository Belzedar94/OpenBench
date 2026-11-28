//! SAN against the SAN pyffish printed for the av2-web fixture (41 positions
//! around the start position, every legal move; crates/av2-web/fixtures).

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
