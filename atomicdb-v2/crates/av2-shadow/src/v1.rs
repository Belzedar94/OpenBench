//! The v1 side, read-only.
//!
//! - [`SshPsql`]: rows and edges by key, in one `READ ONLY`, `REPEATABLE
//!   READ` transaction per batch over one `ssh HOST psql` session (peer
//!   authentication as `postgres`, as the follower does: no database
//!   credentials on the tower), with `statement_timeout`.  Only primary-key
//!   lookups (`atomicdb_position.key = ANY`), the `(parent_id, move_uci)`
//!   index of `atomicdb_edge` (`parent_id = ANY`) and `max(id)` of the three
//!   followed tables: never a scan.
//! - [`PublicApi`]: the served answer (`/atomicdb/api/query`), at most two
//!   requests a second against production.
//! - [`Fixed`]: rows and answers held in memory (the golden fixture, tests).

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use av2_compat::http::{HttpTransport, Request, Transport, is_production};
use serde_json::Value;

use crate::compare::{Edges, typed};
use crate::obs::{Ids, Row};

/// What one read of v1 returned.
#[derive(Clone, Debug, Default)]
pub struct Batch {
    /// The largest ids of the followed tables in the same snapshot.
    pub ids: Option<Ids>,
    /// Rows by key (missing = v1 does not have the position).
    pub rows: HashMap<String, Row>,
    pub edges: HashMap<String, Edges>,
}

/// Rows and edges of v1 positions.
pub trait V1Rows {
    fn read(&mut self, keys: &[String]) -> Result<Batch, String>;
}

/// The served `api/query` answer of v1 for a FEN.
pub trait V1Bodies {
    fn query(&mut self, fen: &str) -> Result<Option<String>, String>;
}

/// The columns read (every modeled one; `priority` and `updated` are not
/// compared).
pub const COLUMNS: &[&str] = av2_shim::v1::MODELED;

