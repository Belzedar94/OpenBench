//! av2-load + av2-check + av2-replay on a tiny export in the full format.

use std::process::Command;

const START: &str = "b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879";

fn key(i: u32) -> String {
    let h = (i as u128 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835u128);
    format!("{h:032x}{:032x}", h.rotate_left(64))
}

#[test]
fn load_then_check_a_small_export() {
    let d = tempfile::tempdir().unwrap();
    let pos = d.path().join("position.csv");
    let edges = d.path().join("edge.csv");
    let mut p = String::from(
        "key,fen,status,closure,proof,eval_cp,backed_eval,backed_move,backed_plies,backed_nodes,best_move,mate_in,clock_slack,expanded,reachable,depth_invested,nodes_invested,time_invested,visits,campaign_id,last_analysis,analysis_passes,won_line\n",
    );
    p.push_str(&format!(
        "{START},rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1,UNKNOWN,,,12,15,e2e4,3,128000000,e2e4,,,t,t,30,256000000,12.5,2,,\"{{\"\"lines\"\": [1, 2]}}\",\"[{{\"\"b\"\":1}}]\",\n"
    ));
    for i in 0..3u32 {
        // Children: one won with a witness line, one with an odd FEN (kept as a blob), one plain.
        let (status, closure, proof, mate, slack, won, fen) = match i {
            0 => ("WHITE_WIN", "MATE_PV", "ANDOR", "7", "100", "e7e5 d1h5", "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1"),
            1 => ("UNKNOWN", "", "", "", "", "", "rnbqkbnr/pppppppp/8/8/3P4/8/PPP1PPPP/RNBQKBNR b KQkq d3 7 9"),
            _ => ("UNKNOWN", "", "", "", "", "", ""),
        };
        p.push_str(&format!("{},{fen},{status},{closure},{proof},-30,,,0,0,,{mate},{slack},f,t,0,0,0,0,7,,[],{won}\n", key(i)));
    }
    std::fs::write(&pos, p).unwrap();
    let mut e = String::from("id,parent,move_uci,child\n");
    e.push_str(&format!("10,{START},e2e4,{}\n", key(0)));
    e.push_str(&format!("11,{START},d2d4,{}\n", key(1)));
    e.push_str(&format!("12,{START},g1f3,{}\n", key(2)));
    e.push_str(&format!("13,{},e7e5,{}\n", key(0), key(2))); // a transposition: key(2) gets a second parent
    std::fs::write(&edges, e).unwrap();
    let db = d.path().join("db");
    let st = Command::new(env!("CARGO_BIN_EXE_av2-load"))
        .args(["--pos", pos.to_str().unwrap(), "--edges", edges.to_str().unwrap(), "--out", db.to_str().unwrap(), "--shard-bits", "2"])
        .output()
        .unwrap();
    assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stderr));
    let out = String::from_utf8_lossy(&st.stdout);
    assert!(out.contains("\"positions\":4") && out.contains("\"edges\":4") && out.contains("\"blob_fens\":1"), "{out}");
    let st = Command::new(env!("CARGO_BIN_EXE_av2-check"))
        .args(["--db", db.to_str().unwrap(), "--pos", pos.to_str().unwrap(), "--edges", edges.to_str().unwrap(), "--structure", "--scrub"])
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&st.stdout);
    assert!(st.status.success(), "{out}\n{}", String::from_utf8_lossy(&st.stderr));
    assert!(out.contains("\"differ\":0") && out.contains("\"bad\":0") && out.contains("\"problems\":[]"), "{out}");
    // The genesis fact is in the log.
    let st = Command::new(env!("CARGO_BIN_EXE_av2-replay")).args(["dump", "--store", db.to_str().unwrap()]).output().unwrap();
    let out = String::from_utf8_lossy(&st.stdout);
    assert!(out.contains("\"kind\":\"genesis\"") && out.contains("pg-export"), "{out}");
    // A changed value is caught.
    let changed = std::fs::read_to_string(&pos).unwrap().replace(",-30,", ",-31,");
    std::fs::write(&pos, changed).unwrap();
    let st = Command::new(env!("CARGO_BIN_EXE_av2-check"))
        .args(["--db", db.to_str().unwrap(), "--pos", pos.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!st.status.success());
    assert!(String::from_utf8_lossy(&st.stdout).contains("\"eval_cp\":3"));
}

