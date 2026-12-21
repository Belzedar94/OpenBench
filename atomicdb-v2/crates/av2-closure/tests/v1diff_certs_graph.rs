//! Differential test of the writer halves against v1's own `ingest.py` and
//! management commands: `revoke_closure` (REV-1, REV-3), the tree half of
//! `apply_solve_result` (SOL-2.2..2.5, REV-4) and the `verify_mates` /
//! `recertify_mates` passes (CMD-1, CMD-2).
//!
//! `write_graph_scenarios` (ignored) builds seeded random graphs of real
//! positions with real legal edges (random games, and the knight dance from
//! the start position for transpositions and cycles), closes some nodes
//! (`MATE_PV` with every proof grade and witness lines, some of them chain
//! links, `TB`, `TERMINAL`), marks tombstones and tasks, and picks an
//! operation.  `v1diff/run_v1_graph.py` loads each graph into a throwaway
//! SQLite database (as `manage.py test` does), settles it with v1's
//! `backup_cascade`, records that state, runs the operation with v1's code
//! (the certificate verifier and the prover patched to return the
//! scenario's verdict, as v1's own tests do), and records what changed:
//! closure columns, events, tasks, tombstones (`v1diff/graph_v1.json`,
//! committed).  `graph_matches_v1` loads the settled state, runs the same
//! operation through the doors and the writer's intent half
//! (`tests/common`), and compares.
//!
//! Regenerate: `cargo test -p av2-closure --test v1diff_certs_graph write_graph_scenarios -- --ignored`,
//! then from the repository root, with `PYTHONHASHSEED=0` (v1's cascade pops
//! a set),
//! `python atomicdb-v2/crates/av2-closure/v1diff/run_v1_graph.py
//! atomicdb-v2/crates/av2-closure/v1diff/graph_scenarios.json
//! atomicdb-v2/crates/av2-closure/v1diff/graph_v1.json`.

mod common;

use av2_chess::{canonical_fen, legal_moves, pf, terminal_status};
use av2_closure::regrade::{
    MateRegrade, MateVerdict, RegradeKind, Snapshot, apply_mate_regrade, budget_for_witness, mate_proof_seeds, regrade_candidates,
};
use av2_closure::revoke::revoke_closure;
use av2_closure::solve::{SolveResult, Verification, apply_solve_result};
use av2_closure::won_line_text;
use av2_model::record::{F_EXPANDED, NO_MATE, NO_SLACK};
use av2_model::{Closure, Core, Move, PosId, Proof, Rng, Status};
use av2_rules::effects::{Attribution, ClosureSource};
use common::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/v1diff");

fn pick<'a, T>(rng: &mut Rng, v: &'a [T]) -> &'a T {
    &v[rng.below(v.len() as u64) as usize]
}

// ---------------------------------------------------------------- generation

struct G {
    fens: Vec<String>,
    index: HashMap<String, usize>,
    edges: Vec<(usize, String, usize)>,
    kids: Vec<Vec<(String, usize)>>,
}

impl G {
    fn node(&mut self, fen: String) -> (usize, bool) {
        if let Some(&i) = self.index.get(&fen) {
            return (i, false);
        }
        self.fens.push(fen.clone());
        self.kids.push(Vec::new());
        self.index.insert(fen, self.fens.len() - 1);
        (self.fens.len() - 1, true)
    }
}

fn random_root(rng: &mut Rng) -> String {
    loop {
        let mut fen = av2_chess::start_fen();
        let plies = rng.below(24);
        let mut ok = true;
        for _ in 0..plies {
            let m = legal_moves(&fen).unwrap();
            if m.is_empty() || terminal_status(&fen).unwrap().is_some() {
                ok = false;
                break;
            }
            fen = canonical_fen(&pf::get_fen(&fen, &[pick(rng, &m)]).unwrap());
        }
        if ok && terminal_status(&fen).unwrap().is_none() {
            return fen;
        }
    }
}

