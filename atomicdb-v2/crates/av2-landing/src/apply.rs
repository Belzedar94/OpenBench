//! The writer's half of a landing: `ingest_analysis` (spec section 2.2) and
//! the parts of `apply_job` that write (section 2.1 steps 6 and 7), on the
//! batch overlay.  Pure: a function of the graph and the prepared input.

use crate::claims::{ClaimMode, ClaimOutcome, seed_claim};
use crate::landing::Landing;
use crate::prepare::{PreparedLanding, TbPlan};
use crate::showcase;
use av2_chess::mate::Verdict;
use av2_closure::Out;
use av2_expand::Expansion;
use av2_model::{BlobRef, Edge, GraphRead, GraphWrite, Key, Move, PosId};
use av2_prepare::mate::PreparedLine;
use av2_prepare::tb::ServerTables;
use av2_rules::RulesError;
use av2_rules::climb::ClimbEnv;
use serde_json::{Map, Value, json};

/// A number as Python compares it (`int` or `float`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PyNum {
    Int(i64),
    Float(f64),
}

impl PyNum {
    /// `None` for JSON null; `Err` for a value Python would not compare with
    /// an int (a string, a list...).
    pub fn of(v: &Value) -> Result<Option<PyNum>, RulesError> {
        Ok(match v {
            Value::Null => None,
            Value::Bool(b) => Some(PyNum::Int(*b as i64)),
            Value::Number(n) => Some(match n.as_i64() {
                Some(i) => PyNum::Int(i),
                None => PyNum::Float(n.as_f64().unwrap_or(f64::NAN)),
            }),
            other => return Err(RulesError::Rejected(format!("eval_cp {other} is not a number"))),
        })
    }
    fn f(self) -> f64 {
        match self {
            PyNum::Int(i) => i as f64,
            PyNum::Float(f) => f,
        }
    }
    pub fn gt(self, o: PyNum) -> bool {
        match (self, o) {
            (PyNum::Int(a), PyNum::Int(b)) => a > b,
            _ => self.f() > o.f(),
        }
    }
    pub fn lt(self, o: PyNum) -> bool {
        match (self, o) {
            (PyNum::Int(a), PyNum::Int(b)) => a < b,
            _ => self.f() < o.f(),
        }
    }
    pub fn ne(self, o: PyNum) -> bool {
        match (self, o) {
            (PyNum::Int(a), PyNum::Int(b)) => a != b,
            _ => self.f() != o.f(),
        }
    }
    /// Django's `IntegerField` (`int(value)`), on the v2 16-bit column.
    pub fn to_cp(self) -> Result<i16, RulesError> {
        let i = match self {
            PyNum::Int(i) => i,
            PyNum::Float(f) if f.is_finite() => f.trunc() as i64,
            PyNum::Float(f) => return Err(RulesError::Rejected(format!("eval_cp {f} is not an integer"))),
        };
        i16::try_from(i)
            .ok()
            .filter(|v| *v != av2_model::record::NO_CP)
            .ok_or_else(|| RulesError::Rejected(format!("eval_cp {i} does not fit the record")))
    }
}

/// `better for the mover` (`>` for White, `<` for Black).
fn better(stm_white: bool, a: PyNum, b: PyNum) -> bool {
    if stm_white { a.gt(b) } else { a.lt(b) }
}

/// The write depth threshold's default (`av2-server --min-line-depth`,
/// `AV2_MIN_LINE_DEPTH`).  Measured on the 1,231 cp showcases of the
/// 28-Nov-2026 golden rows: no full search stored a line below depth 7 (the
/// shallowest were 8M-node searches at 7 and 8), while searches cut by the
/// mate stop after 288 to ~2,200 nodes stored every line at depth 1 to 5
/// (MoKy, 6-Dec-2026: a depth-1 +181 outranked a 128M +955).  6 keeps one
/// ply of margin under every full search.
pub const DEFAULT_MIN_LINE_DEPTH: u32 = 6;

/// The threshold from the command line or the environment (the command line
/// wins); a value that is not a non-negative integer falls back to
/// [`DEFAULT_MIN_LINE_DEPTH`].  0 turns the threshold off.
pub fn min_line_depth_setting(cli: Option<&str>, env: Option<&str>) -> u32 {
    cli.or(env).and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(DEFAULT_MIN_LINE_DEPTH)
}

