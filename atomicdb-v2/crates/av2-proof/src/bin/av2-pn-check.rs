//! av2-pn-check: how many proof numbers the loop rule gets wrong on a real
//! tree (celierra's 2^20 numbers).  Read-only, beside the live writer.
//!
//! ```text
//! av2-pn-check --db DIR [--exact-only] [--keys K1,K2] [--json OUT]
//! ```
//!
//! Computes the exact numbers (`av2_proof::exact`) and today's table from
//! scratch (`av2_proof::rebuild`) over the tree below the start position,
//! and compares them row by row.

use av2_model::{BlobRef, Claim, Core, Edge, Ext, Fingerprint, GraphRead, Key, PosId, Status};
use av2_proof::campaign::Campaign;
use av2_proof::exact::exact_numbers;
use av2_proof::gate::GateConfig;
use av2_proof::rebuild::{Scope, rebuild};
use av2_proof::{PROOF_INFINITY, PROOF_MAX_LEAF};
use av2_store::mapped::Maps;
use av2_store::view::View;
#[path = "cli/mod.rs"]
mod cli;
use cli::{Args, die, emit};
use serde_json::json;
use std::time::Instant;

/// The positions that existed at the start, whatever the writer adds.
struct Upto<'a>(View<'a>, u64);

impl GraphRead for Upto<'_> {
    fn len(&self) -> u64 {
        self.1
    }
    fn core(&self, id: PosId) -> Core {
        self.0.core(id)
    }
    fn ext(&self, id: PosId) -> Option<Ext> {
        self.0.ext(id)
    }
    fn children(&self, id: PosId, out: &mut Vec<Edge>) {
        let at = out.len();
        self.0.children(id, out);
        let mut i = at;
        while i < out.len() {
            if out[i].child.0 < self.1 { i += 1 } else { out.remove(i); }
        }
    }
    fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
        self.0.parents(id, out);
        out.retain(|p| p.0 < self.1);
    }
    fn lookup(&self, fp: &Fingerprint) -> Option<PosId> {
        self.0.lookup(fp).filter(|p| p.0 < self.1)
    }
    fn fen(&self, id: PosId) -> Option<String> {
        self.0.fen(id)
    }
    fn blob(&self, r: BlobRef) -> Option<Vec<u8>> {
        self.0.blob(r)
    }
    fn claims_on_edges(&self) -> bool {
        self.0.claims_on_edges()
    }
    fn claims(&self, parent: PosId, out: &mut Vec<Claim>) {
        self.0.claims(parent, out)
    }
}

/// How far `have` is from `want`: 0 the same, 1 up to 2 times, 2 up to 10
/// times, 3 more, 4 one of them at 2^20 or above and the other below.
fn off(have: u64, want: u64) -> usize {
    let big = |x: u64| x >= PROOF_MAX_LEAF;
    if have == want || (have.min(want) >= PROOF_MAX_LEAF && (have >= PROOF_INFINITY) == (want >= PROOF_INFINITY)) {
        return 0;
    }
    if big(have) != big(want) {
        return 4;
    }
    let (a, b) = (have.max(want), have.min(want).max(1));
    if a <= 2 * b { 1 } else if a <= 10 * b { 2 } else { 3 }
}

fn main() {
    let a = Args::parse();
    let out = a.get("json").map(std::path::PathBuf::from);
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let n = v.len();
    let g = Upto(v, n);
    let start = Key::of_canonical_fen("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1").fingerprint();
    let root = a.get("root").map(|h| Fingerprint::from_hex(h).unwrap_or_else(|e| die(&e.to_string()))).unwrap_or(start);
    let root = g.lookup(&root).or_else(|| g.lookup(&Fingerprint::from_hex("b1791d7fc9ae3d38966568c2").unwrap())).unwrap_or_else(|| die("no root"));
    let campaign = Campaign::default_for(1, root);
    let gate = GateConfig { enabled: false };
    let t = Instant::now();
    let x = exact_numbers(&g, &campaign, gate, Scope::Below(root));
    let at = |id: PosId| x.rows.binary_search(&id).ok().map(|i| (x.pn[i], x.dn[i]));
    emit(&out, &json!({"stage": "exact", "secs": t.elapsed().as_secs_f64(), "positions": n, "rows": x.rows.len(), "every_route_loops": x.loops_only, "root": at(root)}).to_string());
    let asked: Vec<PosId> = a.get("keys").unwrap_or("").split(',').filter(|k| !k.is_empty())
        .filter_map(|k| Key::from_hex(k).ok()).filter_map(|k| g.lookup(&k.fingerprint())).collect();
    for &id in &asked {
        emit(&out, &json!({"asked": g.fen(id), "exact": at(id)}).to_string());
    }
    if a.flag("exact-only") {
        return;
    }
    let t = Instant::now();
    let (table, rep) = rebuild(&g, &campaign, gate, Scope::Below(root), 0);
    emit(&out, &json!({"stage": "today", "secs": t.elapsed().as_secs_f64(), "report": format!("{rep:?}"), "root": table.get(root).map(|r| r.numbers())}).to_string());
    for &id in &asked {
        emit(&out, &json!({"asked": g.fen(id), "today": table.get(id).map(|r| r.numbers()), "exact": at(id)}).to_string());
    }
    let mut count = [[0u64; 5]; 2];
    let (mut open, mut wrong, mut shown) = (0u64, 0u64, 0);
    for (i, &id) in x.rows.iter().enumerate() {
        if g.core(id).status() != Status::Unknown {
            continue;
        }
        let Some(r) = table.get(id) else { continue };
        open += 1;
        let (p, d) = (off(r.pn, x.pn[i]), off(r.dn, x.dn[i]));
        count[0][p] += 1;
        count[1][d] += 1;
        wrong += u64::from(p + d > 0);
        if (p == 4 || d == 4) && shown < 30 && i % 97 == 0 {
            shown += 1;
            let key = g.fen(id).map(|f| Key::of_canonical_fen(&f).to_hex());
            emit(&out, &json!({"key": key, "today": r.numbers(), "exact": (x.pn[i], x.dn[i])}).to_string());
        }
    }
    emit(&out, &json!({"stage": "compared", "open_rows": open, "rows_with_a_wrong_number": wrong,
        "columns": "same, up to 2x, up to 10x, more, 2^20 on one side only", "pn": count[0], "dn": count[1]}).to_string());
}