/// Keys go into SQL text: only 64 lower-case hex characters are accepted.
pub fn is_key(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The most keys one statement names.
pub const BATCH_KEYS: usize = 500;

const MARK: &str = "__AV2_SHADOW__";

/// The SQL of one read: ids, rows, edges, each section closed by a marker.
pub fn read_sql(keys: &[String]) -> Result<String, String> {
    if keys.is_empty() || keys.len() > BATCH_KEYS {
        return Err(format!("{} keys in one read (1..={BATCH_KEYS})", keys.len()));
    }
    if let Some(bad) = keys.iter().find(|k| !is_key(k)) {
        return Err(format!("not a key: {bad:?}"));
    }
    let list = keys.iter().map(|k| format!("'{k}'")).collect::<Vec<_>>().join(",");
    let mark = format!("COPY (SELECT '{MARK}') TO STDOUT;\n");
    let mut s = String::new();
    s.push_str(
        "COPY (SELECT (SELECT id FROM atomicdb_edge ORDER BY id DESC LIMIT 1), \
         (SELECT id FROM atomicdb_ingestjob ORDER BY id DESC LIMIT 1), \
         (SELECT id FROM atomicdb_dbevent ORDER BY id DESC LIMIT 1), \
         floor(extract(epoch FROM now()))::bigint) TO STDOUT;\n",
    );
    s.push_str(&mark);
    s.push_str(&format!("COPY (SELECT key, {} FROM atomicdb_position WHERE key = ANY(ARRAY[{list}])) TO STDOUT;\n", COLUMNS.join(", ")));
    s.push_str(&mark);
    s.push_str(&format!(
        "COPY (SELECT parent_id, move_uci, child_id FROM atomicdb_edge WHERE parent_id = ANY(ARRAY[{list}])) TO STDOUT;\n"
    ));
    s.push_str(&mark);
    Ok(s)
}

/// One line of Postgres `COPY ... TO STDOUT` text: fields split on tabs,
/// `\N` = NULL, backslash escapes decoded.
pub fn copy_fields(line: &str) -> Vec<Option<String>> {
    line.split('\t')
        .map(|f| {
            if f == "\\N" {
                return None;
            }
            if !f.contains('\\') {
                return Some(f.to_string());
            }
            let b = f.as_bytes();
            let mut out: Vec<u8> = Vec::with_capacity(b.len());
            let mut i = 0;
            while i < b.len() {
                if b[i] != b'\\' || i + 1 == b.len() {
                    out.push(b[i]);
                    i += 1;
                    continue;
                }
                let c = b[i + 1];
                i += 2;
                match c {
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(11),
                    b'0'..=b'7' => {
                        let mut v = (c - b'0') as u32;
                        let mut n = 1;
                        while n < 3 && i < b.len() && (b'0'..=b'7').contains(&b[i]) {
                            v = v * 8 + (b[i] - b'0') as u32;
                            i += 1;
                            n += 1;
                        }
                        out.push(v as u8);
                    }
                    b'x' => {
                        let mut v = 0u32;
                        let mut n = 0;
                        while n < 2 && i < b.len() && b[i].is_ascii_hexdigit() {
                            v = v * 16 + (b[i] as char).to_digit(16).unwrap();
                            i += 1;
                            n += 1;
                        }
                        out.push(v as u8);
                    }
                    other => out.push(other),
                }
            }
            Some(String::from_utf8_lossy(&out).into_owned())
        })
        .collect()
}

/// Turn the three sections of a read into a [`Batch`].
pub fn parse_read(sections: &[String]) -> Result<Batch, String> {
    if sections.len() != 3 {
        return Err(format!("{} sections instead of 3", sections.len()));
    }
    let mut batch = Batch::default();
    if let Some(l) = sections[0].lines().next() {
        let f = copy_fields(l);
        let n = |i: usize| f.get(i).cloned().flatten().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        batch.ids = Some(Ids { edge: n(0), job: n(1), event: n(2), at_unix: n(3) });
    }
    for l in sections[1].lines() {
        let f = copy_fields(l);
        if f.len() != COLUMNS.len() + 1 {
            return Err(format!("position row with {} fields", f.len()));
        }
        let key = f[0].clone().ok_or("position row without key")?;
        let mut row = Row::new();
        row.insert("key".into(), Value::String(key.clone()));
        for (c, v) in COLUMNS.iter().zip(&f[1..]) {
            row.insert((*c).to_string(), typed(c, v.as_deref()));
        }
        batch.rows.insert(key, row);
    }
    for l in sections[2].lines() {
        let f = copy_fields(l);
        if let [Some(p), Some(m), Some(c)] = f.as_slice() {
            batch.edges.entry(p.clone()).or_default().insert(m.clone(), c.clone());
        }
    }
    Ok(batch)
}

/// One `ssh HOST psql` session, opened at the first read and kept for the
/// pass (one login per pass); reopened once after a failure.
pub struct SshPsql {
    pub host: String,
    pub ssh_key: String,
    pub timeout: Duration,
    session: Option<Session>,
    pub reads: u64,
}

struct Session {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    lines: mpsc::Receiver<String>,
    stderr: std::sync::Arc<std::sync::Mutex<String>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stdin.write_all(b"\\q\n");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl SshPsql {
    pub fn new(host: &str, ssh_key: &str, timeout: Duration) -> SshPsql {
        SshPsql { host: host.into(), ssh_key: ssh_key.into(), timeout, session: None, reads: 0 }
    }

    fn open(&self) -> Result<Session, String> {
        let remote = "sudo -u postgres psql -d atomicdb -X -q -v ON_ERROR_STOP=1 -f -";
        // `local`: on v1's own box (the on-box shadow), psql without ssh.
        let mut cmd = if self.host == "local" {
            let mut c = Command::new("sudo");
            c.args(["-u", "postgres", "psql", "-d", "atomicdb", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-f", "-"]);
            c
        } else {
            let mut c = Command::new("ssh");
            c.args([
                "-i",
                &self.ssh_key,
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=15",
                "-o",
                "ServerAliveInterval=15",
                &self.host,
                remote,
            ]);
            c
        };
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("ssh: {e}"))?;
        let mut stdin = child.stdin.take().ok_or("ssh: no stdin")?;
        let stdout = child.stdout.take().ok_or("ssh: no stdout")?;
        let mut errp = child.stderr.take().ok_or("ssh: no stderr")?;
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut r = std::io::BufReader::with_capacity(1 << 20, stdout);
            let mut l = String::new();
            loop {
                l.clear();
                match r.read_line(&mut l) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if tx.send(l.trim_end_matches(['\n', '\r']).to_string()).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        let stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let e2 = stderr.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 4096];
            while let Ok(n) = errp.read(&mut buf) {
                if n == 0 {
                    return;
                }
                let mut s = e2.lock().unwrap();
                s.push_str(&String::from_utf8_lossy(&buf[..n]));
                if s.len() > 8192 {
                    let cut = s.len() - 8192;
                    s.drain(..cut);
                }
            }
        });
        let init = "SET statement_timeout = '5s';\nSET lock_timeout = '1s';\n\
                    SET idle_in_transaction_session_timeout = '30s';\n\
                    SET default_transaction_read_only = on;\nSET application_name = 'av2-shadow';\n";
        stdin.write_all(init.as_bytes()).map_err(|e| format!("ssh stdin: {e}"))?;
        Ok(Session { child, stdin, lines, stderr })
    }

    fn run_once(&mut self, sql: &str) -> Result<Vec<String>, String> {
        if self.session.is_none() {
            self.session = Some(self.open()?);
        }
        let s = self.session.as_mut().unwrap();
        let want = sql.matches(MARK).count();
        let script = format!("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;\n{sql}COMMIT;\n");
        s.stdin.write_all(script.as_bytes()).and_then(|_| s.stdin.flush()).map_err(|e| format!("ssh stdin: {e}"))?;
        let deadline = Instant::now() + self.timeout;
        let mut parts = Vec::with_capacity(want);
        let mut cur = String::new();
        while parts.len() < want {
            match s.lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(l) if l == MARK => parts.push(std::mem::take(&mut cur)),
                Ok(l) => {
                    cur.push_str(&l);
                    cur.push('\n');
                }
                Err(e) => {
                    let err = s.stderr.lock().unwrap().trim().to_string();
                    return Err(format!("psql session lost ({e:?}): {err}"));
                }
            }
        }
        Ok(parts)
    }
}

