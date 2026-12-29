//! Tablebase preparers (TB-2.1, TB-2.2, TB-2.3, TB-3.1).  The writer half
//! (TB-2.4, the closure write and its climb) belongs to the landing.

use crate::{Event, line};
use av2_chess::{self as chess, mate::Steps};
use av2_model::{Key, Status};
use av2_rules::conv::MATE_BAND;
use av2_tb::Tablebases;
use serde_json::{Map, Value, json};

/// The server's tables and how far they reach (TB-2.1:
/// `ATOMICDB_TB_SERVER_MAX_MEN`, 6 on production since the six-man WDL
/// tables; v1's settings default is 5) and who is believed beyond them
/// (`ATOMICDB_TB_TRUSTED`, default `belzedar`; staff always are).
pub struct ServerTables {
    pub tables: Box<dyn WdlProbe>,
    pub server_max_men: usize,
    /// Where the DTZ of a closure, and so its clock margin, comes from.
    /// `Some(men)` (the default, [`SERVER_DTZ_MEN`]): the server's own DTZ
    /// tables up to `men` men, and no margin beyond them or when the probe
    /// fails, whatever the worker sent.  `None`: v1, the worker's DTZ as sent
    /// (`AV2_SERVER_DTZ=0`).  Finding 2 of the 20-Dec second opinion,
    /// approved by jean on 21 Dec.
    pub server_dtz_men: Option<usize>,
    /// TB-3.1 at the tables' entry: a line refused for no clock margin at
    /// its end is checked again where it first enters the tables, a capture
    /// away from the position before (only captures lower the men), and
    /// stands when the tables agree there (`AV2_TB_LINE_ENTRY=1`; off by
    /// default until jean decides, 21-Dec-2026).  Off, the event still says
    /// what the check would have found.
    pub tb_line_entry: bool,
    /// The mate lengths of the endings of up to 5 men (`av2_tb::varibases`;
    /// jean, 27-Dec-2026; `AV2_LENGTHS_DIR`), written with a TB closure.
    /// `None`: it has no length.
    pub lengths: Option<std::sync::Arc<av2_tb::varibases::Lengths>>,
    /// Our own tables of endings with 7 to 10 men (`av2_tb::sure`; Max's idea,
    /// 29-Dec-2026; `AV2_OWN_TABLES_DIR`): which positions White wins for
    /// sure.  `None`: only Syzygy closes a position.
    pub own: Option<std::sync::Arc<av2_tb::sure::SureSet>>,
}

/// The most men of our own tables.
pub const OWN_MEN: usize = 10;

/// How far the server's DTZ tables reach on production
/// (`atomic-syzygy-345`: WDL and DTZ up to five men; the six-man set is WDL
/// only).
pub const SERVER_DTZ_MEN: usize = 5;

/// What answers a probe (`tb.probe_wdl(fen, max_pieces)`): the real tables,
/// or a stand-in in tests (v1's tests patch `tb.probe_wdl`).  A stand-in
/// that knows no DTZ answers `None` there, like a WDL-only table.
pub trait WdlProbe: Send + Sync {
    fn probe_wdl(&self, fen: &str, max_pieces: usize) -> Option<i32>;
    /// The longest DTZ the tables allow (`Tablebases::probe_dtz_bound`).
    fn probe_dtz(&self, _fen: &str, _max_pieces: usize) -> Option<i32> {
        None
    }
}

impl WdlProbe for Tablebases {
    fn probe_wdl(&self, fen: &str, max_pieces: usize) -> Option<i32> {
        Tablebases::probe_wdl(self, fen, max_pieces)
    }
    fn probe_dtz(&self, fen: &str, max_pieces: usize) -> Option<i32> {
        Tablebases::probe_dtz_bound(self, fen, max_pieces)
    }
}

impl<F: Fn(&str, usize) -> Option<i32> + Send + Sync> WdlProbe for F {
    fn probe_wdl(&self, fen: &str, max_pieces: usize) -> Option<i32> {
        self(fen, max_pieces)
    }
}

