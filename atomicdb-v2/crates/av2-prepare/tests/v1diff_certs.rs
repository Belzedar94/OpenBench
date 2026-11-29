//! Differential test of the two certificate verifiers against v1's own
//! `atomicdb/solve.py` and `atomicdb/survive.py` (SOL-1, SOL-3).
//!
//! `write_verifier_scenarios` (ignored) generates seeded random scenarios:
//! real SOLVE certificates found by a small AND/OR search in positions of
//! random games (mates in one and two, both colours, random clocks), the
//! fixed certificates of the v1 tests, survival certificates of closed
//! fortress regions (v1's two, the mined one, and further boxes found by the
//! same expansion), then one to three random mutations of each (moves,
//! counts, kinds, lines, header fields, line endings, clocks, taus, targets,
//! limits, expected root and goal).  `v1diff/run_v1_verifiers.py` runs v1's
//! verifiers on every scenario (`v1diff/verifiers_v1.json`, committed: per
//! scenario the report, or the message and code of the rejection).
//! `verifiers_match_v1` replays them here and requires the same answer, byte
//! for byte, except for the scenarios marked `v2_deviation` (an outside FEN
//! the library calls invalid, which v2 refuses before the movegen sees it;
//! counted and listed, never silently skipped).
//!
//! Regenerate: `cargo test -p av2-prepare --test v1diff_certs write_verifier_scenarios -- --ignored`
//! then, from the repository root,
//! `python atomicdb-v2/crates/av2-prepare/v1diff/run_v1_verifiers.py
//! atomicdb-v2/crates/av2-prepare/v1diff/verifier_scenarios.json
//! atomicdb-v2/crates/av2-prepare/v1diff/verifiers_v1.json`.

mod common;

use av2_chess::{canonical_fen, legal_moves, pf, terminal_status};
use av2_model::{Rng, Status};
use av2_prepare::solve;
use av2_prepare::survive::{self, SurvivalLimits};
use common::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/v1diff");

fn pick<'a, T>(rng: &mut Rng, v: &'a [T]) -> &'a T {
    &v[rng.below(v.len() as u64) as usize]
}

// ---------------------------------------------------------------- SOLVE generation

fn stm_white(fen: &str) -> bool {
    fen.split(' ').nth(1) == Some("w")
}

/// A forced win for the side to move in `plies` (1 or 3), as certificate
/// body lines in DFS preorder (first winning move in movegen order).
fn prove(fen: &str, plies: u32, winner: Status) -> Option<Vec<String>> {
    let moves = legal_moves(fen).ok()?;
    for m in &moves {
        let child = pf::get_fen(fen, &[m]).ok()?;
        match terminal_status(&child).ok()? {
            Some(s) if s == winner => return Some(vec![format!("O {m}"), "T win".into()]),
            Some(_) => continue,
            None => {}
        }
        if plies < 3 {
            continue;
        }
        let replies = legal_moves(&child).ok()?;
        let mut sub = vec![format!("O {m}"), format!("A {} {}", replies.len(), replies.join(" "))];
        let mut ok = true;
        for r in &replies {
            let g = pf::get_fen(&child, &[r]).ok()?;
            match terminal_status(&g).ok()? {
                Some(s) if s == winner => sub.push("T win".into()),
                Some(_) => {
                    ok = false;
                    break;
                }
                None => match prove(&g, 1, winner) {
                    Some(lines) => sub.extend(lines),
                    None => {
                        ok = false;
                        break;
                    }
                },
            }
        }
        if ok && !replies.is_empty() {
            return Some(sub);
        }
    }
    None
}

fn solve_text(goal: &str, root: &str, body: &[String], nodes: Option<usize>) -> String {
    let mut lines =
        vec!["# atomicdb-proof/1".to_string(), "ruleset atomic-fide-claim-v1".into(), format!("goal {goal}"), format!("root {root}")];
    if let Some(n) = nodes {
        lines.push(format!("nodes {n}"));
    }
    lines.push("---".into());
    lines.extend(body.iter().cloned());
    lines.join("\n") + "\n"
}

