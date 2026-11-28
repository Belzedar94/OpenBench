//! A minimal HTTP server over the api-golden fixture, for `av2-compat
//! replay` in snapshot mode: the fixture is copied into a real av2-store and
//! the three read endpoints are answered by `av2_view::api::get` with v1's
//! headers (`docs/api-contract.md` 3).  Not the production HTTP layer (that
//! is av2-server's): one thread, `Connection: close`.
//!
//! ```text
//! cargo run --release -p av2-view --example golden_server -- \
//!     --addr 127.0.0.1:8977 --golden-out <dir>/view-golden.jsonl
//! av2-compat replay --base-url http://127.0.0.1:8977 \
//!     --golden <dir>/view-golden.jsonl --mode snapshot --strict-order --bytes
//! ```
//!
//! `--golden-out` writes the records the fixture covers (plain `api/query`
//! on the consistent positions, walks that stay inside the fixture,
//! refusals); `--max-requests N` exits after N requests and prints the
//! handler latency.

#[path = "../tests/common/mod.rs"]
mod common;

use common::{Source, class_of, load_fixture, records, to_store};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Instant;

fn arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                Ok(v) => {
                    out.push(v);
                    i += 2;
                }
                Err(_) => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn status_text(s: u16) -> &'static str {
    match s {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Unknown",
    }
}

fn main() {
    let addr = arg("--addr").unwrap_or_else(|| "127.0.0.1:8977".into());
    let max: usize = arg("--max-requests").and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
    let fx = load_fixture();
    let dir = std::env::temp_dir().join(format!("av2-view-golden-server-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (store, searched) = to_store(&fx, &dir);
    let reader = store.reader();
    if let Some(out) = arg("--golden-out") {
        let all = records();
        let mut lines = Vec::new();
        reader.read(|v| {
            for r in &all {
                if let Some((class, _)) = class_of(v, &fx.positions, r)
                    && (class.contains("plain") || class.contains("inside the fixture") || class.contains("refusals"))
                {
                    lines.push(r.raw.to_string());
                }
            }
        });
        std::fs::write(&out, lines.join("\n") + "\n").unwrap();
        eprintln!("wrote {} records to {out}", lines.len());
    }
    let listener = TcpListener::bind(&addr).unwrap();
    eprintln!("serving the api-golden fixture from an av2-store on http://{addr}");
    let mut times: Vec<f64> = Vec::new();
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let mut first = String::new();
        let mut rd = BufReader::new(stream.try_clone().unwrap());
        if rd.read_line(&mut first).is_err() {
            continue;
        }
        loop {
            let mut h = String::new();
            if rd.read_line(&mut h).is_err() || h.trim().is_empty() {
                break;
            }
        }
        let target = first.split_whitespace().nth(1).unwrap_or("/").to_string();
        let (path, qs) = target.split_once('?').unwrap_or((&target, ""));
        let query: Vec<(String, String)> = qs
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (decode(k), decode(v))
            })
            .collect();
        let t = Instant::now();
        let answer = reader.read(|v| {
            let src = Source { g: v, searched: &searched };
            av2_view::api::get(&src, path, &query)
        });
        times.push(t.elapsed().as_secs_f64() * 1e6);
        let (status, body) = match answer {
            Some(a) => (a.status, a.body),
            None => (404, "{\"error\": \"not found\"}".to_string()),
        };
        let head = format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nX-Frame-Options: DENY\r\n\
             Cross-Origin-Opener-Policy: same-origin\r\nReferrer-Policy: same-origin\r\n\
             X-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status_text(status),
            body.len()
        );
        let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(body.as_bytes()));
        if times.len() >= max {
            break;
        }
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if !times.is_empty() {
        let q = |p: f64| times[((times.len() - 1) as f64 * p).round() as usize];
        eprintln!(
            "{} requests, handler time (us): p50 {:.0}, p90 {:.0}, p99 {:.0}, max {:.0}",
            times.len(),
            q(0.5),
            q(0.9),
            q(0.99),
            q(1.0)
        );
    }
    drop(reader);
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
