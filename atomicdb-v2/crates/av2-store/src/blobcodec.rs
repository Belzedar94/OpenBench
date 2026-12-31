//! The packed form of the engine text in `blob.arena`.
//!
//! An analysis is JSON that says most things twice: every line carries the
//! engine's own `raw` text, and its evaluation, best move and variation again
//! as fields.  The packed form keeps each number and move once (a move in 2
//! bytes) and writes the text back exactly.  On a sample of production's arena
//! (231,272 blobs, 22-Dec-2026) it takes 5.2 times less space.
//!
//! `pack` unpacks its own result and compares: what does not come back byte
//! for byte, or gets no smaller, is stored as it is.  So the layouts below are
//! no contract with whoever writes the text; an unknown one only costs space.
//!
//! In the arena a packed blob has the top bit of its length word set (`PACKED`),
//! which no plain blob has: both kinds live side by side.
//!
//! Body: one tag byte, then
//! - `LINE`: the moves of a space-separated line, 2 bytes each;
//! - `LINES`, `LINES_PG`: `last_analysis`, a list of engine lines;
//! - `PASSES`, `PASSES_PG`: `analysis_passes`, one summary per search.
//!
//! `_PG` is the text as Postgres wrote it (v1's `jsonb`: keys by length, a
//! space after `,` and `:`); the other is `serde_json`'s (keys sorted, none).

use serde_json::{Map, Value};
use std::fmt::Write;

/// Bit of a blob's length word: the bytes are packed.
pub const PACKED: u32 = 1 << 31;

const LINE: u8 = 1;
const LINES: u8 = 2;
const LINES_PG: u8 = 3;
const PASSES: u8 = 4;
const PASSES_PG: u8 = 5;

/// Larger blobs (certificates) are stored as they are.
const MAX_IN: usize = 1 << 20;
/// More than any text of `MAX_IN` bytes unpacks to: a damaged body stops here.
const MAX_OUT: usize = 4 * MAX_IN;

/// The packed form of `b`, if there is one that is smaller and gives `b` back.
pub fn pack(b: &[u8]) -> Option<Vec<u8>> {
    if b.len() < 4 || b.len() > MAX_IN {
        return None;
    }
    let p = if b[0] == b'[' { pack_json(b)? } else { pack_line(b)? };
    (p.len() < b.len() && unpack(&p).as_deref() == Some(b)).then_some(p)
}

/// The text a packed body stands for (`None`: not a body `pack` wrote).
pub fn unpack(p: &[u8]) -> Option<Vec<u8>> {
    // A reader that races with the writer can hand over any length word.
    if p.len() > MAX_IN {
        return None;
    }
    let mut r = Rd { b: p, at: 1 };
    let mut o = String::with_capacity(p.len() * 8);
    match *p.first()? {
        LINE => {
            let n = (p.len() - 1) / 2;
            moves(&mut r, n, &mut o, "", " ")?;
        }
        t @ (LINES | LINES_PG) => unpack_lines(&mut r, t == LINES_PG, &mut o)?,
        t @ (PASSES | PASSES_PG) => unpack_passes(&mut r, t == PASSES_PG, &mut o)?,
        _ => return None,
    }
    (r.at == p.len()).then(|| o.into_bytes())
}

// ------------------------------------------------------------------ numbers

fn put(o: &mut Vec<u8>, mut n: u64) {
    while n > 127 {
        o.push(n as u8 | 128);
        n >>= 7;
    }
    o.push(n as u8);
}

fn put_i(o: &mut Vec<u8>, n: i64) {
    put(o, ((n << 1) ^ (n >> 63)) as u64);
}

struct Rd<'a> {
    b: &'a [u8],
    at: usize,
}