fn set_clock(fen: &str, half: u32, full: u32) -> String {
    let mut p: Vec<String> = fen.split(' ').map(str::to_string).collect();
    p.truncate(4);
    p.push(half.to_string());
    p.push(full.to_string());
    p.join(" ")
}

/// Positions of random games with a mate for the side to move.
fn solve_bases(rng: &mut Rng, want: usize) -> Vec<(String, String, Vec<String>)> {
    let mut out = Vec::new();
    let mut tries = 0;
    while out.len() < want && tries < 4000 {
        tries += 1;
        let mut fen = av2_chess::start_fen();
        let plies = 2 + rng.below(40);
        let mut dead = false;
        for _ in 0..plies {
            let moves = legal_moves(&fen).unwrap();
            if moves.is_empty() || terminal_status(&fen).unwrap().is_some() {
                dead = true;
                break;
            }
            // prefer captures half the time, as the zeroing oracle test does
            let m = pick(rng, &moves).clone();
            fen = pf::get_fen(&fen, &[&m]).unwrap();
        }
        if dead || terminal_status(&fen).unwrap().is_some() {
            continue;
        }
        let winner = if stm_white(&fen) { Status::WhiteWin } else { Status::BlackWin };
        let depth = if rng.chance(0.5) { 3 } else { 1 };
        if let Some(body) = prove(&fen, depth, winner) {
            let half = match rng.below(5) {
                0 => 0,
                1 => 97 + rng.below(3) as u32,
                _ => rng.below(60) as u32,
            };
            let root = set_clock(&fen, half, 1 + rng.below(80) as u32);
            out.push((winner.v1().to_string(), root, body));
        }
    }
    out
}

fn count_nodes(body: &[String]) -> usize {
    body.iter().filter(|l| !l.trim().is_empty()).count()
}