fn is_knight_move(fen: &str, uci: &str) -> bool {
    let board = fen.split(' ').next().unwrap();
    let from = uci.as_bytes();
    let (f, r) = ((from[0] - b'a') as usize, (from[1] - b'1') as usize);
    let mut sq = [b'.'; 64];
    for (ri, rank) in board.split('/').enumerate() {
        let mut fi = 0;
        for c in rank.bytes() {
            if c.is_ascii_digit() {
                fi += (c - b'0') as usize;
            } else {
                sq[(7 - ri) * 8 + fi] = c;
                fi += 1;
            }
        }
    }
    matches!(sq[r * 8 + f], b'N' | b'n')
}

fn build(rng: &mut Rng) -> G {
    let knights = rng.chance(0.3);
    let root = if knights { av2_chess::start_fen() } else { random_root(rng) };
    let mut g = G { fens: Vec::new(), index: HashMap::new(), edges: Vec::new(), kids: Vec::new() };
    g.node(root);
    let target = 12 + rng.below(30) as usize;
    let mut frontier = 0usize;
    while frontier < g.fens.len() && g.fens.len() < target {
        let fen = g.fens[frontier].clone();
        if terminal_status(&fen).unwrap().is_some() {
            frontier += 1;
            continue;
        }
        let mut moves = legal_moves(&fen).unwrap();
        if knights {
            moves.retain(|m| is_knight_move(&fen, m));
        }
        let take = 1 + rng.below(moves.len().clamp(1, 4) as u64) as usize;
        for _ in 0..take {
            if moves.is_empty() {
                break;
            }
            let m = moves.remove(rng.below(moves.len() as u64) as usize);
            let child = canonical_fen(&pf::get_fen(&fen, &[&m]).unwrap());
            let (c, _) = g.node(child);
            g.edges.push((frontier, m.clone(), c));
            g.kids[frontier].push((m, c));
        }
        frontier += 1;
    }
    g
}

const TOKENS: [&str; 10] = ["a1a2", "b7b6", "h2h4", "g8f6", "e7e5", "d1h5", "c2c4", "f7f5", "a7a8q", "e1g1"];

