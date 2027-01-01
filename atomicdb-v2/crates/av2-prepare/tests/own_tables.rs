//! Our own tables of endings with 8 and 9 men (`av2_tb::sure`; jean and Max,
//! 29-Dec-2026: only the endings of pawns), as the server asks them.

use av2_prepare::tb::{ServerTables, proof_verdict};
use av2_tb::Tablebases;
use av2_tb::sure::SureSet;
use std::io::{Seek, SeekFrom, Write};

/// A table where White wins with the pawns on their first squares, and
/// nowhere else.
#[test]
fn tables_of_eight_and_nine_men_close_their_positions() {
    let dir = std::env::temp_dir().join(format!("av2-own-8-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, white, all) in [("KPPPvKPPP_abh-abc", 3, 6), ("KPPPPvKPPP_abch-abh", 4, 7)] {
        // The pawns on 6 ranks each, and 2^13 bits for the kings and the side.
        let mut f = std::fs::File::create(dir.join(format!("{name}.sure"))).unwrap();
        f.set_len(6u64.pow(all) << 10).unwrap();
        // White's pawns on the 2nd rank count 0, Black's on the 7th count 5.
        let slice = 5 * (white..all).map(|j| 6u64.pow(j)).sum::<u64>();
        f.seek(SeekFrom::Start(slice << 10)).unwrap();
        f.write_all(&[0xff; 1 << 10]).unwrap();
    }
    let own = std::sync::Arc::new(SureSet::open(&dir).unwrap());
    let tables = ServerTables::new(|_: &str, _: usize| None, 5).with_own(Some(own));
    let won = [
        "4k3/ppp5/8/8/8/8/PP5P/4K3 w - - 0 1",
        "4k3/ppp5/8/8/8/8/PP5P/4K3 b - - 0 1",
        "4k3/5ppp/8/8/8/8/P5PP/4K3 w - - 0 1",
        "4k3/pp5p/8/8/8/8/PPP4P/4K3 b - - 0 1",
        "4k3/p5pp/8/8/8/8/P4PPP/4K3 w - - 0 1",
    ];
    for (fen, wdl) in won.iter().zip([2, -2, 2, -2, 2]) {
        assert_eq!(tables.server_tables_wdl(fen), Some(wdl), "{fen}");
        let p = tables.prepare_server_tb_closure(fen, true, &mut Vec::new()).unwrap();
        assert!(p.own && p.wdl == wdl && p.dtz.is_none(), "{p:?}");
        assert!(tables.prepare_server_tb_closure(fen, false, &mut Vec::new()).is_none(), "closed already");
    }
    // Another place of a pawn, the colours the other way round, a rook more.
    for fen in ["4k3/ppp5/8/8/8/7P/PP6/4K3 w - - 0 1", "4k3/pp5p/8/8/8/8/PPP5/4K3 w - - 0 1", "4k3/ppp5/8/8/8/8/PP5P/4K2R w - - 0 1"] {
        assert_eq!(tables.server_tables_wdl(fen), None, "{fen}");
    }
    // A new table counts once the directory is read again; a broken one
    // changes nothing.
    let late = "4k3/p5p1/8/8/8/8/PPP4P/4K3 b - - 0 1";
    let mut f = std::fs::File::create(dir.join("KPPPPvKPP_abch-ag.sure")).unwrap();
    f.set_len(6u64.pow(6) << 10).unwrap();
    f.seek(SeekFrom::Start((5 * (6u64.pow(4) + 6u64.pow(5))) << 10)).unwrap();
    f.write_all(&[0xff; 1 << 10]).unwrap();
    drop(f);
    assert_eq!(tables.server_tables_wdl(late), None);
    let own = tables.own.as_ref().unwrap();
    assert_eq!(own.reload().unwrap(), 3);
    assert_eq!(tables.server_tables_wdl(late), Some(-2));
    std::fs::write(dir.join("KPPPPvKPP_abcg-ag.sure"), b"half a file").unwrap();
    assert!(own.reload().is_err());
    assert_eq!((own.len(), tables.server_tables_wdl(late)), (3, Some(-2)));
    drop(tables);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// What the walk of a provari proof hears of the tables: provari takes from
/// ours only White's wins, with kings and pawns alone and no en passant
/// capture on the board.
#[test]
fn the_walk_of_a_proof_reads_our_tables_as_provari_does() {
    let dir = std::env::temp_dir().join(format!("av2-own-walk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // White wins all of the first; of the second, with its pawns at home: one
    // man more, and 64 times as many bits for a place of the pawns.
    std::fs::write(dir.join("KPPPvKPP_abh-ab.sure"), vec![0xff; 6usize.pow(5) << 10]).unwrap();
    let mut f = std::fs::File::create(dir.join("KNPPvKPP_ah-ab.sure")).unwrap();
    f.set_len(6u64.pow(4) << 16).unwrap();
    f.seek(SeekFrom::Start((5 * (6u64.pow(2) + 6u64.pow(3))) << 16)).unwrap();
    f.write_all(&[0xff; 1 << 16]).unwrap();
    drop(f);
    let own = [SureSet::open(&dir).unwrap()];
    let none = Tablebases::open_list_with("", av2_tb::Access::Mmap);
    let say = |fen: &str| proof_verdict(&none, &own, fen, 16);
    for (fen, wdl) in [
        ("4k3/pp6/8/8/8/8/PP5P/4K3 w - - 0 1", Some(2)),
        ("4k3/pp6/8/8/8/8/PP5P/4K3 b - - 0 1", Some(-2)),
        // A table that holds it, and a knight: provari does not ask.
        ("4k3/pp6/8/8/8/8/P6P/4K1N1 w - - 0 1", Some(0)),
        ("4k3/p7/8/1pP5/8/8/P6P/4K3 w - b6 0 1", Some(0)),
        ("4k3/p7/8/Pp6/8/8/1P5P/4K3 w - b6 0 1", Some(0)),
        // Nobody has the table.
        ("4k3/pp6/8/8/8/8/PPP5/4K3 w - - 0 1", Some(0)),
        // Syzygy's men are Syzygy's.
        ("4k3/p7/8/8/8/8/PP5P/4K3 w - - 0 1", None),
    ] {
        assert_eq!(say(fen), wdl, "{fen}");
    }
    assert!(own[0].white_wins("4k3/pp6/8/8/8/8/P6P/4K1N1 w - - 0 1"), "the knight's table is there");
    assert_eq!(proof_verdict(&none, &[], "4k3/pp6/8/8/8/8/PP5P/4K3 w - - 0 1", 16), None, "without our tables it waits");
    drop(own);
    std::fs::remove_dir_all(&dir).unwrap();
}