/// One random mutation of a SOLVE scenario.
fn mutate_solve(rng: &mut Rng, sc: &mut Value, others: &[String]) {
    let text = sc["text"].as_str().unwrap().to_string();
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let body_start = lines.iter().position(|l| l == "---").map(|i| i + 1).unwrap_or(lines.len());
    let body_idx: Vec<usize> = (body_start..lines.len()).filter(|&i| !lines[i].trim().is_empty()).collect();
    let k = rng.below(24);
    match k {
        0 | 1 => {
            // shuffle an AND list (still valid)
            let ands: Vec<usize> = body_idx.iter().copied().filter(|&i| lines[i].starts_with("A ")).collect();
            if let Some(&i) = ands.get(rng.below(ands.len().max(1) as u64) as usize) {
                let mut parts: Vec<String> = lines[i].split(' ').map(str::to_string).collect();
                let n = parts.len();
                for j in (3..n).rev() {
                    let r = 2 + rng.below((j - 1) as u64) as usize;
                    parts.swap(j, r);
                }
                lines[i] = parts.join(" ");
            }
        }
        2 => {
            let ands: Vec<usize> = body_idx.iter().copied().filter(|&i| lines[i].starts_with("A ")).collect();
            if let Some(&i) = ands.get(rng.below(ands.len().max(1) as u64) as usize) {
                let mut parts: Vec<String> = lines[i].split(' ').map(str::to_string).collect();
                if parts.len() > 2 {
                    let j = 2 + rng.below((parts.len() - 2) as u64) as usize;
                    parts.remove(j);
                    if rng.chance(0.7) {
                        parts[1] = (parts.len() - 2).to_string();
                    }
                }
                lines[i] = parts.join(" ");
            }
        }
        3 => {
            let ands: Vec<usize> = body_idx.iter().copied().filter(|&i| lines[i].starts_with("A ")).collect();
            if let Some(&i) = ands.first() {
                let mut parts: Vec<String> = lines[i].split(' ').map(str::to_string).collect();
                let dup = parts.get(2).cloned().unwrap_or_default();
                parts.push(if rng.chance(0.5) { dup } else { "a1a2".into() });
                parts[1] = (parts.len() - 2).to_string();
                lines[i] = parts.join(" ");
            }
        }
        4 => {
            let ands: Vec<usize> = body_idx.iter().copied().filter(|&i| lines[i].starts_with("A ")).collect();
            if let Some(&i) = ands.first() {
                let mut parts: Vec<String> = lines[i].split(' ').map(str::to_string).collect();
                parts[1] = pick(rng, &["0", "x", "-1", "+1", "1_0", "999", " ", "٣"]).to_string();
                lines[i] = parts.join(" ");
            }
        }
        5 => {
            let ors: Vec<usize> = body_idx.iter().copied().filter(|&i| lines[i].starts_with("O ")).collect();
            if let Some(&i) = ors.get(rng.below(ors.len().max(1) as u64) as usize) {
                lines[i] = format!("O {}", pick(rng, &["a1a2", "e2e4", "e7e5", "g1f3", "zz", "", "e2e4 extra", "O"]));
            }
        }
        6 => {
            if let Some(&i) = body_idx.get(rng.below(body_idx.len().max(1) as u64) as usize) {
                let l = lines[i].clone();
                lines[i] = match rng.below(5) {
                    0 => l.replacen('T', "O", 1),
                    1 => l.replacen('O', "A 1", 1),
                    2 => l.to_lowercase(),
                    3 => format!("X{}", &l[1..]),
                    _ => l.replacen('A', "O", 1),
                };
            }
        }
        7 => {
            if let Some(&i) = body_idx.get(rng.below(body_idx.len().max(1) as u64) as usize) {
                lines.remove(i);
            }
        }
        8 => {
            let extra = pick(rng, &["O a1a2", "T x", "   ", "\t", "garbage"]).to_string();
            let n = lines.len();
            lines.insert(n.saturating_sub(1), extra);
        }
        9 => {
            // blank lines and padding in the body
            if let Some(&i) = body_idx.get(rng.below(body_idx.len().max(1) as u64) as usize) {
                lines[i] = format!("  {} \t", lines[i]);
                lines.insert(i, String::new());
            }
        }
        10 => {
            let i = lines.iter().position(|l| l.starts_with("goal ")).unwrap_or(2);
            lines[i] = format!("goal {}", pick(rng, &["BLACK_WIN", "WHITE_WIN", "DRAW", "white_win", ""]));
        }
        11 => {
            let i = lines.iter().position(|l| l.starts_with("ruleset")).unwrap_or(1);
            lines[i] =
                pick(rng, &["ruleset atomic-fide-claim-v2", "ruleset", "rules atomic-fide-claim-v1", "ruleset  atomic-fide-claim-v1"])
                    .to_string();
        }
        12 => {
            if let Some(i) = lines.iter().position(|l| l.starts_with("nodes ")) {
                let n = lines[i][6..].trim().parse::<i64>().unwrap_or(0);
                lines[i] = match rng.below(4) {
                    0 => format!("nodes {}", n + 1),
                    1 => "nodes abc".into(),
                    2 => format!("nodes  {n} "),
                    _ => format!("nodes {}", n - 1),
                };
            }
        }
        13 => {
            if let Some(i) = lines.iter().position(|l| l == "---") {
                lines.remove(i);
            }
        }
        14 => {
            let at = 1 + rng.below(3) as usize;
            lines.insert(at, pick(rng, &["foo", "x y", "goal WHITE_WIN", "goal BLACK_WIN", "", "nodes 1"]).to_string());
        }
        15 => {
            for _ in 0..(28 + rng.below(8)) {
                lines.insert(1, String::new());
            }
        }
        16 => {
            let t = lines.join("\r\n");
            sc["text"] = json!(t);
            return;
        }
        17 => {
            if let Some(i) = lines.iter().position(|l| l.starts_with("root ")) {
                lines.remove(i);
            }
        }
        18 => {
            if let Some(i) = lines.iter().position(|l| l.starts_with("root ")) {
                let root = lines[i][5..].to_string();
                let p: Vec<&str> = root.split(' ').collect();
                let half = pick(rng, &["99", "100", "0", "98"]).to_string();
                lines[i] = if rng.chance(0.2) && p.len() >= 4 {
                    format!("root {}", p[..4].join(" "))
                } else {
                    format!("root {} {} {} {} {half} {}", p[0], p[1], p[2], p[3], p.get(5).unwrap_or(&"1"))
                };
            }
        }
        19 => sc["root_fen"] = Value::Null,
        20 => sc["root_fen"] = json!(pick(rng, others)),
        21 => sc["goal"] = json!(pick(rng, &["BLACK_WIN", "WHITE_WIN"])),
        22 => sc["goal"] = Value::Null,
        _ => {
            let lim = match rng.below(3) {
                0 => json!({"max_nodes": rng.below(6)}),
                1 => json!({"max_depth": rng.below(3)}),
                _ => json!({"max_fanout": rng.below(4)}),
            };
            sc["limits"] = lim;
        }
    }
    sc["text"] = json!(lines.join("\n"));
}