/// The depth of a line: the `depth` of its raw UCI `info` line, `None` when
/// it has none (a line without `raw` is never judged shallow).
pub fn line_depth(line: &Value) -> Option<u64> {
    let Value::Object(m) = line else { return None };
    showcase::info_fields(m.get("raw")).get("depth").and_then(Value::as_u64)
}

/// The write depth threshold: a line searched to less than `min_depth` plies
/// (a MultiPV side line of a search the mate stop cut short) writes no value
/// of its own.  Its mate proof, if any, still goes to the closure doors.
pub fn is_shallow(line: &Value, min_depth: u32) -> bool {
    min_depth > 0 && line_depth(line).is_some_and(|d| d < u64::from(min_depth))
}

/// Does the raw UCI `info` line carry a `lowerbound` / `upperbound` score
/// (a fail-high or fail-low: a bound, not the line's value)?
pub fn is_bound(line: &Value) -> bool {
    let Value::Object(m) = line else { return false };
    let Some(raw) = m.get("raw").and_then(Value::as_str) else { return false };
    raw.split_ascii_whitespace().any(|w| w == "lowerbound" || w == "upperbound")
}

/// The lines that write no value of their own: the shallow ones
/// ([`is_shallow`]) and, with the threshold on, every line from the first
/// bound one ([`is_bound`]) down (jean, 13-Dec-2026).  The worker keeps the
/// exact prefix 1..k of a MultiPV ranking (`last_complete_iteration`); the
/// lines kept here are the same prefix, so the last of them still bounds
/// every move left out (the showcase bound).  A pass whose line 1 is a
/// bound writes nothing, like a pass with only shallow lines.
pub fn non_writing(lines: &[Value], min_depth: u32) -> Vec<bool> {
    let first_bound = if min_depth > 0 { lines.iter().position(is_bound) } else { None };
    lines.iter().enumerate().map(|(i, l)| is_shallow(l, min_depth) || first_bound.is_some_and(|b| i >= b)).collect()
}

/// What the landing needs besides the graph.
pub struct LandEnv<'a> {
    /// Where claims live (CLM-1).
    pub claims: ClaimMode,
    /// The write depth threshold ([`is_shallow`]); 0 = off (v1, the golden
    /// replays).
    pub min_line_depth: u32,
    /// The server's tables (the closure doors re-check TB lines, MPV-5.4).
    pub tables: Option<&'a ServerTables>,
    /// Golden-case diagnostics only (`av2-golden`, `AV2_GOLDEN_RACES`): the
    /// children whose closure v1 lost to a concurrent closer.  Their line is
    /// skipped as v1's `continue` skipped it.  Always empty in the writer.
    pub races: std::collections::BTreeSet<Key>,
    /// The losing side's own mate closes the position
    /// ([`av2_closure::mate::close_by_own_line`]; `av2-server`
    /// `AV2_LOSER_OWN_MATE`, on unless 0).  Off: v1, the golden replays.
    pub own_mate: bool,
}

/// The outcome of one landing.
#[derive(Clone, Debug, Default)]
pub struct LandOutcome {
    /// EXP-2.7: the position was closed (v1 `{'skipped': 'already-closed'}`).
    pub skipped: bool,
    /// TB-2.2: a refused worker WDL (`{'tb_rejected': True}`).
    pub tb_rejected: bool,
    /// The landing record (EXP-6.1); `None` when skipped or for a TB result.
    pub landing: Option<Landing>,
    pub expansion: Expansion,
    /// v1's summary: `closed_children`, `revoked`, `certified`.
    pub closed_children: u32,
    pub certified: u32,
    pub revoked: u32,
    /// What the doors did besides the graph and the `Effects` calls
    /// (`NODE_CLOSED` goes through the `ClimbEnv`'s effects): `DBEvent`s and
    /// intents (pending claims, disputed reanalysis, revival).
    pub out: Out,
    /// The preparers' events (`TB_REJECTED`, `TB_LINE_REJECTED`).
    pub prepare_events: Vec<av2_prepare::Event>,
    /// TB-2.4 closed the position (`{'tb_closed': True}`); it climbed itself.
    pub tb_closed: bool,
    /// Children whose claim this pass changed (CLM-3), in line order.
    pub reseeded: Vec<PosId>,
    /// The position's own search mated its mover and closed it
    /// ([`LandEnv::own_mate`]).
    pub closed_own: bool,
}

