//! Investigation: the #509/#511 entropy on production-shaped data (the v1
//! golden fixture copied into a real store).
mod common;

use av2_model::{Edge, GraphRead, PosId};
use common::{load_fixture, to_store};

#[test]
#[ignore]
fn entropy_on_the_golden_fixture() {
    let fx = load_fixture();
    let dir = std::env::temp_dir().join(format!("av2-entropy-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (store, _) = to_store(&fx, &dir);
    let reader = store.reader();
    reader.read(|v| {
        let root_hex = av2_chess::root_key().to_hex();
        let _ = root_hex;
        // The fixture has no start position: the White-to-move position with
        // the most grandchildren stands in for the campaign root.
        let gkids = |id: PosId| {
            let mut k = Vec::new();
            v.children(id, &mut k);
            k.iter()
                .map(|e| {
                    let mut g = Vec::new();
                    v.children(e.child, &mut g);
                    g.len()
                })
                .sum::<usize>()
        };
        let root = (0..v.len()).map(PosId).filter(|&id| !v.core(id).black_to_move()).max_by_key(|&id| gkids(id));
        eprintln!("root = {root:?} of {} positions; claims_on_edges = {}", v.len(), v.claims_on_edges());
        let Some(root) = root else { return };
        let c = av2_proof::Campaign::default_for(1, root);
        let (table, rep) = av2_proof::rebuild::rebuild(v, &c, Default::default(), av2_proof::rebuild::Scope::Below(root), 0);
        eprintln!("rebuild: {rep:?}, rows {}", table.len());
        let mut p = av2_proof::Proofs::new(vec![c], av2_proof::RefreshConfig::default());
        p.set_table(1, table);
        let core = v.core(root);
        let ext = v.ext(root);
        eprintln!(
            "root core eval {} backed {:?} expanded {} ext {:?}",
            core.eval_cp,
            core.backed(),
            core.expanded(),
            ext.map(|e| (e.nodes_invested, e.backed_nodes, e.visits))
        );
        eprintln!("root entropy {:?} row {:?}", p.entropy_for(v, root), p.table(1).unwrap().get(root));
        let mut kids = Vec::new();
        v.children(root, &mut kids);
        for e in kids.iter().take(25) {
            let cc = v.core(e.child);
            let ce = v.ext(e.child);
            let mut gk = Vec::new();
            v.children(e.child, &mut gk);
            let searched_replies = gk
                .iter()
                .filter(|g| v.ext(g.child).is_some_and(|x| x.nodes_invested > 0) || v.core(g.child).eval_cp != av2_model::record::NO_CP)
                .count();
            eprintln!(
                "  {} eval {} backed {:?} expanded {} ni {:?} replies {} searched {} row {:?} -> row_entropy {:?} own {:?}",
                e.mv.to_uci(),
                cc.eval_cp,
                cc.backed(),
                cc.expanded(),
                ce.map(|x| x.nodes_invested),
                gk.len(),
                searched_replies,
                p.table(1).unwrap().get(e.child).map(|r| (r.expanded, r.h)),
                p.row_entropy(v, root, &Edge { child: e.child, mv: e.mv }),
                p.entropy_for(v, e.child)
            );
        }
        let all: Vec<PosId> = (0..v.len()).map(PosId).collect();
        let some = all.iter().filter(|&&id| p.entropy_for(v, id).is_some_and(f64::is_finite)).count();
        eprintln!("finite entropies: {some} of {}", all.len());
    });
    drop(reader);
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Offline check of the entropy rules on production's own answers (public
/// `api/query`, saved by a script into `PROBE_DIR/responses.json` as
/// `{fen: answer}`).  `PROBE_MODE=plan` writes the FENs to fetch next
/// (`PROBE_DIR/next.txt`: the searched children of the fetched positions,
/// `PROBE_TOP` per position); `PROBE_MODE=eval` builds the tree they
/// describe (an unsearched row's score as the claim on its edge, each
/// fetched position's MultiPV lines as its analysis) and prints what the
/// current rules give next to production's answers.  `PROBE_SHOW` (a file
/// of FENs) prints those positions' blocks and rows.
#[test]
#[ignore]
fn prod_probe() {
    use av2_model::{Closure, GraphWrite, Proof, Status};
    use av2_rules::testkit::Fixture;
    use serde_json::Value;
    let dir = std::path::PathBuf::from(std::env::var("PROBE_DIR").expect("PROBE_DIR"));
    let mode = std::env::var("PROBE_MODE").unwrap_or_else(|_| "eval".into());
    let raw = std::fs::read_to_string(dir.join("responses.json")).unwrap();
    let resp: serde_json::Map<String, Value> = serde_json::from_str(&raw).unwrap();
    let int = |v: &Value| v.as_i64().map(|x| x as i32);
    let status_of = |s: &str| match s {
        "WHITE_WIN" => Status::WhiteWin,
        "BLACK_WIN" => Status::BlackWin,
        "DRAW" => Status::Draw,
        _ => Status::Unknown,
    };
    let searched_row = |m: &Value| m["visits"].as_i64().unwrap_or(0) > 0 || !m["searched_nodes"].is_null();
    let child_fen = |fen: &str, uci: &str| av2_chess::apply_move(fen, uci).ok();
    if mode == "plan" {
        let top: usize = std::env::var("PROBE_TOP").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
        // Positions listed in PROBE_SHOW get every searched child.
        let shown: Vec<String> = std::env::var("PROBE_SHOW")
            .ok()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map(|s| s.lines().map(|l| l.trim().trim_start_matches('\u{feff}').to_string()).filter(|l| !l.is_empty()).collect())
            .unwrap_or_default();
        let mut next = Vec::new();
        for (fen, a) in &resp {
            let all = shown.contains(fen);
            for m in a["moves"].as_array().unwrap().iter().filter(|m| m["status"] == "UNKNOWN" && searched_row(m)).take(if all {
                usize::MAX
            } else {
                top
            }) {
                if all {
                    eprintln!("child {fen} {} -> {:?}", m["uci"], child_fen(fen, m["uci"].as_str().unwrap()));
                }
                if let Some(c) = child_fen(fen, m["uci"].as_str().unwrap())
                    && !resp.contains_key(&c)
                {
                    next.push(c);
                }
            }
        }
        next.sort();
        next.dedup();
        std::fs::write(dir.join("next.txt"), next.join("\n")).unwrap();
        eprintln!("{} to fetch", next.len());
        return;
    }
    av2_proof::entropy::set_legal_count(|fen| av2_chess::legal_moves(fen).ok().map(|m| m.len()));
    let mut f = Fixture::new();
    f.g.set_claims_on_edges(true).unwrap();
    let white_of = |fen: &str, v: Option<i32>| {
        let white = fen.split(' ').nth(1) != Some("b");
        v.map(|x| if white { x } else { -x })
    };
    // Every fetched position: its own record (point = own eval, score =
    // best known), searched when it has an own eval, its MultiPV lines as
    // its analysis (White's point of view); its rows: children.
    let mut ids = std::collections::BTreeMap::new();
    for (fen, a) in &resp {
        let id = f.pos(fen);
        ids.insert(fen.clone(), id);
        let st = status_of(a["status"].as_str().unwrap_or("UNKNOWN"));
        let point = white_of(fen, int(&a["point"]));
        let score = white_of(fen, int(&a["score"]));
        f.set(id, |c| {
            if let Some(p) = point {
                c.eval_cp = p as i16;
            }
            if let Some(s) = score.filter(|_| st == Status::Unknown) {
                c.backed_eval = s.clamp(-9_999, 9_999) as i16;
            }
            c.set_flag(av2_model::record::F_EXPANDED, true);
        });
        if st != Status::Unknown {
            f.close(id, st, Closure::None, Proof::None);
        }
        if point.is_some() {
            f.set_ext(id, |e| e.nodes_invested = 1);
        }
        if let Some(lines) = a["analysis"]["lines"].as_array() {
            let white = fen.split(' ').nth(1) != Some("b");
            let sgn = |x: i64| if white { x } else { -x };
            let conv: Vec<Value> = lines
                .iter()
                .map(|l| match (l["mate"].as_i64(), l["cp"].as_i64()) {
                    (Some(m), _) => serde_json::json!({"mate": sgn(m), "prior_pass": l["prior_pass"]}),
                    (None, Some(cp)) => serde_json::json!({"eval_cp": sgn(cp), "prior_pass": l["prior_pass"]}),
                    _ => serde_json::json!({}),
                })
                .collect();
            f.set_analysis(id, &Value::Array(conv).to_string());
        }
    }
    for (fen, a) in &resp {
        let pid = ids[fen];
        for m in a["moves"].as_array().unwrap() {
            let uci = m["uci"].as_str().unwrap();
            let Some(cf) = child_fen(fen, uci) else { continue };
            let known = resp.contains_key(&cf);
            let cid = f.pos(&cf);
            f.edge(pid, uci, cid);
            let searched = searched_row(m);
            let st = status_of(m["status"].as_str().unwrap_or("UNKNOWN"));
            let point = white_of(fen, int(&m["point"]));
            let score = white_of(fen, int(&m["score"]));
            // An unsearched move's score is the claim on its edge (the
            // engine line it comes from).
            if !searched
                && st == Status::Unknown
                && let Some(s) = score
            {
                f.g.put_claim(pid, av2_model::Move::parse(uci).unwrap(), s.clamp(-9_999, 9_999) as i16).unwrap();
            }
            if known {
                continue;
            }
            if st != Status::Unknown {
                f.close(cid, st, Closure::None, Proof::None);
            } else if searched {
                f.set(cid, |c| {
                    if let Some(p) = point {
                        c.eval_cp = p as i16;
                    }
                    if let Some(s) = score {
                        c.backed_eval = s.clamp(-9_999, 9_999) as i16;
                    }
                });
                f.set_ext(cid, |e| e.nodes_invested = 1);
            }
        }
    }
    let root_fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let root = ids[root_fen];
    let c = av2_proof::Campaign::default_for(1, root);
    let g: &dyn GraphRead = &f.g;
    let (table, rep) = av2_proof::rebuild::rebuild(g, &c, Default::default(), av2_proof::rebuild::Scope::All, 0);
    let mut p = av2_proof::Proofs::new(vec![c], av2_proof::RefreshConfig::default());
    p.set_table(1, table);
    eprintln!("tree: {} positions, {} fetched, rebuild {rep:?}", g.len(), resp.len());
    let show = |h: Option<f64>| match h {
        None => "null".to_string(),
        Some(x) if x.is_infinite() => "inf".to_string(),
        Some(x) => format!("{x:.2}"),
    };
    let api = |h: Option<f64>| h.filter(|x| x.is_finite());
    let (mut changed, mut finite_new, mut finite_old, mut row_mismatch) = (0, 0, 0, 0);
    let mut out = Vec::new();
    for (fen, a) in &resp {
        let id = ids[fen];
        let old = a["entropy_bits"].as_f64();
        let new = api(p.entropy_for(g, id));
        finite_new += new.is_some() as usize;
        finite_old += old.is_some() as usize;
        let differs = match (old, new) {
            (Some(x), Some(y)) => (x - y).abs() > 0.05,
            (x, y) => x.is_some() != y.is_some(),
        };
        changed += differs as usize;
        out.push(format!("{:<72} new {:>8}  prod {:>8}{}", fen, show(new), show(old), if differs { "  *" } else { "" }));
        let mut kids = Vec::new();
        g.children(id, &mut kids);
        for e in &kids {
            if p.row_entropy(g, id, e) != p.entropy_for(g, e.child) {
                row_mismatch += 1;
                let mut ps = Vec::new();
                g.parents(e.child, &mut ps);
                if row_mismatch <= 40 {
                    eprintln!(
                        "  mismatch {} {}: row {} block {} parents {} searched {}",
                        fen,
                        e.mv.to_uci(),
                        show(p.row_entropy(g, id, e)),
                        show(p.entropy_for(g, e.child)),
                        ps.len(),
                        av2_proof::refresh::own_search(g, e.child)
                    );
                }
            }
        }
    }
    out.sort();
    if std::env::var("PROBE_ALL").is_ok() {
        for l in &out {
            eprintln!("{l}");
        }
    }
    eprintln!(
        "fetched {}: changed {changed}; finite new {finite_new}, finite prod {finite_old}; rows != child block: {row_mismatch}",
        resp.len()
    );
    eprintln!("start: new {}  prod {}", show(p.entropy_for(g, root)), show(resp[root_fen]["entropy_bits"].as_f64()));
    let show_pos = |fen: &str| {
        let Some(&id) = ids.get(fen) else {
            eprintln!("{fen}: not fetched");
            return;
        };
        eprintln!(
            "{fen}: new {} {:?}  prod {}",
            show(p.entropy_for(g, id)),
            p.entropy_with_source(g, id).map(|x| x.1),
            show(resp[fen]["entropy_bits"].as_f64())
        );
        let mut kids = Vec::new();
        g.children(id, &mut kids);
        let prod_rows: std::collections::BTreeMap<String, Option<f64>> = resp[fen]["moves"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["uci"].as_str().unwrap().to_string(), m["entropy_bits"].as_f64()))
            .collect();
        for e in &kids {
            let uci = e.mv.to_uci();
            let row = p.row_entropy_with_source(g, id, e);
            eprintln!(
                "    {uci:<6} new {:>8} est {:<5} block {:>8}  prod {:>8}",
                show(row.map(|x| x.0)),
                row.is_some_and(|x| x.1),
                show(p.entropy_for(g, e.child)),
                show(prod_rows.get(&uci).copied().flatten())
            );
        }
    };
    if let Ok(list) = std::env::var("PROBE_SHOW") {
        for fen in std::fs::read_to_string(list).unwrap().lines().filter(|l| !l.trim().is_empty()) {
            show_pos(fen.trim());
        }
    }
    show_pos(root_fen);
}