// ---------------------------------------------------------------- SURVIVE generation

/// `_expand` that gives up instead of asserting (a White win reachable, no
/// policy move, or too large).
fn try_expand(root: &str) -> Option<Region> {
    let r = std::panic::catch_unwind(|| expand(root, &shuffle_policy)).ok()?;
    (r.fens.len() <= 200).then_some(r)
}

fn survive_bases() -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    let f = fixtures();
    out.push(("walk".into(), f.walk_text.clone(), Some(KING_WALK_ROOT.to_string())));
    out.push(("reset".into(), f.reset_text.clone(), Some(PAWN_RESET_ROOT.to_string())));
    let raised = vec![50u32; f.walk.fens.len()];
    out.push(("raised".into(), emit(&with_clock(KING_WALK_ROOT, 50), 50, &f.walk, &raised), None));
    let mut lines = one_state_header(MATE_IN_ONE);
    let mm = legal_moves(&canonical_fen(MATE_IN_ONE)).unwrap();
    lines.extend(mm.iter().map(|m| format!("W 0 {m} T")));
    out.push(("lost".into(), lines.join("\n") + "\n", None));
    out.push(("stalemate".into(), one_state_header(STALEMATE).join("\n") + "\n", None));
    // More boxes: the same rook on g8 with a pawn pair on other files.
    for file in ["a", "c", "d", "e"] {
        for (wp, bp) in [("3", "6"), ("4", "6"), ("2", "5")] {
            let mut board = [["."; 8]; 8];
            let f = (file.as_bytes()[0] - b'a') as usize;
            board[0][6] = "r";
            board[1][0] = "k";
            let br = 8 - bp.parse::<usize>().unwrap();
            let wr = 8 - wp.parse::<usize>().unwrap();
            if board[br][f] != "." || board[wr][f] != "." {
                continue;
            }
            board[br][f] = "p";
            board[wr][f] = "P";
            board[7][7] = "K";
            let mut rows = Vec::new();
            for row in board.iter() {
                let mut s = String::new();
                let mut e = 0;
                for c in row.iter() {
                    if *c == "." {
                        e += 1;
                    } else {
                        if e > 0 {
                            s.push_str(&e.to_string());
                            e = 0;
                        }
                        s.push_str(c);
                    }
                }
                if e > 0 {
                    s.push_str(&e.to_string());
                }
                rows.push(s);
            }
            let root = format!("{} w - - 0 1", rows.join("/"));
            if av2_chess::pf::validate_fen(&root) != 1 {
                continue;
            }
            if let Some(r) = try_expand(&root) {
                let tau = thresholds(&r);
                out.push((format!("box-{file}{wp}{bp}"), emit(&root, 0, &r, &tau), Some(root)));
            }
        }
    }
    out
}