impl ServerTables {
    pub fn new(tables: impl WdlProbe + 'static, server_max_men: usize) -> ServerTables {
        ServerTables {
            tables: Box::new(tables),
            server_max_men,
            server_dtz_men: Some(SERVER_DTZ_MEN),
            tb_line_entry: false,
            lengths: None,
            own: None,
        }
    }

    /// v1's rule: the clock margin comes from the worker's DTZ as sent.
    pub fn with_worker_dtz(mut self) -> ServerTables {
        self.server_dtz_men = None;
        self
    }

    /// [`ServerTables::tb_line_entry`].
    pub fn with_tb_line_entry(mut self, on: bool) -> ServerTables {
        self.tb_line_entry = on;
        self
    }

    /// [`ServerTables::lengths`].
    pub fn with_lengths(mut self, lengths: Option<std::sync::Arc<av2_tb::varibases::Lengths>>) -> ServerTables {
        self.lengths = lengths;
        self
    }

    /// [`ServerTables::own`].
    pub fn with_own(mut self, own: Option<std::sync::Arc<av2_tb::sure::SureSet>>) -> ServerTables {
        self.own = own;
        self
    }

    /// White's win of our own tables, as a WDL: beyond Syzygy's men, without
    /// castling or en passant, the clock at zero as there.
    fn own_wdl(&self, fen: &str) -> Option<i32> {
        let own = self.own.as_ref()?;
        if chess::piece_count(fen) <= self.server_max_men || !chess::tb_applicable(fen, OWN_MEN) || !own.white_wins(fen) {
            return None;
        }
        Some(if fen.split_whitespace().nth(1) == Some("w") { 2 } else { -2 })
    }

    /// The server's tables can answer for this position.
    pub fn covers(&self, fen: &str) -> bool {
        chess::tb_applicable(fen, self.server_max_men) || self.own_wdl(fen).is_some()
    }

    /// The plies to mate of a position the tables decide (`wdl` ±2), if the
    /// lengths hold it and agree on who wins.
    pub fn mate(&self, fen: &str, wdl: i64) -> Option<u16> {
        let n = self.lengths.as_ref()?.mate(fen)?;
        (wdl == if n % 2 == 1 { 2 } else { -2 }).then_some(n)
    }

    /// The DTZ the server stands behind for a decided `wdl` (±2): its own
    /// tables' bound, when `fen` is within `men` and the sign agrees with the
    /// WDL; otherwise `None`, which is no clock margin.
    fn server_dtz(&self, fen: &str, wdl: i64, men: usize) -> Option<i64> {
        if chess::piece_count(fen) > men {
            return None;
        }
        let d = i64::from(self.tables.probe_dtz(fen, men)?);
        (d.signum() == wdl.signum()).then_some(d)
    }
}

/// `prepare_tb_closure`'s answer: what TB-2.4 writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedTb {
    pub key: Key,
    pub fen: String,
    pub wdl: i32,
    pub dtz: Option<i64>,
    /// `dtz` comes from the server's own tables (it is `None`, no margin,
    /// when they could not give one); false: the worker's DTZ as sent.
    pub dtz_verified: bool,
    /// The plies to mate ([`ServerTables::mate`]).
    pub mate: Option<u16>,
    /// Our own tables say so ([`ServerTables::own`]), not Syzygy.
    pub own: bool,
}

/// Who delivered a worker WDL (`user` in v1): its name and whether it may be
/// believed beyond the server's tables (`is_staff` or listed in
/// `ATOMICDB_TB_TRUSTED`).  `None`: no user (a server-side closure).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submitter {
    pub username: String,
    pub trusted_beyond_tables: bool,
}

/// Python's `int(x)` for a JSON value, `None` where it raises.
fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(*b as i64),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn tb_rejected(key: &Key, reason: &str, extra: Value, events: &mut Vec<Event>) {
    let mut payload = Map::new();
    payload.insert("key".into(), json!(key.to_hex()));
    payload.insert("reason".into(), json!(reason));
    if let Value::Object(m) = extra {
        payload.extend(m);
    }
    events.push(Event { kind: "TB_REJECTED", payload });
}