impl V1Rows for SshPsql {
    fn read(&mut self, keys: &[String]) -> Result<Batch, String> {
        let sql = read_sql(keys)?;
        let r = self.run_once(&sql).or_else(|_| {
            self.session = None;
            self.run_once(&sql)
        });
        if r.is_err() {
            self.session = None;
        }
        self.reads += 1;
        parse_read(&r?)
    }
}

/// v1's public API.  Against production the rate is capped at two requests
/// a second whatever is asked.
pub struct PublicApi {
    transport: HttpTransport,
    pub requests: u64,
}

/// The most requests a second the shadow sends to production's API.
pub const PRODUCTION_RATE: f64 = 2.0;

/// The rate actually used against `base`: anything above two a second (or
/// unlimited) becomes two a second when `base` is production.
pub fn effective_rate(base: &str, rate: f64) -> f64 {
    if is_production(base) && (rate <= 0.0 || rate > PRODUCTION_RATE) { PRODUCTION_RATE } else { rate }
}

impl PublicApi {
    pub fn new(base: &str, rate: f64) -> PublicApi {
        PublicApi { transport: HttpTransport::new(base, effective_rate(base, rate), Duration::from_secs(30)), requests: 0 }
    }
}

impl V1Bodies for PublicApi {
    fn query(&mut self, fen: &str) -> Result<Option<String>, String> {
        let mut req = Request::get("/atomicdb/api/query");
        req.query = vec![("fen".into(), fen.into())];
        req.headers = vec![("User-Agent".into(), "atomicdb-v2-shadow/1 (read-only, <=2 req/s)".into())];
        self.requests += 1;
        let r = self.transport.send(&req)?;
        match r.status {
            200 | 404 => Ok(Some(r.text())),
            429 | 503 => Err(format!("api/query answered {}", r.status)),
            other => Ok(Some(format!("{{\"__status\": {other}}}"))),
        }
    }
}