fn gen_scenario(rng: &mut Rng, n: usize) -> Value {
    let g = build(rng);
    let len = g.fens.len();
    // [fen, status, closure, proof, won_line, mate_in, clock_slack, best_move, expanded, visits, dead]
    let mut rows: Vec<Value> = Vec::new();
    for (i, fen) in g.fens.iter().enumerate() {
        let expanded = !g.kids[i].is_empty() && rng.chance(0.7);
        rows.push(json!([fen, "UNKNOWN", null, null, null, null, null, null, expanded, rng.below(4) as i64 - 1, rng.chance(0.1)]));
    }
    for i in 0..len {
        if let Some(t) = terminal_status(&g.fens[i]).unwrap() {
            rows[i] = json!([g.fens[i], t.v1(), "TERMINAL", null, null, 0, 100, null, false, 0, rows[i][10]]);
            continue;
        }
        let leaf = g.kids[i].is_empty();
        if !rng.chance(if leaf { 0.55 } else { 0.12 }) {
            continue;
        }
        let k = rng.below(10);
        if k < 7 {
            let status = if rng.chance(0.5) { "WHITE_WIN" } else { "BLACK_WIN" };
            let proof: Value =
                json!(pick(rng, &[Value::Null, json!("ENGINE"), json!("ENGINE"), json!("ANDOR"), json!("TB_LINE"), json!("DISPUTED")]));
            let mut line: Vec<String> = Vec::new();
            if !g.kids[i].is_empty() && rng.chance(0.6) {
                line.push(pick(rng, &g.kids[i]).0.clone());
            }
            for _ in 0..rng.below(5) {
                line.push(pick(rng, &TOKENS).to_string());
            }
            let won: Value = if line.is_empty() && rng.chance(0.5) {
                Value::Null
            } else if line.is_empty() {
                json!("")
            } else {
                json!(line.join(" "))
            };
            let mate = if proof == json!("TB_LINE") || rng.chance(0.1) { Value::Null } else { json!(line.len().max(1)) };
            let slack: Value = if rng.chance(0.2) { Value::Null } else { json!(rng.below(101)) };
            let best: Value = line.first().map(|m| json!(m)).unwrap_or(Value::Null);
            rows[i][1] = json!(status);
            rows[i][2] = json!("MATE_PV");
            rows[i][3] = proof;
            rows[i][4] = won;
            rows[i][5] = mate;
            rows[i][6] = slack;
            rows[i][7] = best;
        } else {
            rows[i][1] = json!(pick(rng, &["WHITE_WIN", "BLACK_WIN", "DRAW"]));
            rows[i][2] = json!("TB");
            rows[i][6] = json!(rng.below(101));
        }
    }
    // chain links: a node whose witness runs through a closed MATE_PV child
    for i in 0..len {
        if rows[i][1] != "UNKNOWN" || !rng.chance(0.35) {
            continue;
        }
        let candidates: Vec<(String, usize)> =
            g.kids[i].iter().filter(|(_, c)| rows[*c][2] == "MATE_PV" && rows[*c][3] != "ANDOR").cloned().collect();
        if let Some((m, c)) = candidates.first() {
            let tail = rows[*c][4].as_str().unwrap_or("").to_string();
            let line = if tail.is_empty() { m.clone() } else { format!("{m} {tail}") };
            let plies = line.split_whitespace().count();
            rows[i] = json!([
                g.fens[i],
                rows[*c][1],
                "MATE_PV",
                pick(rng, &["ENGINE", "ENGINE", "ANDOR"]),
                line,
                plies,
                rng.below(101),
                m,
                rows[i][8],
                rows[i][9],
                rows[i][10]
            ]);
        }
    }
    let edges: Vec<Value> = g.edges.iter().map(|(p, m, c)| json!([p, m, c])).collect();
    let mut tasks = Vec::new();
    for i in 0..len {
        if rng.chance(0.15) {
            tasks.push(json!([
                i,
                rng.below(3),
                pick(rng, &[8_000_000u64, 128_000_000, 4_000_000_000]),
                1,
                pick(rng, &["PENDING", "COMPLETED"])
            ]));
        }
    }
    let op = gen_op(rng, &rows);
    json!({"name": format!("graph-{n}"), "positions": rows, "edges": edges, "tasks": tasks, "op": op})
}

