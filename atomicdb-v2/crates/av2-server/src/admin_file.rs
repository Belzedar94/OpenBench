//! Operator doors that read a list from a file (loopback only): their query,
//! and `POST /admin/absorb-covered`.

use crate::pipeline::{PipelineInput, PipelineOutput};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// `file=NAME[&dry=1][&chunk=N][&pause_ms=N]`: a file in `<store>/../ladder-backfill/`.
#[derive(Clone, Debug, PartialEq)]
pub struct AdminQuery {
    pub file: String,
    pub dry: bool,
    /// Positions per writer input.
    pub chunk: usize,
    /// Sleep between writer inputs (throttle).
    pub pause_ms: u64,
}

pub fn parse_query(q: &str) -> Result<AdminQuery, String> {
    let (mut file, mut dry, mut chunk, mut pause_ms) = (None, false, 2_000usize, 20u64);
    for kv in q.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "file" => file = Some(v.to_string()),
            "dry" => dry = matches!(v, "1" | "true"),
            "chunk" => chunk = v.parse::<usize>().map_err(|_| format!("chunk {v:?}"))?.clamp(1, 20_000),
            "pause_ms" => pause_ms = v.parse::<u64>().map_err(|_| format!("pause_ms {v:?}"))?.min(10_000),
            _ => return Err(format!("unknown parameter {k:?}")),
        }
    }
    let file = file.ok_or("file= is required")?;
    if file.is_empty() || file.contains('/') || file.contains('\\') || file.starts_with('.') {
        return Err("file must be a plain name inside the ladder-backfill directory".into());
    }
    Ok(AdminQuery { file, dry, chunk, pause_ms })
}

/// `POST /admin/absorb-covered?file=NAME[&chunk=N]`: task ids, one per line
/// (first tab-separated column), absorbed when still PENDING (USER/AUTO/FILL) and
/// covered by a search of their position (`av2_queue::Input::AbsorbCovered`).
pub fn admin_absorb(
    svc: &crate::Service<PipelineInput, PipelineOutput>,
    dir: &Path,
    query: &str,
    now: crate::pipeline::Ms,
) -> Result<Value, (u16, String)> {
    let q = parse_query(query).map_err(|e| (400, e))?;
    if q.dry {
        return Err((400, "absorb-covered has no dry run: list the candidates first".into()));
    }
    let path: PathBuf = dir.join(&q.file);
    let text = std::fs::read_to_string(&path).map_err(|e| (404, format!("{}: {e}", path.display())))?;
    let ids = parse_ids(&text).map_err(|e| (400, e))?;
    let mut absorbed = 0usize;
    for chunk in ids.chunks(q.chunk.min(500)) {
        let input = PipelineInput::Queue(Box::new(av2_queue::Input::AbsorbCovered { now, tasks: chunk.to_vec() }));
        match svc.submit_wait(input) {
            Ok(ack) => match ack.output {
                PipelineOutput::Queue(av2_queue::Output::Absorbed { count }) => absorbed += count,
                _ => return Err((500, "unexpected writer output".into())),
            },
            Err(e) => return Err((500, format!("writer refused the batch: {e}"))),
        }
    }
    Ok(json!({"file": q.file, "listed": ids.len(), "absorbed": absorbed}))
}

pub fn parse_ids(text: &str) -> Result<Vec<u64>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f = l.split('\t').next().unwrap_or("").trim();
            f.parse::<u64>().map_err(|_| format!("task id {f:?}"))
        })
        .collect()
}