impl Rd<'_> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.at)?;
        self.at += 1;
        Some(v)
    }
    fn num(&mut self) -> Option<u64> {
        let mut n = 0u64;
        for s in (0..64).step_by(7) {
            let c = self.u8()?;
            n |= u64::from(c & 127) << s;
            if c < 128 {
                return Some(n);
            }
        }
        None
    }
    fn int(&mut self) -> Option<i64> {
        self.num().map(|n| (n >> 1) as i64 ^ -((n & 1) as i64))
    }
}

/// The number `s` spells, if writing it again gives `s`.
fn plain<T: std::str::FromStr + ToString>(s: &str) -> Option<T> {
    s.parse::<T>().ok().filter(|n| n.to_string() == s)
}

// -------------------------------------------------------------------- moves

const PROMO: &[u8] = b"\0qrbnk";

fn put_move(o: &mut Vec<u8>, m: &str) -> Option<()> {
    let b = m.as_bytes();
    let sq =
        |f: u8, r: u8| ((b'a'..=b'h').contains(&f) && (b'1'..=b'8').contains(&r)).then(|| u16::from(f - b'a') | u16::from(r - b'1') << 3);
    let p = match b.len() {
        4 => 0,
        5 => PROMO.iter().position(|&c| c == b[4])? as u16,
        _ => return None,
    };
    o.extend_from_slice(&(sq(b[0], b[1])? | sq(b[2], b[3])? << 6 | p << 12).to_le_bytes());
    Some(())
}

/// `n` moves, each after `sep` but the first, and each inside `quote`s.
fn moves(r: &mut Rd<'_>, n: usize, o: &mut String, quote: &str, sep: &str) -> Option<()> {
    if n > r.b.len() {
        return None;
    }
    for i in 0..n {
        let v = u16::from(r.u8()?) | u16::from(r.u8()?) << 8;
        if i > 0 {
            o.push_str(sep);
        }
        o.push_str(quote);
        for s in [v & 63, v >> 6 & 63] {
            o.push((b'a' + (s & 7) as u8) as char);
            o.push((b'1' + (s >> 3) as u8) as char);
        }
        let p = *PROMO.get(usize::from(v >> 12))?;
        if p != 0 {
            o.push(p as char);
        }
        o.push_str(quote);
    }
    Some(())
}

fn pack_line(b: &[u8]) -> Option<Vec<u8>> {
    let mut o = Vec::with_capacity(1 + b.len() / 2);
    o.push(LINE);
    for m in std::str::from_utf8(b).ok()?.split(' ') {
        put_move(&mut o, m)?;
    }
    Some(o)
}

// --------------------------------------------------------------------- JSON

fn pack_json(b: &[u8]) -> Option<Vec<u8>> {
    let Value::Array(list) = serde_json::from_slice::<Value>(b).ok()? else { return None };
    let first = list.first()?.as_object()?;
    // `[{"key": value` or `[{"key":value`: the space after the first colon.
    let pg = b.windows(2).find(|w| w[0] == b':')?[1] == b' ';
    let raw = first.contains_key("raw");
    let mut o = vec![match (raw, pg) {
        (true, false) => LINES,
        (true, true) => LINES_PG,
        (false, false) => PASSES,
        (false, true) => PASSES_PG,
    }];
    put(&mut o, list.len() as u64);
    let mut same = None;
    for l in &list {
        let l = l.as_object()?;
        if raw { pack_engine_line(l, &mut same, &mut o)? } else { pack_pass(l, &mut o)? }
    }
    Some(o)
}

/// Writes one object: its members in the order given.
struct Obj<'a> {
    o: &'a mut String,
    pg: bool,
    any: bool,
}

impl Obj<'_> {
    fn key(&mut self, k: &str) -> &mut String {
        self.o.push_str(match (self.any, self.pg) {
            (false, _) => "{",
            (true, false) => ",",
            (true, true) => ", ",
        });
        self.any = true;
        let _ = write!(self.o, "\"{k}\":{}", if self.pg { " " } else { "" });
        self.o
    }
    fn show(&mut self, k: &str, v: impl std::fmt::Display) {
        let _ = write!(self.key(k), "{v}");
    }
    fn opt(&mut self, k: &str, v: Option<i64>) {
        match v {
            Some(v) => self.show(k, v),
            None => self.show(k, "null"),
        }
    }
}