/// The same kind of graph as a `pg_dump -Fc` archive: av2-load --pgdump,
/// then av2-check against the archive (all rows, then a key-hash sample).
#[test]
fn load_then_check_a_pg_dump() {
    let d = tempfile::tempdir().unwrap();
    let cols = "key, fen, eval_cp, status, closure, best_move, expanded, depth_invested, nodes_invested, visits, priority, updated, campaign_id, won_line, last_analysis, time_invested, mate_in, proof, backed_eval, backed_move, backed_nodes, backed_plies, clock_slack, reachable, analysis_passes";
    let mut pos = String::new();
    // The root, with an analysis blob whose JSON holds a tab and a backslash (escaped in COPY text).
    pos.push_str(&format!(
        "{START}\trnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1\t12\tUNKNOWN\t\\N\te2e4\tt\t30\t256000000\t2\t-1.5\t2026-11-28 00:00:00+00\t\\N\t\\N\t{{\"note\": \"a\\\\tb \\\\\\\\ c\"}}\t12.5\t\\N\t\\N\t15\te2e4\t128000000\t3\t\\N\tt\t[{{\"b\": 1}}]\n"
    ));
    let n = 300u32;
    for i in 0..n {
        let (status, closure, proof, mate, slack, won) = if i % 7 == 0 {
            ("WHITE_WIN", "MATE_PV", "ANDOR", "7", "100", "e7e5 d1h5")
        } else {
            ("UNKNOWN", "\\N", "\\N", "\\N", "\\N", "\\N")
        };
        let fen = if i == 1 {
            "rnbqkbnr/pppppppp/8/8/3P4/8/PPP1PPPP/RNBQKBNR b KQkq d3 7 9"
        } else {
            "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1"
        };
        pos.push_str(&format!(
            "{}\t{fen}\t-30\t{status}\t{closure}\t\\N\tf\t0\t{}\t0\t0\t2026-11-28 00:00:00+00\t7\t{won}\t\\N\t0\t{mate}\t{proof}\t\\N\t\\N\t0\t0\t{slack}\tt\t[]\n",
            key(i),
            i as u64 * 1000
        ));
    }
    // Edges out of order by id; a tree under the root plus transpositions and one dangling edge.
    let moves = ["e2e4", "d2d4", "g1f3", "c2c4", "e7e5", "d7d5"];
    let mut edges = Vec::new();
    for i in 0..n {
        let parent = if i < 6 { START.to_string() } else { key(i / 6 - 1) };
        edges.push(format!("{}\t{}\t{}\t{parent}\n", 1000 - i, moves[(i % 6) as usize], key(i)));
    }
    edges.push(format!("2000\th2h4\t{}\t{}\n", key(10), key(1)));
    edges.push(format!("2001\td7d5\t{}\t{}\n", key(99_999), key(0)));
    edges.reverse();
    let edges = edges.concat();
    let bytes = av2_tools::pgdump::write_archive(
        &[("atomicdb_edge", "id, move_uci, child_id, parent_id", &edges), ("atomicdb_position", cols, &pos)],
        true,
    );
    let dump = d.path().join("v1.dump");
    std::fs::write(&dump, bytes).unwrap();
    let db = d.path().join("db");
    let st = Command::new(env!("CARGO_BIN_EXE_av2-load"))
        .args(["--pgdump", dump.to_str().unwrap(), "--out", db.to_str().unwrap(), "--shard-bits", "2", "--window", "64"])
        .output()
        .unwrap();
    assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stderr));
    let out = String::from_utf8_lossy(&st.stdout);
    for want in [
        "\"positions\":301",
        "\"edges\":301",
        "\"dangling_edges\":1",
        "\"orphans\":1",
        "\"blob_fens\":1",
        "\"multi_parent_children\":1",
        "\"duplicate_moves\":0",
    ] {
        assert!(out.contains(want), "{want} in {out}");
    }
    assert!(!d.path().join("db.load-tmp").exists(), "bucket files are removed");
    for extra in [&[][..], &["--sample-ppm", "300000"][..]] {
        let st = Command::new(env!("CARGO_BIN_EXE_av2-check"))
            .args(["--db", db.to_str().unwrap(), "--pgdump", dump.to_str().unwrap(), "--structure"])
            .args(extra)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&st.stdout);
        // The dangling edge is reported as bad: its child is not in the graph.
        assert!(out.contains("\"differ\":0") && out.contains("\"missing\":0") && out.contains("\"problems\":[]"), "{out}");
        if extra.is_empty() {
            assert!(out.contains("\"checked\":301") && out.contains("\"bad\":1"), "{out}");
        } else {
            assert!(!out.contains("\"checked\":301,") && !out.contains("\"checked\":0,"), "a sample: {out}");
        }
    }
    // The genesis fact names the source.
    let st = Command::new(env!("CARGO_BIN_EXE_av2-replay")).args(["dump", "--store", db.to_str().unwrap()]).output().unwrap();
    assert!(String::from_utf8_lossy(&st.stdout).contains("pg-dump"));
}