/// Rows and answers in memory.
#[derive(Clone, Debug, Default)]
pub struct Fixed {
    pub ids: Option<Ids>,
    pub rows: HashMap<String, Row>,
    pub edges: HashMap<String, Edges>,
    /// Answers by canonical FEN.
    pub bodies: HashMap<String, String>,
}

impl V1Rows for Fixed {
    fn read(&mut self, keys: &[String]) -> Result<Batch, String> {
        let mut b = Batch { ids: self.ids.clone(), ..Batch::default() };
        for k in keys {
            if let Some(r) = self.rows.get(k) {
                b.rows.insert(k.clone(), r.clone());
            }
            if let Some(e) = self.edges.get(k) {
                b.edges.insert(k.clone(), e.clone());
            }
        }
        Ok(b)
    }
}

impl V1Bodies for Fixed {
    fn query(&mut self, fen: &str) -> Result<Option<String>, String> {
        Ok(self.bodies.get(fen).cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }

    #[test]
    fn sql_names_keys_only_by_primary_key() {
        let sql = read_sql(&[key('a'), key('0')]).unwrap();
        assert!(sql.contains("WHERE key = ANY(ARRAY['aaaa"));
        assert!(sql.contains("WHERE parent_id = ANY(ARRAY["));
        assert_eq!(sql.matches(MARK).count(), 3);
        for word in ["UPDATE", "INSERT", "DELETE", "LIKE", "fen ="] {
            assert!(!sql.contains(word), "{word}");
        }
        assert!(read_sql(&["x'; DROP TABLE y; --".into()]).is_err());
        assert!(read_sql(&[key('A')]).is_err(), "upper-case is not how v1 writes keys");
        assert!(read_sql(&[]).is_err());
        assert!(read_sql(&vec![key('b'); BATCH_KEYS + 1]).is_err());
    }

    #[test]
    fn copy_text_decoding() {
        assert_eq!(copy_fields("a\t\\N\tb\\tc"), vec![Some("a".into()), None, Some("b\tc".into())]);
        assert_eq!(copy_fields("x\\\\y\\nz"), vec![Some("x\\y\nz".into())]);
        assert_eq!(copy_fields("\\101\\x42"), vec![Some("AB".into())]);
        assert_eq!(copy_fields("{\"a\": \"\\\\u00e9\"}"), vec![Some("{\"a\": \"\\u00e9\"}".into())]);
    }

    #[test]
    fn parses_a_read() {
        let mut fields = vec![key('a')];
        for c in COLUMNS {
            fields.push(match *c {
                "fen" => "8/8/8/8/8/8/8/K6k w - -".into(),
                "status" => "WHITE_WIN".into(),
                "eval_cp" => "-12".into(),
                "expanded" | "reachable" => "t".into(),
                "analysis_passes" => "[]".into(),
                "time_invested" => "1.5".into(),
                "backed_plies" | "backed_nodes" | "depth_invested" | "nodes_invested" | "visits" => "0".into(),
                _ => "\\N".into(),
            });
        }
        let sections = vec!["5\t6\t7\t1700\n".to_string(), fields.join("\t") + "\n", format!("{}\te2e4\t{}\n", key('a'), key('b'))];
        let b = parse_read(&sections).unwrap();
        assert_eq!(b.ids, Some(Ids { edge: 5, job: 6, event: 7, at_unix: 1700 }));
        let r = &b.rows[&key('a')];
        assert_eq!(r["eval_cp"], Value::from(-12));
        assert_eq!(r["expanded"], Value::Bool(true));
        assert_eq!(r["closure"], Value::Null);
        assert_eq!(b.edges[&key('a')]["e2e4"], key('b'));
        assert!(parse_read(&sections[..2]).is_err());
    }

    #[test]
    fn production_rate_is_capped() {
        assert_eq!(effective_rate("https://belzedar.duckdns.org", 50.0), PRODUCTION_RATE);
        assert_eq!(effective_rate("https://belzedar.duckdns.org/", 0.0), PRODUCTION_RATE);
        assert_eq!(effective_rate("https://belzedar.duckdns.org", 1.0), 1.0);
        assert_eq!(effective_rate("http://127.0.0.1:8000", 0.0), 0.0);
    }
}