fn list(r: &mut Rd<'_>, pg: bool, o: &mut String, mut item: impl FnMut(&mut Rd<'_>, &mut Obj<'_>) -> Option<()>) -> Option<()> {
    o.push('[');
    for i in 0..r.num()? {
        if i > 0 {
            o.push_str(if pg { ", " } else { "," });
        }
        item(r, &mut Obj { o, pg, any: false })?;
        o.push('}');
        if o.len() > MAX_OUT {
            return None;
        }
    }
    o.push(']');
    Some(())
}

// ------------------------------------------------------------- engine lines

/// v1's mate score: 10,000 minus the distance, for the side that mates.
fn mate_cp(m: i64) -> i64 {
    if m > 0 { 10_000 - m } else { -10_000 - m }
}

// First flag byte.
const HAS_BUDGET: u8 = 1;
const NO_PV: u8 = 2;
/// Nodes, speed, hash, table hits and time are those of the line before.
const SAME: u8 = 4;
const MATE: u8 = 8;
const TRUNCATED: u8 = 16;
const LOWER: u8 = 32;
const UPPER: u8 = 64;
/// `pv` holds only the first moves of the engine's.
const SHORT_PV: u8 = 128;
// Second flag byte.
/// `mate` is the engine's with the other sign (Black to move).
const MATE_NEG: u8 = 1;
/// `eval_cp` is the engine's with the other sign.
const EVAL_NEG: u8 = 2;
/// `eval_cp` is neither: it follows.
const EVAL_OWN: u8 = 4;
const PRIOR: u8 = 8;
/// The size of the hash table follows, which the worker writes behind how
/// full it is (` hash 1024MB`).
const HASH: u8 = 16;

fn pack_engine_line(l: &Map<String, Value>, same: &mut Option<[u64; 5]>, o: &mut Vec<u8>) -> Option<()> {
    let mut t = l.get("raw")?.as_str()?.split(' ').peekable();
    let mut field = |name: &str| (t.next()? == name).then(|| t.next()).flatten();
    if field("info")? != "depth" {
        return None;
    }
    // `info depth N`: the pair was (info, depth), so N comes alone.
    let depth: u64 = plain(t.next()?)?;
    let mut field = |name: &str| (t.next()? == name).then(|| t.next()).flatten();
    let seldepth: u64 = plain(field("seldepth")?)?;
    let multipv: u64 = plain(field("multipv")?)?;
    let mate = match field("score")? {
        "cp" => false,
        "mate" => true,
        _ => return None,
    };
    let v: i64 = plain(t.next()?)?;
    let bound = match *t.peek()? {
        "lowerbound" => LOWER,
        "upperbound" => UPPER,
        _ => 0,
    };
    if bound != 0 {
        t.next();
    }
    let mut nums = [0u64; 5];
    let mut hash: Option<u64> = None;
    for (n, name) in nums.iter_mut().zip(["nodes", "nps", "hashfull", "tbhits", "time"]) {
        if t.next()? != name {
            return None;
        }
        *n = plain(t.next()?)?;
        if name == "hashfull" && t.next_if(|w| *w == "hash").is_some() {
            hash = Some(plain(t.next()?.strip_suffix("MB")?)?);
        }
    }
    if t.next()? != "pv" {
        return None;
    }
    let line: Vec<&str> = t.collect();
    let pv = match l.get("pv") {
        Some(p) => Some(p.as_array()?.len()),
        None => None,
    };
    let (mut f, mut g) = (bound, 0u8);
    let budget = match l.get("_budget") {
        Some(b) => Some(b.as_u64()?),
        None => None,
    };
    f |= if budget.is_some() { HAS_BUDGET } else { 0 };
    f |= if pv.is_none() { NO_PV } else { 0 };
    f |= if *same == Some(nums) { SAME } else { 0 };
    f |= if mate { MATE } else { 0 };
    f |= if l.contains_key("pv_truncated") { TRUNCATED } else { 0 };
    f |= if pv.is_some_and(|n| n != line.len()) { SHORT_PV } else { 0 };
    g |= if mate && l.get("mate")?.as_i64()? != v { MATE_NEG } else { 0 };
    g |= if l.contains_key("prior_pass") { PRIOR } else { 0 };
    g |= if hash.is_some() { HASH } else { 0 };
    let (eval, own) = (l.get("eval_cp")?.as_i64()?, if mate { mate_cp(v) } else { v });
    g |= match eval {
        e if e == own => 0,
        e if e == own.checked_neg()? => EVAL_NEG,
        _ => EVAL_OWN,
    };
    o.extend_from_slice(&[f, g]);
    if let Some(b) = budget {
        put(o, b);
    }
    for n in [depth, seldepth, multipv] {
        put(o, n);
    }
    put_i(o, v);
    if f & SAME == 0 {
        nums.iter().for_each(|&n| put(o, n));
    }
    if let Some(h) = hash {
        put(o, h);
    }
    if g & EVAL_OWN != 0 {
        put_i(o, eval);
    }
    if f & SHORT_PV != 0 {
        put(o, pv? as u64);
    }
    put(o, line.len() as u64);
    for m in line {
        put_move(o, m)?;
    }
    *same = Some(nums);
    Some(())
}