fn mutate_survive(rng: &mut Rng, sc: &mut Value, others: &[String]) {
    let text = sc["text"].as_str().unwrap().to_string();
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let s_idx: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].starts_with("S ")).collect();
    let e_idx: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].starts_with("W ") || lines[i].starts_with("B ")).collect();
    let k = rng.below(26);
    match k {
        0 | 1 => {
            if let Some(&i) = s_idx.get(rng.below(s_idx.len().max(1) as u64) as usize) {
                let p: Vec<&str> = lines[i].splitn(4, ' ').collect();
                let tau = pick(rng, &["0", "1", "2", "50", "51", "100", "101", "-1", "x", "1_0"]).to_string();
                lines[i] = format!("{} {} {} {}", p[0], p[1], tau, p.get(3).unwrap_or(&""));
            }
        }
        2 => {
            if e_idx.len() >= 2 {
                let a = e_idx[rng.below(e_idx.len() as u64) as usize];
                let b = e_idx[rng.below(e_idx.len() as u64) as usize];
                let ta = lines[a].rsplit(' ').next().unwrap().to_string();
                let tb = lines[b].rsplit(' ').next().unwrap().to_string();
                lines[a] = format!("{} {tb}", lines[a].rsplit_once(' ').unwrap().0);
                lines[b] = format!("{} {ta}", lines[b].rsplit_once(' ').unwrap().0);
            }
        }
        3 => {
            if let Some(&i) = e_idx.get(rng.below(e_idx.len().max(1) as u64) as usize) {
                lines.remove(i);
                if rng.chance(0.7) {
                    sc["renumber"] = json!(true);
                }
            }
        }
        4 => {
            if let Some(&i) = e_idx.get(rng.below(e_idx.len().max(1) as u64) as usize) {
                let l = lines[i].clone();
                lines.push(l);
                sc["renumber"] = json!(rng.chance(0.7));
            }
        }
        5 => {
            if let Some(&i) = e_idx.get(rng.below(e_idx.len().max(1) as u64) as usize) {
                let p: Vec<&str> = lines[i].split(' ').collect();
                let m = pick(rng, &["a7b7", "b7a7", "h1g1", "h1h2", "a1a2", "zz", "g8g1"]).to_string();
                lines[i] = format!("{} {} {m} {}", p[0], p[1], p.get(3).unwrap_or(&"T"));
            }
        }
        6 => {
            if let Some(&i) = e_idx.get(rng.below(e_idx.len().max(1) as u64) as usize) {
                let (head, _) = lines[i].rsplit_once(' ').unwrap();
                let t = pick(rng, &["T", "#0", "#1", "#999", "#x", "@1", "#-1", "# 1"]).to_string();
                lines[i] = format!("{head} {t}");
            }
        }
        7 => {
            if let Some(&i) = s_idx.get(rng.below(s_idx.len().max(1) as u64) as usize) {
                let l = lines[i].clone();
                lines[i] = match rng.below(4) {
                    0 => l.replacen(" 0 1", " 0 2", 1),
                    1 => l.replacen(" - - ", " - e3 ", 1),
                    2 => l.replacen(" w ", " b ", 1),
                    _ => l.replacen(" - - ", " K - ", 1),
                };
            }
        }
        8 => {
            // shuffle the edge lines (valid)
            let mut es: Vec<String> = e_idx.iter().map(|&i| lines[i].clone()).collect();
            for j in (1..es.len()).rev() {
                let r = rng.below((j + 1) as u64) as usize;
                es.swap(j, r);
            }
            for (n, &i) in e_idx.iter().enumerate() {
                lines[i] = es[n].clone();
            }
        }
        9 => {
            if let (Some(&s), Some(&e)) = (s_idx.last(), e_idx.first()) {
                let l = lines.remove(s);
                lines.insert(e.min(lines.len()), l.clone());
                lines.push(l);
            }
        }
        10 => {
            let i = lines.iter().position(|l| l.starts_with("entry_clock")).unwrap_or(6);
            lines[i] = format!("entry_clock {}", pick(rng, &["0", "1", "40", "100", "101", "-1", "x", " 0"]));
        }
        11 => {
            if let Some(i) = lines.iter().position(|l| l.starts_with("root ")) {
                let root = lines[i][5..].to_string();
                let p: Vec<&str> = root.split(' ').collect();
                let half = pick(rng, &["0", "3", "50", "99", "100", "120", "-2", "x"]).to_string();
                lines[i] = format!("root {} {} {} {} {half} {}", p[0], p[1], p[2], p[3], p.get(5).unwrap_or(&"1"));
                if rng.chance(0.5) {
                    let j = lines.iter().position(|l| l.starts_with("entry_clock")).unwrap_or(6);
                    let n: i64 = half.parse().unwrap_or(0);
                    lines[j] = format!("entry_clock {}", n.clamp(0, 100));
                }
            }
        }
        12 => {
            let field = pick(rng, &["ruleset", "repetition", "terminal_precedence", "canonical", "root", "entry_clock", "states", "edges"]);
            if let Some(i) = lines.iter().position(|l| l.starts_with(&format!("{field} "))) {
                if rng.chance(0.5) {
                    lines.remove(i);
                } else {
                    lines[i] = format!("{field} {}", pick(rng, &["1", "x", "atomic-fide-claim-v1", "NO_REPETITION_SHORTCUTS", "2", "999"]));
                }
            }
        }
        13 => {
            if let Some(i) = lines.iter().position(|l| l == "---") {
                lines.remove(i);
            }
        }
        14 => {
            let t = lines.join("\r\n");
            sc["text"] = json!(t);
            return;
        }
        15 => {
            lines.insert(1 + rng.below(4) as usize, pick(rng, &["", "foo", "x y", "states 1", "  "]).to_string());
        }
        16 => {
            if let Some(&i) = s_idx.get(1 + rng.below(s_idx.len().saturating_sub(1).max(1) as u64) as usize) {
                let p: Vec<&str> = lines[i].splitn(4, ' ').collect();
                let id = pick(rng, &["0", "99", "x", "-1"]).to_string();
                lines[i] = format!("{} {id} {} {}", p[0], p.get(2).unwrap_or(&"0"), p.get(3).unwrap_or(&""));
            }
        }
        17 => {
            lines.push(pick(rng, &["X 0 nonsense", "W 0", "B 0 a7b7", "W 0 a b c d", "S", "W 99 a1a2 T", "Wx"]).to_string());
        }
        18 => sc["root_fen"] = Value::Null,
        19 => sc["root_fen"] = json!(pick(rng, others)),
        20 => {
            if let Some(r) = sc["root_fen"].as_str() {
                let half = rng.below(120) as u32;
                let fixed = set_clock(r, half, 1);
                sc["root_fen"] = json!(fixed);
            }
        }
        21 => sc["limits"] = json!({"max_positions": rng.below(300)}),
        22 => sc["limits"] = json!({"max_states": rng.below(16)}),
        23 => sc["limits"] = json!({"max_edges": rng.below(25)}),
        24 => sc["limits"] = json!({"max_fanout": rng.below(8)}),
        _ => {
            if let Some(&i) = s_idx.get(rng.below(s_idx.len().max(1) as u64) as usize) {
                let n = lines.len();
                let l = lines[i].clone();
                lines.insert(n - 1, l);
                sc["renumber"] = json!(true);
            }
        }
    }
    sc["text"] = json!(lines.join("\n"));
}