fn gen_op(rng: &mut Rng, rows: &[Value]) -> Value {
    let len = rows.len();
    let k = rng.below(100);
    if k < 45 {
        let closed: Vec<usize> = (0..len).filter(|&i| rows[i][1] != "UNKNOWN").collect();
        let seed = if !closed.is_empty() && rng.chance(0.9) { *pick(rng, &closed) } else { rng.below(len as u64) as usize };
        return json!({"revoke": {"seed": seed, "reason": pick(rng, &["", "test", "mate-witness-refuted"]), "requeue": rng.chance(0.8), "mark_disputed": rng.chance(0.5)}});
    }
    if k < 78 {
        let pos = rng.below(len as u64) as usize;
        let goal = if (rows[pos][1] == "WHITE_WIN" || rows[pos][1] == "BLACK_WIN") && rng.chance(0.6) {
            rows[pos][1].as_str().unwrap().to_string()
        } else {
            pick(rng, &["WHITE_WIN", "BLACK_WIN"]).to_string()
        };
        let outcome = *pick(rng, &["PROVED", "PROVED", "PROVED", "DISPROVED", "DISPROVED", "DISPROVED", "UNKNOWN", "DISPROVED_WHITE_WIN"]);
        let run = rng.below(130) as i64;
        let report = match outcome {
            "PROVED" => json!({"goal": goal, "root": rows[pos][0], "nodes": 1 + rng.below(500), "depth": rng.below(30),
                               "worst_reversible_run": run, "clock_slack": (100 - run).clamp(0, 100)}),
            "DISPROVED_WHITE_WIN" => json!({"result": "DISPROVED_WHITE_WIN", "root": rows[pos][0], "entry_clock": 0, "root_tau": 0,
                                            "states": 1 + rng.below(50), "edges": rng.below(90), "reachable": 1, "zeroing_edges": 0,
                                            "terminal_exits": 0, "max_tau": 0, "positions": rng.below(900), "verifier": "reference"}),
            _ => Value::Null,
        };
        let elapsed = *pick(rng, &[1.0, 0.0, -3.0, 2.5, 1e9, 31.25]);
        return json!({"solve": {"pos": pos, "goal": goal, "outcome": outcome, "report": report, "trusted": rng.chance(0.5),
                                "stage": pick(rng, &["F0", "F1"]), "elapsed": elapsed}});
    }
    let verify = rng.chance(0.5);
    let mut verdicts = serde_json::Map::new();
    for i in 0..len {
        verdicts.insert(i.to_string(), json!(pick(rng, &["PROVEN", "INCONCLUSIVE", "NO_MATE", "NO_MATE"])));
    }
    if verify { json!({"verify_mates": {"verdicts": verdicts}}) } else { json!({"recertify": {"verdicts": verdicts}}) }
}

fn scenarios() -> Vec<Value> {
    let mut rng = Rng::new(28_112_026);
    (0..260).map(|n| gen_scenario(&mut rng, n)).collect()
}

#[test]
#[ignore]
fn write_graph_scenarios() {
    let sc = scenarios();
    let path = format!("{DIR}/graph_scenarios.json");
    std::fs::write(&path, serde_json::to_string(&sc).unwrap()).unwrap();
    eprintln!("wrote {} scenarios to {path}", sc.len());
}

// ---------------------------------------------------------------- replay

fn st(v: &Value) -> Status {
    Status::from_v1(v.as_str().unwrap_or("UNKNOWN")).unwrap()
}
fn cl(v: &Value) -> Closure {
    Closure::from_v1(v.as_str().unwrap_or("")).unwrap()
}
fn pr(v: &Value) -> Proof {
    Proof::from_v1(v.as_str().unwrap_or("")).unwrap()
}

/// The closure columns of a row in the runner's shape.
fn row_of(w: &W, id: PosId) -> Value {
    let c = w.f.core(id);
    let opt = |s: &'static str| if s.is_empty() { Value::Null } else { json!(s) };
    let line = won_line_text(&w.f.g, id);
    let has_line = av2_model::GraphRead::ext(&w.f.g, id).is_some_and(|e| !e.won_line.is_none());
    json!([
        c.status().v1(),
        opt(c.closure().v1()),
        opt(c.proof().v1()),
        if has_line { json!(line) } else { Value::Null },
        c.mate().map(|m| json!(m)).unwrap_or(Value::Null),
        c.slack().map(|m| json!(m)).unwrap_or(Value::Null),
        if c.best_move.is_none() { Value::Null } else { json!(c.best_move.to_uci()) },
    ])
}

struct Loaded {
    w: W,
    ids: Vec<PosId>,
}