fn edge_child(g: &dyn GraphRead, parent: PosId, mv: Move, buf: &mut Vec<Edge>) -> Option<PosId> {
    buf.clear();
    g.children(parent, buf);
    buf.iter().find(|e| e.mv == mv).map(|e| e.child)
}

fn blob_json(g: &dyn GraphRead, r: BlobRef) -> Option<Value> {
    if r.is_none() {
        return None;
    }
    g.blob(r).and_then(|b| serde_json::from_slice(&b).ok())
}

/// `ingest_analysis(position_key, lines, nodes_budget, mate_proofs=...,
/// restricted, trusted, arbiter_budget)` for a prepared landing, plus
/// `apply_job`'s `time_invested`.  The climb (stage (b)) is the caller's:
/// with the outcome's `landing` seeds.
pub fn land(g: &mut dyn GraphWrite, p: &PreparedLanding, env: &mut LandEnv, climb: &mut ClimbEnv) -> Result<LandOutcome, RulesError> {
    if p.pos.0 >= g.len() {
        return Err(RulesError::Rejected(format!("no position {}", p.pos)));
    }
    if env.claims != ClaimMode::of(g) {
        return Err(RulesError::Rejected(format!("the landing claims {:?} but the graph keeps claims {:?}", env.claims, ClaimMode::of(g))));
    }
    let fen = g.fen(p.pos).ok_or_else(|| RulesError::Rejected(format!("{} has no FEN", p.pos)))?;
    if Key::of_canonical_fen(&fen) != p.key {
        return Err(RulesError::Rejected(format!("the prepared landing is not for {}", p.pos)));
    }
    let mut out = LandOutcome::default();
    out.prepare_events.extend(p.events.iter().cloned());
    match &p.tb {
        TbPlan::Rejected => {
            out.tb_rejected = true;
            return Ok(out);
        }
        TbPlan::Closure(t) => {
            // TB-2.4: close on the tables and climb from the position; a
            // refusal at apply time is `tb_rejected` (no engine time).
            match av2_closure::tb::apply_prepared_tb(g, climb, &mut out.out, p.pos, t).map_err(door)? {
                Some(_) => {
                    out.tb_closed = true;
                    add_time(g, p)?;
                }
                None => out.tb_rejected = true,
            }
            return Ok(out);
        }
        TbPlan::None => {}
    }
    let snapshot = g.core(p.pos);
    if snapshot.unmeasured() {
        // An "improve distance" search of it (Eclipsia, 3-Dec-2026) also
        // lets a shorter proven line replace a measured child's distance.
        return land_unmeasured(g, p, env, climb, out, p.improve);
    }
    if p.improve && snapshot.measured_win() {
        return land_unmeasured(g, p, env, climb, out, true);
    }
    if !snapshot.is_open() {
        // EXP-2.7: nothing is written but `time_invested`.
        out.skipped = true;
        add_time(g, p)?;
        return Ok(out);
    }
    let snap_ext = g.ext(p.pos).unwrap_or_default();

    // EXP-1.1, first thing: the lines name moves whose edges must exist.
    if let Some(prep) = &p.expansion {
        out.expansion = av2_expand::expand(g, p.pos, prep).map_err(|e| RulesError::Rejected(e.to_string()))?;
    }
    let stm_white = fen.split_whitespace().nth(1) == Some("w");
    // Idempotent (the preparer did it): every cp score on the stored scale.
    let lines = match av2_rules::bands::normalize_lines(&Value::Array(p.lines.clone()), stm_white) {
        Value::Array(a) => a,
        _ => unreachable!(),
    };
    let stored: Vec<Value> = match blob_json(g, snap_ext.analysis) {
        Some(Value::Array(a)) => a,
        Some(Value::Null) | None => Vec::new(),
        Some(_) => return Err(RulesError::Rejected("last_analysis is not a list".into())),
    };
    let arbiter = p.arbiter.max(p.nodes);
    // CLM-2.1
    let seed_arbitrates =
        showcase::seed_arbitrates(&stored, arbiter).ok_or_else(|| RulesError::Rejected("a stored _budget is not a number".into()))?;

    // The write depth threshold: shallow lines seed no claim, do not compete
    // for the eval and do not take the showcase.  A pass with nothing but
    // shallow lines is no search of the position: it adds no nodes, so it
    // cannot make a value it did not write (a claim) count as searched.
    // The same holds for a bound line and the lines after it ([`non_writing`]).
    let shallow_lines: Vec<bool> = non_writing(&lines, env.min_line_depth);
    let deep_lines: Vec<Value> = lines.iter().zip(&shallow_lines).filter(|(_, s)| !**s).map(|(l, _)| l.clone()).collect();
    let only_shallow = !lines.is_empty() && deep_lines.is_empty();

    let mut best: Option<(PyNum, Value, String)> = None;
    // The line index and child of `best`, for the losing side's own mate.
    let mut best_line: Option<(usize, PosId)> = None;
    let mut closed_keys: Vec<PosId> = Vec::new();
    let mut buf = Vec::new();
    for (index, ln) in lines.iter().enumerate() {
        let Value::Object(line) = ln else { return Err(RulesError::Rejected(format!("line {index} is not an object"))) };
        let shallow = shallow_lines[index];
        let uci = match line.get("move") {
            Some(Value::String(s)) => s.clone(),
            Some(_) => String::new(), // never equal to an edge's move
            None => return Err(RulesError::Rejected(format!("line {index} has no move"))),
        };
        let Some(child) = Move::parse(&uci).ok().and_then(|mv| edge_child(g, p.pos, mv, &mut buf)) else {
            continue; // the engine named a move our movegen does not know
        };
        let mv = Move::parse(&uci).expect("parsed above");
        let ev_value = line.get("eval_cp").cloned().unwrap_or(Value::Null);
        let ev = PyNum::of(&ev_value)?;
        // CLM-1.1: the claim (before the mate arms of the same line).
        if let Some(e) = ev
            && !shallow
        {
            match seed_claim(g, env.claims, p.pos, mv, child, e.to_cp()?, seed_arbitrates)? {
                // CLM-3.1: the other parents of a re-seeded child read the new
                // claim (v1).  With D4 no other parent reads it: no audience.
                ClaimOutcome::Reseeded if env.claims == ClaimMode::Child => out.reseeded.push(child),
                ClaimOutcome::Reseeded => {}
                ClaimOutcome::Unchanged | ClaimOutcome::Refused => {}
            }
        }
        if let Some(proof) = p.proofs.get(&index) {
            if !env.races.is_empty() && g.core(child).is_open() && races_skip(g, child, proof, p.trusted, &env.races) {
                continue;
            }
            let o =
                av2_closure::mate::apply_prepared_line(g, climb, &mut out.out, p.pos, child, proof, p.trusted, env.tables).map_err(door)?;
            out.revoked += o.revoked.len() as u32;
            closed_keys.extend(o.closed_keys);
            out.closed_children += o.closed as u32;
            out.certified += o.certified as u32;
            if o.skip_best_eval {
                continue; // a disputed line does not compete for the best eval
            }
        }
        // EXP-2.1: the best eval of the pass, the first strictly better line.
        if let Some(e) = ev
            && !shallow
            && best.as_ref().is_none_or(|(b, _, _)| better(stm_white, e, *b))
        {
            best = Some((e, ev_value.clone(), uci.clone()));
            best_line = Some((index, child));
        }
    }

    // EXP-2.2
    let mut ext = g.ext(p.pos).unwrap_or_default();
    ext.visits = snap_ext.visits.wrapping_add(1);
    if !only_shallow {
        ext.nodes_invested = snap_ext.nodes_invested.wrapping_add(p.nodes);
    }
    // EXP-2.3, on the lines at or above the write depth threshold.
    let arb = if only_shallow {
        showcase::Arbitration { shallower: false, took_showcase: false, last_analysis: None }
    } else {
        showcase::arbitrate(&deep_lines, arbiter, &stored)
            .ok_or_else(|| RulesError::Rejected("the stored showcase cannot be arbitrated".into()))?
    };
    // EXP-2.4: the pass's own numbers, before the guards below.
    let old_passes: Vec<Value> = match blob_json(g, snap_ext.passes) {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    let summary = showcase::pass_summary(
        &lines,
        p.nodes,
        best.as_ref().map(|b| &b.1),
        best.as_ref().map(|b| b.2.as_str()),
        p.restricted,
        arb.took_showcase,
        &crate::time::isoformat(p.now),
    );
    let passes = showcase::push_pass(summary, &old_passes);
    ext.passes = g.put_blob(&serde_json::to_vec(&Value::Array(passes)).expect("JSON"))?;
    if let Some(la) = &arb.last_analysis {
        ext.analysis = g.put_blob(&serde_json::to_vec(&Value::Array(la.clone())).expect("JSON"))?;
    }
    // EXP-2.5: a restricted pass may only improve the eval for the mover.
    if p.restricted
        && let (Some((b, _, _)), Some(stored_cp)) = (&best, snapshot.eval())
        && !better(stm_white, *b, PyNum::Int(i64::from(stored_cp)))
    {
        best = None;
    }
    // EXP-2.6: a shallower pass decides nothing.
    if arb.shallower {
        best = None;
    }
    let mut core = g.core(p.pos);
    core.best_move = snapshot.best_move;
    core.eval_cp = snapshot.eval_cp;
    if let Some((b, _, mv)) = &best {
        if !mv.is_empty() {
            core.best_move = Move::parse(mv).map_err(|e| RulesError::Rejected(e.to_string()))?;
        }
        core.eval_cp = b.to_cp()?;
    }
    g.put_core(p.pos, core)?;
    g.put_ext(p.pos, ext)?;

    // The losing side's own mate: the pass's best line mates the mover, its
    // line verified, and its child is closed for the winner.  The trust gate
    // (MPV-2.8) applies as it does to the child, and a disputed line never
    // competes for the best eval.  A
    // pass that searched only some moves, or that decides no value (all
    // lines shallow, or shallower than the stored search), closes nothing.
    if env.own_mate
        && !p.restricted
        && !only_shallow
        && !arb.shallower
        && let Some((index, child)) = best_line
        && let Some(PreparedLine::Mate { winner_white, pv_rest, verdict, .. }) = p.proofs.get(&index)
        && *winner_white != stm_white
        && *verdict != Verdict::NoMate
        && (*verdict == Verdict::Proven || p.trusted)
        && let Some(first) = lines[index].get("move").and_then(Value::as_str)
    {
        let mut line = Vec::with_capacity(pv_rest.len() + 1);
        line.push(first.to_string());
        line.extend(pv_rest.iter().cloned());
        if av2_closure::mate::close_by_own_line(g, climb, &mut out.out, p.pos, child, &line, *winner_white).map_err(door)? {
            closed_keys.push(p.pos);
            out.closed_own = true;
        }
    }

    // EXP-6.1
    out.landing = Some(Landing::of(g, p.pos, &closed_keys, &out.reseeded, p.attribution.source));
    add_time(g, p)?;
    Ok(out)
}

/// A search of an unmeasured win (owner, 1-Dec-2026: a tablebase-line
/// closure, or a closure standing on one, which a user may still have
/// analysed so that a proven mate line measures it).  Only the mate lines
/// act, on the children, as in any landing: MPV-2.6 closes an open child on
/// a proven line, MPV-4.1 measures a closed one.  The position keeps its
/// status, closure, eval and best move; its distance, and its ancestors',
/// come from the climb's distance refresh.  Counters move as for a landing.
fn land_unmeasured(
    g: &mut dyn GraphWrite,
    p: &PreparedLanding,
    env: &mut LandEnv,
    climb: &mut ClimbEnv,
    mut out: LandOutcome,
    improving: bool,
) -> Result<LandOutcome, RulesError> {
    if let Some(prep) = &p.expansion {
        out.expansion = av2_expand::expand(g, p.pos, prep).map_err(|e| RulesError::Rejected(e.to_string()))?;
    }
    let mut closed_keys: Vec<PosId> = Vec::new();
    let mut buf = Vec::new();
    for (index, ln) in p.lines.iter().enumerate() {
        let Some(proof) = p.proofs.get(&index) else { continue };
        let Some(uci) = ln.get("move").and_then(Value::as_str) else { continue };
        let Some(mv) = Move::parse(uci).ok() else { continue };
        let Some(child) = edge_child(g, p.pos, mv, &mut buf) else { continue };
        // The "improve distance" request: a shorter proven line replaces a
        // closed child's distance (and then the position's own line).
        if improving {
            let improved = av2_closure::mate::improve_with_line(g, climb, &mut out.out, p.pos, child, proof, env.tables).map_err(door)?;
            if !improved.is_empty() {
                out.certified += 1;
                closed_keys.extend(improved);
                adopt_shorter_own_line(g, p.pos, mv, child)?;
                continue;
            }
        }
        let o = av2_closure::mate::apply_prepared_line(g, climb, &mut out.out, p.pos, child, proof, p.trusted, env.tables).map_err(door)?;
        out.revoked += o.revoked.len() as u32;
        let measured_child = !o.closed_keys.is_empty();
        closed_keys.extend(o.closed_keys);
        out.closed_children += o.closed as u32;
        out.certified += o.certified as u32;
        if improving && measured_child {
            adopt_shorter_own_line(g, p.pos, mv, child)?;
        }
    }
    let mut ext = g.ext(p.pos).unwrap_or_default();
    ext.visits = ext.visits.wrapping_add(1);
    ext.nodes_invested = ext.nodes_invested.wrapping_add(p.nodes);
    g.put_ext(p.pos, ext)?;
    out.landing = Some(Landing::of(g, p.pos, &closed_keys, &[], p.attribution.source));
    add_time(g, p)?;
    Ok(out)
}

/// The "improve distance" request: when the child through `mv` now proves
/// a shorter mate than the position's own line, the position's line becomes
/// `mv` followed by the child's line (status and closure kind unchanged
/// unless the position's own witness was MATE_PV, which stays MATE_PV with
/// an AND/OR grade).  Only a winner to move has a line of its own here.
fn adopt_shorter_own_line(g: &mut dyn GraphWrite, pos: PosId, mv: Move, child: PosId) -> Result<(), RulesError> {
    let c = g.core(pos);
    let kid = g.core(child);
    let winner_to_move = (c.status() == av2_model::Status::WhiteWin) != c.black_to_move();
    if !winner_to_move || kid.status() != c.status() {
        return Ok(());
    }
    let (Some(own), Some(k)) = (c.mate(), kid.mate()) else { return Ok(()) };
    let new = k as u32 + 1;
    if new >= own as u32 {
        return Ok(());
    }
    let tail = av2_closure::won_line_text(&*g, child);
    if tail.is_empty() {
        return Ok(());
    }
    let line = format!("{} {tail}", mv.to_uci());
    let mut c2 = c;
    c2.mate_in = new.min(u32::from(u16::MAX) - 1) as u16;
    c2.best_move = mv;
    if c.closure() == av2_model::Closure::MatePv {
        c2.set_status(c.status(), c.closure(), av2_model::Proof::AndOr);
    }
    g.put_core(pos, c2)?;
    av2_closure::set_won_line(g, pos, Some(&line)).map_err(door)?;
    Ok(())
}

fn door(e: av2_closure::DoorError) -> RulesError {
    match e {
        av2_closure::DoorError::Graph(g) => RulesError::Graph(g),
        other => RulesError::Rejected(other.to_string()),
    }
}

/// The diagnostic of [`LandEnv::races`]: the line would close the open
/// child (MPV-2.6), and v1 lost that closure.
fn races_skip(
    g: &dyn GraphRead,
    child: PosId,
    proof: &av2_prepare::mate::PreparedLine,
    trusted: bool,
    races: &std::collections::BTreeSet<Key>,
) -> bool {
    let v = proof.verdict_v1();
    let closes = v != "NO_MATE" && (v == "PROVEN" || trusted);
    closes && g.fen(child).is_some_and(|f| races.contains(&Key::of_canonical_fen(&f)))
}

/// `apply_job` step 7: `time_invested += elapsed` (float addition, as SQL
/// does it) unless the result was rejected; a zero elapsed writes nothing.
fn add_time(g: &mut dyn GraphWrite, p: &PreparedLanding) -> Result<(), RulesError> {
    if p.elapsed != 0.0 {
        let mut ext = g.ext(p.pos).unwrap_or_default();
        ext.time_invested += p.elapsed;
        g.put_ext(p.pos, ext)?;
    }
    Ok(())
}

/// v1's job summary for a landing (what `IngestJob.summary` holds).
pub fn summary(o: &LandOutcome, absorbed: usize) -> Value {
    let mut s = Map::new();
    if o.tb_rejected {
        s.insert("tb_rejected".into(), json!(true));
    } else if o.tb_closed {
        s.insert("tb_closed".into(), json!(true));
    } else if o.skipped {
        s.insert("skipped".into(), json!("already-closed"));
    } else {
        s.insert("closed_children".into(), json!(o.closed_children));
        s.insert("propagation".into(), json!("deferred"));
        if o.revoked > 0 {
            s.insert("revoked".into(), json!(o.revoked));
        }
        if o.certified > 0 {
            s.insert("certified".into(), json!(o.certified));
        }
        if o.closed_own {
            s.insert("closed_own".into(), json!(true));
        }
    }
    if absorbed > 0 {
        s.insert("absorbed".into(), json!(absorbed));
    }
    Value::Object(s)
}