fn renumbered(sc: &mut Value) {
    if sc.get("renumber").and_then(|v| v.as_bool()) == Some(true) {
        sc["text"] = json!(renumber(sc["text"].as_str().unwrap()));
    }
    if let Some(m) = sc.as_object_mut() {
        m.remove("renumber");
    }
}

fn scenarios() -> Vec<Value> {
    let mut rng = Rng::new(20_261_128);
    let mut out = Vec::new();
    // SOLVE
    let mut bases: Vec<(String, String, Vec<String>)> = solve_bases(&mut rng, 140);
    let deep_body: Vec<String> = DEEP_CERT.split("---\n").nth(1).unwrap().lines().map(str::to_string).collect();
    let mate_body: Vec<String> = MATE_IN_ONE_CERT.split("---\n").nth(1).unwrap().lines().map(str::to_string).collect();
    bases.push(("WHITE_WIN".into(), DEEP_FEN.into(), deep_body));
    bases.push(("WHITE_WIN".into(), MATE_IN_ONE_FEN.into(), mate_body));
    let roots: Vec<String> = bases.iter().map(|b| b.1.clone()).collect();
    for (i, (goal, root, body)) in bases.iter().enumerate() {
        let n = count_nodes(body);
        for variant in 0..12 {
            let nodes = if rng.chance(0.85) { Some(n) } else { None };
            let mut sc = json!({
                "kind": "solve", "name": format!("solve-{i}-{variant}"),
                "text": solve_text(goal, root, body, nodes),
                "root_fen": canonical_fen(root), "goal": goal, "limits": {},
            });
            if variant > 0 {
                for _ in 0..(1 + rng.below(3)) {
                    mutate_solve(&mut rng, &mut sc, &roots);
                }
            }
            out.push(sc);
        }
    }
    // SURVIVE
    let sbases = survive_bases();
    let mut sroots: Vec<String> = sbases.iter().filter_map(|b| b.2.clone()).collect();
    sroots.push(STALEMATE.into());
    for (name, text, root) in &sbases {
        let variants = if name.starts_with("box") || name == "walk" || name == "reset" { 40 } else { 12 };
        for variant in 0..variants {
            let mut sc = json!({
                "kind": "survive", "name": format!("survive-{name}-{variant}"),
                "text": text, "root_fen": root, "limits": {},
            });
            if variant > 0 {
                for _ in 0..(1 + rng.below(3)) {
                    mutate_survive(&mut rng, &mut sc, &sroots);
                }
                renumbered(&mut sc);
            }
            out.push(sc);
        }
    }
    let mined = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../atomicdb/data/survive50/mined_king_walk.cert"))
        .unwrap()
        // A Windows checkout (core.autocrlf) has CRLF: the scenarios must be
        // the same bytes on every platform.
        .replace("\r\n", "\n");
    for variant in 0..6 {
        let mut sc =
            json!({"kind": "survive", "name": format!("survive-mined-{variant}"), "text": mined, "root_fen": KING_WALK_ROOT, "limits": {}});
        if variant > 0 {
            mutate_survive(&mut rng, &mut sc, &sroots);
            renumbered(&mut sc);
        }
        out.push(sc);
    }
    for (name, text, root, _) in corruption_corpus() {
        out.push(json!({"kind": "survive", "name": format!("corpus: {name}"), "text": text, "root_fen": root, "limits": {}}));
    }
    out
}