fn unpack_lines(r: &mut Rd<'_>, pg: bool, o: &mut String) -> Option<()> {
    let mut nums = [0u64; 5];
    list(r, pg, o, |r, w| {
        let (f, g) = (r.u8()?, r.u8()?);
        let budget = if f & HAS_BUDGET != 0 { Some(r.num()?) } else { None };
        let (depth, seldepth, multipv, v) = (r.num()?, r.num()?, r.num()?, r.int()?);
        if f & SAME == 0 {
            for n in &mut nums {
                *n = r.num()?;
            }
        }
        let hash = if g & HASH != 0 { format!(" hash {}MB", r.num()?) } else { String::new() };
        let own = if f & MATE != 0 { mate_cp(v) } else { v };
        let eval = match g & (EVAL_NEG | EVAL_OWN) {
            0 => own,
            EVAL_NEG => own.checked_neg()?,
            _ => r.int()?,
        };
        let short = if f & SHORT_PV != 0 { Some(r.num()? as usize) } else { None };
        let n = r.num()? as usize;
        // The moves start here; the fields before `raw` read them again.
        let at = r.at;
        let mate = (f & MATE != 0).then_some(if g & MATE_NEG != 0 { v.checked_neg()? } else { v });

        let pv = |r: &Rd<'_>, w: &mut Obj<'_>| -> Option<()> {
            if f & NO_PV == 0 {
                let k = short.unwrap_or(n);
                let o = w.key("pv");
                o.push('[');
                moves(&mut Rd { b: r.b, at }, k.min(n), o, "\"", if pg { ", " } else { "," })?;
                o.push(']');
            }
            Some(())
        };
        let raw = |r: &mut Rd<'_>, w: &mut Obj<'_>| -> Option<()> {
            let o = w.key("raw");
            let _ = write!(
                o,
                "\"info depth {depth} seldepth {seldepth} multipv {multipv} score {} {v}{} nodes {} nps {} hashfull {}{hash} tbhits {} time {} pv ",
                if f & MATE != 0 { "mate" } else { "cp" },
                match f & (LOWER | UPPER) {
                    0 => "",
                    LOWER => " lowerbound",
                    _ => " upperbound",
                },
                nums[0],
                nums[1],
                nums[2],
                nums[3],
                nums[4]
            );
            moves(r, n, o, "", " ")?;
            o.push('"');
            Some(())
        };
        let mv = |r: &Rd<'_>, w: &mut Obj<'_>| moves(&mut Rd { b: r.b, at }, 1.min(n), w.key("move"), "\"", "");
        let flag = |w: &mut Obj<'_>, on: bool, k: &str| {
            if on {
                w.show(k, true);
            }
        };
        let (prior, truncated) = (g & PRIOR != 0, f & TRUNCATED != 0);
        if pg {
            pv(r, w)?;
            raw(r, w)?;
            w.opt("mate", mate);
            mv(r, w)?;
            if let Some(b) = budget {
                w.show("_budget", b);
            }
            w.show("eval_cp", eval);
            flag(w, prior, "prior_pass");
            flag(w, truncated, "pv_truncated");
        } else {
            if let Some(b) = budget {
                w.show("_budget", b);
            }
            w.show("eval_cp", eval);
            w.opt("mate", mate);
            mv(r, w)?;
            flag(w, prior, "prior_pass");
            pv(r, w)?;
            flag(w, truncated, "pv_truncated");
            raw(r, w)?;
        }
        Some(())
    })
}