fn load(sc: &Value, before: &[Value], tasks_before: &[Value]) -> Loaded {
    let mut w = W::new();
    let mut ids = Vec::new();
    for row in sc["positions"].as_array().unwrap() {
        ids.push(w.f.pos(row[0].as_str().unwrap()));
    }
    for e in sc["edges"].as_array().unwrap() {
        w.f.edge(ids[e[0].as_u64().unwrap() as usize], e[1].as_str().unwrap(), ids[e[2].as_u64().unwrap() as usize]);
    }
    for (i, row) in sc["positions"].as_array().unwrap().iter().enumerate() {
        let b = &before[i];
        let id = ids[i];
        let mut c: Core = w.f.core(id);
        c.set_status(st(&b[0]), cl(&b[1]), pr(&b[2]));
        c.mate_in = b[4].as_u64().map(|m| m as u16).unwrap_or(NO_MATE);
        c.clock_slack = b[5].as_u64().map(|m| m as u8).unwrap_or(NO_SLACK);
        c.best_move = b[6].as_str().map(|m| Move::parse(m).unwrap()).unwrap_or(Move::NONE);
        c.set_flag(F_EXPANDED, row[8].as_bool().unwrap());
        w.f.set(id, |x| *x = Core { ext: x.ext, version: x.version, ..c });
        if let Some(l) = b[3].as_str() {
            w.f.set_won_line(id, l);
        }
        let visits = row[9].as_i64().unwrap() as i32;
        if visits != 0 {
            w.f.set_ext(id, |e| e.visits = visits);
        }
        if row[10].as_bool().unwrap() {
            w.q.borrow_mut().dead.insert(id);
        }
    }
    for t in tasks_before {
        let source = if t[5] == "AUTO" { "AUTO" } else { "FILL" };
        w.q.borrow_mut().add_task(
            ids[t[0].as_u64().unwrap() as usize],
            t[1].as_i64().unwrap() as i32,
            t[2].as_u64().unwrap(),
            t[3].as_u64().unwrap() as u32,
            t[4] == "PENDING",
            source,
        );
    }
    Loaded { w, ids }
}

fn verdict_of(v: &Value) -> MateVerdict {
    match v.as_str() {
        Some("PROVEN") => MateVerdict::Proven,
        Some("NO_MATE") => MateVerdict::NoMate,
        _ => MateVerdict::Inconclusive,
    }
}

fn apply_op(sc: &Value, l: &mut Loaded) -> Value {
    let op = &sc["op"];
    let idx: HashMap<PosId, usize> = l.ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    if let Some(r) = op.get("revoke") {
        let seed = l.ids[r["seed"].as_u64().unwrap() as usize];
        let (reason, requeue, mark) =
            (r["reason"].as_str().unwrap().to_string(), r["requeue"].as_bool().unwrap(), r["mark_disputed"].as_bool().unwrap());
        let rep = l.w.door(|g, env, out| revoke_closure(g, env, out, seed, &reason, requeue, mark).unwrap());
        let revived = l.w.events("CLOSURE_REVOKED").first().and_then(|e| e["revived"].as_u64()).unwrap_or(0);
        return json!({"revoked": rep.revoked.iter().map(|id| idx[id]).collect::<Vec<_>>(), "requeued": rep.requeued, "revived": revived});
    }
    if let Some(s) = op.get("solve") {
        let pos = l.ids[s["pos"].as_u64().unwrap() as usize];
        let outcome = s["outcome"].as_str().unwrap().to_string();
        let verification = match outcome.as_str() {
            "PROVED" => Verification::Proof(serde_json::from_value(s["report"].clone()).unwrap()),
            "DISPROVED_WHITE_WIN" => Verification::Survival(s["report"].clone()),
            _ => Verification::None,
        };
        let elapsed = s["elapsed"].as_f64().unwrap();
        let r = SolveResult {
            task: 1,
            pos,
            goal: st(&s["goal"]),
            outcome: &outcome,
            verification,
            trusted_submitter: s["trusted"].as_bool().unwrap(),
            machine: "m1",
            certificate_bytes: if s["report"].is_null() { 0 } else { 1 },
            budget_stage: s["stage"].clone(),
            solver_seconds: if elapsed.is_nan() { 0.0 } else { elapsed.clamp(0.0, 86_400.0) },
            verify_seconds: 0.0,
        };
        l.w.attribution = Attribution { source: ClosureSource::Solve, provenance: None };
        let out = l.w.door(|g, env, o| apply_solve_result(g, env, o, &r).unwrap());
        return json!({"verified": out.verified, "closed": out.closed, "upgraded": out.upgraded, "disputed": out.disputed, "certificate_nodes": out.certificate_nodes});
    }
    let (verdicts, verify) = match (op.get("verify_mates"), op.get("recertify")) {
        (Some(v), _) => (&v["verdicts"], true),
        (_, Some(v)) => (&v["verdicts"], false),
        _ => panic!("unknown op"),
    };
    // The command reads its batch first (a snapshot), then proves row by row.
    let cands = regrade_candidates(&l.w.f.g, if verify { Proof::None } else { Proof::Engine });
    let snaps: Vec<(PosId, Snapshot)> = cands.iter().map(|&id| (id, Snapshot::of(&l.w.f.g, id))).collect();
    for (id, snap) in snaps {
        if !matches!(snap.status, Status::WhiteWin | Status::BlackWin) {
            continue;
        }
        let plies = snap.won_line.split_whitespace().count();
        let kind = if verify {
            RegradeKind::VerifyMates
        } else {
            RegradeKind::Recertify { budget: budget_for_witness(plies, None), recovered: None }
        };
        let r = MateRegrade {
            pos: id,
            snapshot: snap,
            verdict: verdict_of(&verdicts[idx[&id].to_string()]),
            max_plies: plies as u64 + 2,
            kind,
        };
        l.w.door(|g, env, o| apply_mate_regrade(g, env, o, &r).unwrap());
    }
    if verify {
        let seeds = mate_proof_seeds(&l.w.f.g);
        if !seeds.is_empty() {
            l.w.door(|g, env, _| {
                let mut e = av2_rules::cascade::Env {
                    cfg: env.cfg,
                    effects: &mut *env.effects,
                    zeroing: &mut *env.zeroing,
                    attribution: env.attribution,
                };
                av2_rules::cascade::backup_cascade(g, &seeds, &mut e).unwrap()
            });
        }
    }
    Value::Null
}