impl ServerTables {
    /// `server_tables_wdl` (TB-2.3): the WDL of the server's own tables, or
    /// `None` beyond `server_max_men`, with castling or en passant, or when
    /// the probe fails.  With 7 to 10 men: a win of our own tables.
    pub fn server_tables_wdl(&self, fen: &str) -> Option<i32> {
        if !chess::tb_applicable(fen, self.server_max_men) {
            return self.own_wdl(fen);
        }
        self.tables.probe_wdl(fen, self.server_max_men)
    }

    /// `prepare_tb_closure` (TB-2.2) for a position given by its stored
    /// canonical FEN and whether it is still open.  `None` (silently) when the
    /// position is closed or not TB-shaped (6 men); `None` with a
    /// `TB_REJECTED` event for an invalid WDL, a server probe that fails or
    /// disagrees, or an untrusted six-man claim beyond the server's tables.
    pub fn prepare_tb_closure(
        &self,
        fen: &str,
        open: bool,
        wdl: &Value,
        submitter: Option<&Submitter>,
        dtz: Option<&Value>,
        events: &mut Vec<Event>,
    ) -> Option<PreparedTb> {
        if !open {
            return None;
        }
        let own = self.own_wdl(fen);
        if own.is_none() && !chess::tb_applicable(fen, 6) {
            return None;
        }
        let key = Key::of_canonical_fen(fen);
        let wdl = py_int(wdl).unwrap_or(99);
        if !(-2..=2).contains(&wdl) {
            tb_rejected(&key, "invalid-wdl", json!({"worker_wdl": wdl}), events);
            return None;
        }
        let men = chess::piece_count(fen);
        if men <= self.server_max_men || own.is_some() {
            let server = own.or_else(|| self.tables.probe_wdl(fen, self.server_max_men));
            match server {
                None => {
                    tb_rejected(&key, "server-probe-unavailable", json!({"worker_wdl": wdl, "server_wdl": null}), events);
                    return None;
                }
                Some(s) if i64::from(s) != wdl => {
                    tb_rejected(&key, "wdl-mismatch", json!({"worker_wdl": wdl, "server_wdl": s}), events);
                    return None;
                }
                _ => {}
            }
        } else if !submitter.is_some_and(|s| s.trusted_beyond_tables) {
            let username = submitter.map(|s| s.username.clone()).unwrap_or_default();
            tb_rejected(&key, "untrusted-six-piece", json!({"worker_wdl": wdl, "username": username}), events);
            return None;
        }
        let worker_dtz = dtz.filter(|d| !d.is_null()).and_then(py_int);
        let (dtz, dtz_verified) = match self.server_dtz_men {
            // A draw has no margin to measure.
            Some(_) if wdl.abs() != 2 => (None, true),
            Some(men) => (self.server_dtz(fen, wdl, men), true),
            None => (worker_dtz, false),
        };
        Some(PreparedTb { key, fen: fen.to_string(), wdl: wdl as i32, dtz, dtz_verified, mate: self.mate(fen, wdl), own: own.is_some() })
    }

    /// `prepare_server_tb_closure` (TB-2.3).
    pub fn prepare_server_tb_closure(&self, fen: &str, open: bool, events: &mut Vec<Event>) -> Option<PreparedTb> {
        let wdl = self.server_tables_wdl(fen)?;
        self.prepare_tb_closure(fen, open, &json!(wdl), None, None, events)
    }