#[test]
#[ignore]
fn write_verifier_scenarios() {
    let sc = scenarios();
    let path = format!("{DIR}/verifier_scenarios.json");
    std::fs::write(&path, serde_json::to_string(&sc).unwrap()).unwrap();
    eprintln!("wrote {} scenarios to {path}", sc.len());
}

fn lim_u64(l: &Value, k: &str) -> Option<u64> {
    l.get(k).and_then(|v| v.as_u64())
}

/// v2's answer in the shape `run_v1_verifiers.py` writes.
fn answer(sc: &Value) -> Value {
    let text = sc["text"].as_str().unwrap();
    let root = sc["root_fen"].as_str();
    let l = &sc["limits"];
    let r = if sc["kind"] == "solve" {
        let (mut max_nodes, mut max_depth, mut max_fanout) = (solve::MAX_NODES, solve::MAX_DEPTH, solve::MAX_FANOUT);
        if let Some(v) = lim_u64(l, "max_nodes") {
            max_nodes = v;
        }
        if let Some(v) = lim_u64(l, "max_depth") {
            max_depth = v as usize;
        }
        if let Some(v) = lim_u64(l, "max_fanout") {
            max_fanout = v as usize;
        }
        solve::verify(text, root, sc["goal"].as_str(), max_nodes, max_depth, max_fanout).map(|r| serde_json::to_value(r).unwrap())
    } else {
        let mut lim = SurvivalLimits::default();
        if let Some(v) = lim_u64(l, "max_positions") {
            lim.max_positions = v;
        }
        if let Some(v) = lim_u64(l, "max_states") {
            lim.max_states = v as usize;
        }
        if let Some(v) = lim_u64(l, "max_edges") {
            lim.max_edges = v;
        }
        if let Some(v) = lim_u64(l, "max_fanout") {
            lim.max_fanout = v as usize;
        }
        survive::verify_certificate(text, root, lim).map(|r| serde_json::to_value(r).unwrap())
    };
    match r {
        Ok(v) => json!({"ok": v}),
        Err(e) => json!({"err": e.reason(), "code": e.code}),
    }
}