/// Door events as `[kind, payload]`, `seconds` dropped (wall clock); rules'
/// events from the sink; `NODE_CLOSED` apart, sorted.
fn events_of(l: &Loaded) -> (Vec<Value>, Vec<Value>) {
    let key = |id: PosId| av2_closure::key_hex(&l.w.f.g, id);
    let mut closed = Vec::new();
    let mut other = Vec::new();
    for x in &l.w.sink.log {
        match x {
            Logged::Closed(c) => closed.push(json!(["NODE_CLOSED", c.payload(&key)])),
            Logged::Rules(e) => other.push(json!([e.kind(), e.payload(&key)])),
            Logged::ProofRefresh(_) => {}
        }
    }
    for e in &l.w.out.events {
        let mut p = e.payload.clone();
        if let Some(o) = p.as_object_mut() {
            o.remove("seconds");
            if let Some(r) = o.get_mut("requeued") {
                *r = json!(!r.is_null());
            }
        }
        other.push(json!([e.kind, p]));
    }
    closed.sort_by_key(|v| v.to_string());
    (closed, other)
}

#[test]
fn graph_matches_v1() {
    // The differential checks the port against v1's rules.  The v2-only rule
    // of the second opinion's finding 1 (on by default since 21 Dec) changes
    // 8 of these scenarios, every one a win with a winning child that does not
    // support it; it is tested in av2-rules/tests/astra_findings.rs.
    av2_rules::config::set_supporting_winners(false);
    let path = format!("{DIR}/graph_v1.json");
    let v1: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&path).expect("v1 golden file")).unwrap();
    let sc = scenarios();
    assert_eq!(sc.len(), v1.len(), "regenerate the golden file (see the module doc)");
    let mut stats: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut failures = Vec::new();
    let mut known = Vec::new();
    let (mut rows_cmp, mut events_cmp) = (0u64, 0u64);
    for (s, want) in sc.iter().zip(&v1) {
        assert_eq!(s["name"], want["name"]);
        let op = s["op"].as_object().unwrap().keys().next().unwrap().clone();
        let before: Vec<Value> = want["before"].as_array().unwrap().clone();
        let mut l = load(s, &before, want["tasks_before"].as_array().unwrap());
        let ret = apply_op(s, &mut l);
        let mut diffs = Vec::new();
        let mut witness_only = true;
        let mut after = before.clone();
        for ch in want["after"].as_array().unwrap() {
            after[ch[0].as_u64().unwrap() as usize] = ch[1].clone();
        }
        for (i, w) in after.iter().enumerate() {
            rows_cmp += 1;
            let got = row_of(&l.w, l.ids[i]);
            if got != *w {
                // CAS-1.3 / DTM-1.1: the witness move of a closure whose
                // distance no child names depends on visit order.
                let same_but_move = got.as_array().unwrap()[..6] == w.as_array().unwrap()[..6];
                witness_only &= same_but_move;
                diffs.push(format!("row {i}: v1 {w} v2 {got}"));
            }
        }
        let (closed, other) = events_of(&l);
        let mut want_closed: Vec<Value> = want["closed"].as_array().unwrap().clone();
        want_closed.sort_by_key(|v| v.to_string());
        events_cmp += (want_closed.len() + want["events"].as_array().unwrap().len()) as u64;
        if closed != want_closed {
            witness_only = false;
            diffs.push(format!("NODE_CLOSED: v1 {want_closed:?} v2 {closed:?}"));
        }
        if other != *want["events"].as_array().unwrap() {
            witness_only = false;
            diffs.push(format!("events: v1 {} v2 {}", want["events"], json!(other)));
        }
        let idx: HashMap<PosId, usize> = l.ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let q = l.w.q.borrow();
        let mut tasks: Vec<Value> = q
            .tasks
            .values()
            .map(|t| json!([idx[&t.pos], t.generation, t.budget, t.multipv, if t.pending { "PENDING" } else { "COMPLETED" }, t.source]))
            .collect();
        tasks.sort_by_key(|v| v.to_string());
        let mut want_tasks: Vec<Value> = want["tasks"].as_array().unwrap().clone();
        want_tasks.sort_by_key(|v| v.to_string());
        if tasks != want_tasks {
            witness_only = false;
            diffs.push(format!("tasks: v1 {want_tasks:?} v2 {tasks:?}"));
        }
        let dead: BTreeSet<usize> = q.dead.iter().map(|id| idx[id]).collect();
        let want_dead: BTreeSet<usize> = want["dead"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as usize).collect();
        if dead != want_dead {
            witness_only = false;
            diffs.push(format!("tombstones: v1 {want_dead:?} v2 {dead:?}"));
        }
        let want_ret = want["ret"].clone();
        if !want_ret.is_null() && ret != want_ret {
            witness_only = false;
            diffs.push(format!("return: v1 {want_ret} v2 {ret}"));
        }
        let e = stats.entry(op).or_default();
        e.0 += 1;
        if diffs.is_empty() {
            e.1 += 1;
        } else if witness_only {
            known.push(format!("{}: {}", s["name"], diffs.join("; ")));
        } else {
            failures.push(format!("{}: {}", s["name"], diffs.join("\n    ")));
        }
    }
    eprintln!("v1 differential (graph): {} scenarios, {rows_cmp} rows and {events_cmp} events compared", sc.len());
    for (k, (n, same)) in &stats {
        eprintln!("  {k}: {n} ({same} identical)");
    }
    eprintln!("  witness move only (CAS-1.3 visit order, rules-port-status step 4): {}", known.len());
    for k in &known {
        eprintln!("    {k}");
    }
    assert!(known.is_empty(), "witness-order differences (none since #376)");
    assert!(failures.is_empty(), "{} differ:\n{}", failures.len(), failures.join("\n"));
}