    /// `prepare_tb_line` (TB-3.1): a line of a search of `parent_fen` whose
    /// score claims a decided result without a mate distance and whose end
    /// the server's tables score the same way.  Returns `(winner_white,
    /// pv[1:], clock_slack)`; `None`, with a `TB_LINE_REJECTED` event when the
    /// tables contradict the claim or the line has no fifty-move margin.
    pub fn prepare_tb_line(
        &self,
        parent_fen: &str,
        ln: &Value,
        legal: &[String],
        steps: &mut Steps,
        events: &mut Vec<Event>,
    ) -> Option<(bool, Vec<String>, u8)> {
        let mv = line::mv(ln);
        let pv = line::pv(ln);
        let ev = line::eval_cp_int(ln);
        let (Some(ev), Some(pv)) = (ev, pv) else { return None };
        if line::has_mate(ln) || ev.abs() < i64::from(MATE_BAND) || pv.len() < 2 || Some(pv[0].as_str()) != mv {
            return None;
        }
        let mv = mv?;
        if !legal.iter().any(|m| m == mv) {
            return None;
        }
        let pv_refs: Vec<&str> = pv.iter().map(String::as_str).collect();
        let fens = chess::mate::walk_pv(parent_fen, &pv_refs, steps).ok()??;
        let end = fens.last()?;
        if chess::terminal_status(end).ok()?.is_some() || !chess::tb_applicable(end, self.server_max_men) {
            return None;
        }
        let wdl = self.server_tables_wdl(end)?;
        let winner_white = ev > 0;
        let claimed = if winner_white { Status::WhiteWin } else { Status::BlackWin };
        let actual = chess::wdl_to_status(wdl, end.split_whitespace().nth(1) == Some("w"));
        let parent_key = chess::key_of(parent_fen).to_hex();
        if actual != claimed {
            let mut p = Map::new();
            p.insert("reason".into(), json!("wdl-contradicts-claim"));
            p.insert("key".into(), json!(parent_key));
            p.insert("move".into(), json!(mv));
            p.insert("claimed".into(), json!(claimed.v1()));
            p.insert("server_wdl".into(), json!(wdl));
            events.push(Event { kind: "TB_LINE_REJECTED", payload: p });
            return None;
        }
        // The slack walk starts at the end (slack 0: a bare WDL) and covers
        // the plies after the first: fens[1:], pv[1:].
        let zeroing: Vec<bool> = (1..pv.len()).map(|i| chess::is_zeroing(&fens[i], &pv[i]).unwrap_or(false)).collect();
        match av2_rules::exact::line_clock_slack(&zeroing, Some(0)) {
            Some(slack) => Some((winner_white, pv[1..].to_vec(), slack)),
            None => {
                let entry = self.tb_line_entry_check(&fens, &zeroing, claimed);
                if self.tb_line_entry
                    && let Some(TbEntry { ply, slack: Some(slack), .. }) = entry
                {
                    return Some((winner_white, pv[1..ply].to_vec(), slack));
                }
                let mut p = Map::new();
                p.insert("reason".into(), json!("fifty-move-margin"));
                p.insert("key".into(), json!(parent_key));
                p.insert("move".into(), json!(mv));
                p.insert("plies".into(), json!(pv.len()));
                if let Some(e) = entry {
                    p.insert("entry_ply".into(), json!(e.ply));
                    p.insert("entry_wdl".into(), json!(e.wdl));
                    p.insert("entry_would_stand".into(), json!(e.slack.is_some()));
                }
                events.push(Event { kind: "TB_LINE_REJECTED", payload: p });
                None
            }
        }
    }

    /// The line's first position within the tables (`fens[ply]`, past the
    /// child: `ply >= 2`, so the walk has a move), what they say there and,
    /// when it is `claimed`, the line's clock margin up to it.  `None`: the
    /// line enters the tables at the child, or the probe failed.
    fn tb_line_entry_check(&self, fens: &[String], zeroing: &[bool], claimed: Status) -> Option<TbEntry> {
        let ply = (1..fens.len()).find(|&i| chess::tb_applicable(&fens[i], self.server_max_men))?;
        if ply < 2 {
            return None;
        }
        let wdl = self.server_tables_wdl(&fens[ply])?;
        let actual = chess::wdl_to_status(wdl, fens[ply].split_whitespace().nth(1) == Some("w"));
        // `zeroing[i - 1]` is ply `i`'s; the walk covers plies 1..ply.
        let slack = if actual == claimed { av2_rules::exact::line_clock_slack(&zeroing[..ply - 1], Some(0)) } else { None };
        Some(TbEntry { ply, wdl, slack })
    }
}

/// [`ServerTables::tb_line_entry_check`]'s answer.
#[derive(Clone, Copy, Debug)]
struct TbEntry {
    ply: usize,
    wdl: i32,
    slack: Option<u8>,
}