// ---------------------------------------------------------- search summaries

const P_MATE: u8 = 1;
const P_SHOWCASE: u8 = 2;
const P_RESTRICTED: u8 = 4;
/// The budget is the node count.
const P_BUDGET: u8 = 8;
const P_MOVE: u8 = 16;
const P_EVAL: u8 = 32;
/// No microseconds in `at` (Python writes none when they are 0).
const P_WHOLE: u8 = 64;

/// Days from 1970-01-01 of a date, and back (Howard Hinnant's algorithms).
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn date(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, doy - (153 * mp + 2) / 5 + 1)
}

/// Microseconds since 1970 of `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00`.
fn stamp(s: &str) -> Option<(u64, bool)> {
    let s = s.strip_suffix("+00:00")?;
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let us = if s.len() == 19 { 0 } else { (s.len() == 26).then(|| n(20, 26)).flatten()? };
    let secs = days(n(0, 4)?, n(5, 7)?, n(8, 10)?) * 86_400 + n(11, 13)? * 3600 + n(14, 16)? * 60 + n(17, 19)?;
    Some((u64::try_from(secs * 1_000_000 + us).ok()?, s.len() == 19))
}

fn show_stamp(us: u64, whole: bool) -> String {
    let secs = us / 1_000_000;
    let (y, m, d) = date((secs / 86_400) as i64);
    let t = secs % 86_400;
    let mut s = format!("\"{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60);
    if !whole {
        let _ = write!(s, ".{:06}", us % 1_000_000);
    }
    s.push_str("+00:00\"");
    s
}

fn pack_pass(l: &Map<String, Value>, o: &mut Vec<u8>) -> Option<()> {
    let int = |k: &str| match l.get(k)? {
        Value::Null => Some(None),
        v => v.as_i64().map(Some),
    };
    let (mate, eval) = (int("mate")?, int("eval_cp")?);
    let mv = match l.get("move")? {
        Value::Null => None,
        m => Some(m.as_str()?),
    };
    let (at, whole) = stamp(l.get("at")?.as_str()?)?;
    let num = |k: &str| l.get(k)?.as_u64();
    let (nodes, budget) = (num("nodes")?, num("budget")?);
    let mut f = 0;
    for (on, bit) in [
        (mate.is_some(), P_MATE),
        (l.get("showcase")?.as_bool()?, P_SHOWCASE),
        (l.get("restricted")?.as_bool()?, P_RESTRICTED),
        (nodes == budget, P_BUDGET),
        (mv.is_some(), P_MOVE),
        (eval.is_some(), P_EVAL),
        (whole, P_WHOLE),
    ] {
        f |= if on { bit } else { 0 };
    }
    o.push(f);
    put(o, at);
    if let Some(m) = mv {
        put_move(o, m)?;
    }
    for v in [eval, mate].into_iter().flatten() {
        put_i(o, v);
    }
    for n in [num("depth")?, num("seldepth")?, num("lines")?, nodes] {
        put(o, n);
    }
    if nodes != budget {
        put(o, budget);
    }
    Some(())
}

fn unpack_passes(r: &mut Rd<'_>, pg: bool, o: &mut String) -> Option<()> {
    list(r, pg, o, |r, w| {
        let f = r.u8()?;
        let us = r.num()?;
        // Up to the year 9999, the last one of four digits.
        if us >= 253_402_300_800_000_000 {
            return None;
        }
        let at = show_stamp(us, f & P_WHOLE != 0);
        let mut mv = String::new();
        if f & P_MOVE != 0 {
            moves(r, 1, &mut mv, "\"", "")?
        } else {
            mv.push_str("null")
        }
        let eval = if f & P_EVAL != 0 { Some(r.int()?) } else { None };
        let mate = if f & P_MATE != 0 { Some(r.int()?) } else { None };
        let (depth, seldepth, lines, nodes) = (r.num()?, r.num()?, r.num()?, r.num()?);
        let budget = if f & P_BUDGET != 0 { nodes } else { r.num()? };
        let (showcase, restricted) = (f & P_SHOWCASE != 0, f & P_RESTRICTED != 0);
        w.show("at", &at);
        if pg {
            w.opt("mate", mate);
            w.show("move", &mv);
            w.show("depth", depth);
            w.show("lines", lines);
            w.show("nodes", nodes);
            w.show("budget", budget);
            w.opt("eval_cp", eval);
            w.show("seldepth", seldepth);
            w.show("showcase", showcase);
            w.show("restricted", restricted);
        } else {
            w.show("budget", budget);
            w.show("depth", depth);
            w.opt("eval_cp", eval);
            w.show("lines", lines);
            w.opt("mate", mate);
            w.show("move", &mv);
            w.show("nodes", nodes);
            w.show("restricted", restricted);
            w.show("seldepth", seldepth);
            w.show("showcase", showcase);
        }
        Some(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW: &str = r#"[{"_budget":128000573,"eval_cp":2766,"mate":null,"move":"g4h5","pv":["g4h5","a8a7"],"raw":"info depth 28 seldepth 29 multipv 1 score cp 2766 nodes 128000573 nps 1438580 hashfull 997 tbhits 0 time 88977 pv g4h5 a8a7"},{"eval_cp":2579,"mate":null,"move":"f1a6","prior_pass":true,"pv":["f1a6"],"pv_truncated":true,"raw":"info depth 28 seldepth 31 multipv 2 score cp 2579 nodes 128000573 nps 1438580 hashfull 997 tbhits 0 time 88977 pv f1a6 b7b8q"}]"#;
    const PG: &str = r#"[{"pv": ["g8h6"], "raw": "info depth 24 seldepth 42 multipv 1 score cp -423 lowerbound nodes 128001056 nps 7711836 hashfull 139 tbhits 4548 time 16598 pv g8h6", "mate": null, "move": "g8h6", "_budget": 128001056, "eval_cp": 423}, {"raw": "info depth 24 seldepth 4 multipv 2 score mate -2 nodes 128001056 nps 7711836 hashfull 139 tbhits 4548 time 16598 pv h3d7 c7b6", "mate": 2, "move": "h3d7", "eval_cp": 9998, "pv_truncated": true}]"#;
    const PASS: &str = r#"[{"at":"2026-12-07T00:45:51.547000+00:00","budget":2784,"depth":5,"eval_cp":null,"lines":5,"mate":4,"move":null,"nodes":2784,"restricted":false,"seldepth":9,"showcase":false},{"at":"2024-02-29T23:59:59+00:00","budget":1,"depth":5,"eval_cp":-31,"lines":5,"mate":null,"move":"a2a1n","nodes":2784,"restricted":true,"seldepth":9,"showcase":true}]"#;
    const PASS_PG: &str = r#"[{"at": "2026-09-16T11:19:43.898367+00:00", "mate": 5, "move": "a4b5", "depth": 78, "lines": 5, "nodes": 128001195, "budget": 128001195, "eval_cp": 9995, "seldepth": 10, "showcase": true, "restricted": false}]"#;

    #[test]
    fn every_layout_comes_back_exactly_and_smaller() {
        let sized = NEW.replace("hashfull 997", "hashfull 997 hash 1024MB");
        for (t, tag) in
            [(NEW, LINES), (sized.as_str(), LINES), (PG, LINES_PG), (PASS, PASSES), (PASS_PG, PASSES_PG), ("e2e4 e7e5 g7g8q", LINE)]
        {
            let p = pack(t.as_bytes()).unwrap_or_else(|| panic!("not packed: {t}"));
            assert_eq!(p[0], tag);
            assert_eq!(String::from_utf8(unpack(&p).unwrap()).unwrap(), t);
            assert!(p.len() * 2 < t.len() + 10, "{} of {}", p.len(), t.len());
        }
    }

    #[test]
    fn anything_else_is_left_alone() {
        let changed = [
            NEW.replace("\"mate\":null,\"move\"", "\"mate\": null,\"move\""),
            NEW.replace("\"move\":\"g4h5\"", "\"move\":\"g4h6\""),
            NEW.replace("\"a8a7\"]", "\"a8a6\"]"),
            NEW.replace("depth 28", "depth 028"),
            NEW.replace("nps", "wdl 1 2 3 nps"),
            NEW.replace("hashfull 997", "hashfull 997 hash 1024"),
            NEW.replace("\"prior_pass\":true", "\"prior_pass\":false"),
            NEW.replace("\"_budget\"", "\"_extra\":1,\"_budget\""),
            PASS.replace("+00:00", "+01:00"),
            PASS.replace("2024-02-29", "2023-02-29"),
            PASS.replace("51.547000", "51.547"),
        ];
        for t in changed.iter().map(String::as_str).chain([
            "",
            "[]",
            "[{}]",
            "[1]",
            "e2e4",
            "e2e4  e7e5",
            "e2e4 e7e9",
            "e2e4 e7e5 ",
            "bnr/8 w - - 0 1",
        ]) {
            if let Some(p) = pack(t.as_bytes()) {
                assert_eq!(unpack(&p).unwrap(), t.as_bytes(), "packed, so it must come back: {t}");
                assert_eq!(t, "e2e4", "should not have packed: {t}");
            }
        }
        assert_eq!(pack(&[0xff; 100]), None);
    }

    #[test]
    fn a_damaged_body_never_panics() {
        for tag in 0..=PASSES_PG {
            assert_eq!(unpack(&vec![tag; MAX_IN + 1]), None, "longer than any body `pack` writes");
        }
        for t in [NEW, PG, PASS, PASS_PG, "e2e4 e7e5 g7g8q"] {
            let p = pack(t.as_bytes()).unwrap();
            for cut in 0..p.len() {
                let _ = unpack(&p[..cut]);
            }
            for at in 0..p.len() {
                for v in 0..=255u8 {
                    let mut q = p.clone();
                    q[at] = v;
                    let _ = unpack(&q);
                }
            }
        }
    }

    #[test]
    fn dates_match_the_calendar() {
        for (y, m, d, n) in [(1970, 1, 1, 0), (2000, 3, 1, 11_017), (2024, 2, 29, 19_782), (2026, 12, 22, 20_809)] {
            assert_eq!(days(y, m, d), n);
            assert_eq!(date(n), (y, m, d));
        }
    }
}
