//! A minimal HTTP/1.1 endpoint (std only) for the service's own listener:
//! `/metrics`, `/healthz`, `/status`, `/explain` and the loopback-only
//! `/admin/*` routes (docs/ops.md).  The public site and API are another
//! crate's (`av2-web`); this one answers a scraper and the operator.
//!
//! Each connection is served on its own short-lived thread (at most
//! `MAX_CONNS` at a time), so a slow `explain?history=1` never delays a
//! scrape.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Connections served at once; more are answered 503 at once.
pub const MAX_CONNS: usize = 16;

/// One request: method, path without the query, query string (may be empty),
/// and whether the peer is on the loopback interface.
#[derive(Clone, Debug)]
pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: &'a str,
    pub loopback: bool,
}

/// `request -> (status, content type, body)`.
pub type Handler = Arc<dyn Fn(&Request<'_>) -> (u16, &'static str, String) + Send + Sync>;

/// Serve `handler` on `addr` from a background thread; returns the bound address.
pub fn serve(addr: &str, handler: Handler) -> std::io::Result<(SocketAddr, JoinHandle<()>)> {
    let l = TcpListener::bind(addr)?;
    let local = l.local_addr()?;
    let busy = Arc::new(AtomicUsize::new(0));
    let h = std::thread::Builder::new().name("av2-metrics".into()).spawn(move || {
        for s in l.incoming().flatten() {
            if busy.fetch_add(1, Ordering::AcqRel) >= MAX_CONNS {
                busy.fetch_sub(1, Ordering::AcqRel);
                let mut s = s;
                let _ = respond(&mut s, 503, "text/plain", "busy\n");
                continue;
            }
            let (h2, b2) = (handler.clone(), busy.clone());
            let spawned = std::thread::Builder::new().name("av2-http".into()).spawn(move || {
                let _ = handle(s, &h2);
                b2.fetch_sub(1, Ordering::AcqRel);
            });
            if spawned.is_err() {
                // The closure (and its decrement) was dropped with the error.
                busy.fetch_sub(1, Ordering::AcqRel);
            }
        }
    })?;
    Ok((local, h))
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn respond(s: &mut TcpStream, code: u16, ctype: &str, body: &str) -> std::io::Result<()> {
    write!(s, "HTTP/1.1 {code} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reason(code), body.len())?;
    s.write_all(body.as_bytes())?;
    s.flush()
}

fn handle(mut s: TcpStream, handler: &Handler) -> std::io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let loopback = s.peer_addr().map(|a| a.ip().is_loopback()).unwrap_or(false);
    let mut buf = [0u8; 8192];
    let mut n = 0;
    while n < buf.len() {
        let k = s.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut first = req.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or("/"));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (code, ctype, body) = if method == "GET" || method == "POST" {
        handler(&Request { method, path, query, loopback })
    } else {
        (405, "text/plain", "GET or POST only\n".into())
    };
    respond(&mut s, code, ctype, &body)
}

/// GET `path` from `addr` (for tests and the bench mode).
pub fn get(addr: SocketAddr, path: &str) -> std::io::Result<String> {
    call(addr, "GET", path).map(|(_, b)| b)
}

/// `method path` against `addr`: `(status, body)`.
pub fn call(addr: SocketAddr, method: &str, path: &str) -> std::io::Result<(u16, String)> {
    let mut s = TcpStream::connect(addr)?;
    write!(s, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    let code = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    Ok((code, out.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default()))
}