/// Does a scenario carry an outside FEN the library calls invalid (where v2
/// refuses before the movegen and v1 hands it to pyffish)?
fn invalid_outside_fen(sc: &Value) -> bool {
    let text = sc["text"].as_str().unwrap();
    for raw in text.split('\n') {
        let line = av2_prepare::py::strip(raw);
        if let Some(root) = line.strip_prefix("root ") {
            let root = av2_prepare::py::strip(root);
            let solve_kind = sc["kind"] == "solve";
            if solve_kind && pf::validate_fen(root) != 1 {
                return true;
            }
        }
        if sc["kind"] == "survive"
            && let Some(rest) = line.strip_prefix("S ")
        {
            let p: Vec<&str> = rest.splitn(3, ' ').collect();
            if p.len() == 3 && pf::validate_fen(av2_prepare::py::strip(p[2])) != 1 {
                return true;
            }
        }
    }
    false
}

#[test]
fn verifiers_match_v1() {
    let path = format!("{DIR}/verifiers_v1.json");
    let v1: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&path).expect("v1 golden file")).unwrap();
    let sc = scenarios();
    assert_eq!(sc.len(), v1.len(), "regenerate the golden file (see the module doc)");
    let mut stats: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    let mut deviations = Vec::new();
    let mut failures = Vec::new();
    for (s, want) in sc.iter().zip(&v1) {
        assert_eq!(s["name"], want["name"]);
        let got = answer(s);
        let kind = if s["kind"] == "solve" { "solve" } else { "survive" };
        let outcome = if want["answer"].get("ok").is_some() { "accepted" } else { "rejected" };
        let e = stats
            .entry(if kind == "solve" {
                if outcome == "accepted" { "solve accepted" } else { "solve rejected" }
            } else if outcome == "accepted" {
                "survive accepted"
            } else {
                "survive rejected"
            })
            .or_default();
        e.0 += 1;
        if got == want["answer"] {
            e.1 += 1;
            continue;
        }
        if invalid_outside_fen(s) {
            deviations.push(format!("{}: v1 {} / v2 {}", s["name"], want["answer"], got));
            continue;
        }
        failures.push(format!("{}: v1 {} / v2 {}", s["name"], want["answer"], got));
    }
    eprintln!("v1 differential (verifiers): {} scenarios", sc.len());
    for (k, (n, same)) in &stats {
        eprintln!("  {k}: {n} ({same} identical)");
    }
    eprintln!("  invalid outside FENs (v2 refuses before the movegen): {}", deviations.len());
    for d in &deviations {
        eprintln!("    {d}");
    }
    assert!(failures.is_empty(), "{} differ:\n{}", failures.len(), failures.join("\n"));
}
