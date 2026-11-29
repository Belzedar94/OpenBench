//! The snapshot: v1's `atomicdb.map.snapshot.v1` artifact in memory.
//!
//! One node per startpos-reachable position of the slice, keyed by its
//! position key, holding its display-tree parent and children and the
//! post-order aggregates of its display subtree.  The content identity
//! (`snapshot.id`) is the SHA-256 of the canonical JSON of everything else,
//! so an artifact v1 publishes reads here with the same identity, and a
//! snapshot built here from the same rows carries the identity v1 would
//! give it.
//!
//! In memory the nodes are a vector; display parents and children are
//! indices into it.  [`Snapshot::parse_unchecked`] reads a partial artifact
//! (the render fixture keeps only the nodes the recorded renders read):
//! there a child or parent outside the file is [`ABSENT`].

use crate::canon::{self, HashWriter};
use av2_model::{Closure, Proof, Status};
use av2_view::json::Json;
use serde::Deserialize;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;

pub const SNAPSHOT_SCHEMA: &str = "atomicdb.map.snapshot.v1";
pub const MAX_SNAPSHOT_BYTES: usize = 512 * 1024 * 1024;
pub const SNAPSHOT_READ_CHUNK: usize = 64 * 1024;

// The compact aggregate vector (`M_*`).
pub const M_POSITIONS: usize = 0;
pub const M_CLOSED: usize = 1;
pub const M_UNKNOWN: usize = 2;
pub const M_FRONTIER: usize = 3;
pub const M_HISTORICAL: usize = 4;
pub const M_NODES: usize = 5;
pub const M_SECONDS: usize = 6;
pub const M_ACTIVE: usize = 7;
pub const M_QUEUED: usize = 8;
pub const M_TRANSPOSITIONS: usize = 9;
pub const M_WHITE_WIN: usize = 10;
pub const M_BLACK_WIN: usize = 11;
pub const M_DRAW: usize = 12;
pub const M_STATUS_UNKNOWN: usize = 13;
pub const M_TB: usize = 14;
pub const M_MATE_PV: usize = 15;
pub const M_MINIMAX: usize = 16;
pub const M_TERMINAL: usize = 17;
pub const M_CLOSURE_NONE: usize = 18;
pub const M_ANDOR: usize = 19;
pub const M_ENGINE: usize = 20;
pub const M_DISPUTED: usize = 21;
pub const M_PROOF_NONE: usize = 22;
/// Appended after the closure columns were frozen: artifacts written before
/// it carry 23 columns and read as having no SOLVE closures.
pub const M_SOLVE: usize = 23;
pub const METRIC_COLUMNS: usize = 24;
pub const LEGACY_METRIC_COLUMNS: usize = 23;

/// A position key, the 32 bytes of its 64-hex text (byte order = text order).
pub type Key32 = [u8; 32];

/// A child or parent outside a partial artifact.
pub const ABSENT: u32 = u32::MAX;

/// Published snapshot is absent, corrupt or violates the v1 contract
/// (`conquest_map.SnapshotError`, with v1's messages).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotError(pub String);

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for SnapshotError {}

pub fn err<T>(message: &str) -> Result<T, SnapshotError> {
    Err(SnapshotError(message.to_string()))
}

pub fn key_hex(k: &Key32) -> String {
    hex::encode(k)
}

/// `HEX_KEY.fullmatch`: exactly 64 lower-case hex digits.
pub fn parse_key(s: &str) -> Option<Key32> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    let mut k = [0u8; 32];
    hex::decode_to_slice(s, &mut k).ok()?;
    Some(k)
}

/// The aggregate vector of one node.  Every column is a non-negative
/// integer except `M_SECONDS` (engine seconds, a float).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub c: [u64; METRIC_COLUMNS],
    pub seconds: f64,
    /// 23 for an artifact written before `M_SOLVE`, else 24.
    pub cols: u8,
    /// The seconds column was written as an integer (never by v1's writer;
    /// kept so such an artifact re-serialises to its own identity).
    pub seconds_int: bool,
}

impl Default for Metrics {
    fn default() -> Metrics {
        Metrics { c: [0; METRIC_COLUMNS], seconds: 0.0, cols: METRIC_COLUMNS as u8, seconds_int: false }
    }
}

impl Metrics {
    #[inline]
    pub fn get(&self, i: usize) -> u64 {
        if i >= self.cols as usize { 0 } else { self.c[i] }
    }
    /// `_solve_count`.
    #[inline]
    pub fn solve(&self) -> u64 {
        self.get(M_SOLVE)
    }
    /// `_add_metrics(target, addition)`.
    pub fn add(&mut self, other: &Metrics) {
        for i in 0..METRIC_COLUMNS {
            if i != M_SECONDS {
                self.c[i] += other.c[i];
            }
        }
        self.seconds += other.seconds;
    }
    fn write<W: Write + ?Sized>(&self, out: &mut W) -> io::Result<()> {
        out.write_all(b"[")?;
        for i in 0..self.cols as usize {
            if i > 0 {
                out.write_all(b",")?;
            }
            if i == M_SECONDS {
                if self.seconds_int {
                    write!(out, "{}", self.seconds as u64)?;
                } else {
                    canon::write_float(out, self.seconds)?;
                }
            } else {
                write!(out, "{}", self.c[i])?;
            }
        }
        out.write_all(b"]")
    }
}

/// One node (the artifact's short field names in brackets).
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub key: Key32,
    /// `f`
    pub fen: Box<str>,
    /// `s`
    pub status: Status,
    /// `c` (`None` = null)
    pub closure: Closure,
    /// `p` (`None` = null)
    pub proof: Proof,
    /// `e`: the best-known value, White's side (`ingest.known_eval_of`).
    pub eval: Option<i64>,
    /// `b`
    pub best_move: Option<Box<str>>,
    /// `d`: minimum startpos depth.
    pub depth: u32,
    /// `r`: display parent ([`ABSENT`] outside a partial artifact).
    pub parent: Option<u32>,
    /// `u`: the display edge's UCI.
    pub mv: Option<Box<str>>,
    /// `a`: the display edge's SAN.
    pub san: Option<Box<str>>,
    /// `i`: reachable incoming edges.
    pub incoming: u64,
    /// `x`: alternate parents (incoming edges not used for display).
    pub alternate: u64,
    /// `k`: display children, in display order.
    pub children: Vec<u32>,
    /// `m`
    pub m: Metrics,
    /// `wa`: LEASED tasks on this exact position.
    pub wa: u64,
    /// `wq`: PENDING tasks on this exact position.
    pub wq: u64,
    /// `di`
    pub depth_invested: i64,
    /// `v`
    pub visits: i64,
    /// `ex`
    pub expanded: bool,
}

fn status_v1(s: Status) -> &'static str {
    s.v1()
}

fn closure_json(c: Closure) -> Option<&'static str> {
    (c != Closure::None).then(|| c.v1())
}

fn proof_json(p: Proof) -> Option<&'static str> {
    (p != Proof::None).then(|| p.v1())
}

/// The snapshot metadata.  `raw` is the metadata object exactly as built or
/// read, without `id` (so an artifact re-serialises to its own identity);
/// the typed fields are read from it.
#[derive(Clone, Debug, PartialEq)]
pub struct Meta {
    pub id: Option<String>,
    pub raw: Vec<(String, Json)>,
    pub generated_at: String,
    pub root: u32,
    pub start: u32,
    pub positions: u64,
    pub edges: u64,
    pub max_depth: u64,
    /// `work_keys` resolved to node indices (`None` in a pre-index artifact).
    pub work: Option<Vec<u32>>,
}

impl Meta {
    pub fn get(&self, name: &str) -> Option<&Json> {
        self.raw.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub schema: String,
    pub meta: Meta,
    pub nodes: Vec<Node>,
    pub index: HashMap<Key32, u32>,
}

impl Snapshot {
    pub fn find(&self, key: &Key32) -> Option<u32> {
        self.index.get(key).copied()
    }

    pub fn find_hex(&self, key: &str) -> Option<u32> {
        parse_key(key).and_then(|k| self.find(&k))
    }

    #[inline]
    pub fn node(&self, i: u32) -> &Node {
        &self.nodes[i as usize]
    }

    pub fn id(&self) -> &str {
        self.meta.id.as_deref().unwrap_or("")
    }

    /// Canonical JSON of the whole snapshot; `with_id` false gives the bytes
    /// the identity covers (`_snapshot_digest(_unsealed_copy(...))`).
    pub fn write_canonical<W: Write + ?Sized>(&self, out: &mut W, with_id: bool) -> io::Result<()> {
        let mut order: Vec<u32> = (0..self.nodes.len() as u32).collect();
        order.sort_unstable_by(|a, b| self.nodes[*a as usize].key.cmp(&self.nodes[*b as usize].key));
        let mut w = io::BufWriter::with_capacity(1 << 16, out);
        w.write_all(b"{\"nodes\":{")?;
        let hexes = |i: u32| -> String { if i == ABSENT { String::new() } else { key_hex(&self.nodes[i as usize].key) } };
        for (n, &i) in order.iter().enumerate() {
            let node = &self.nodes[i as usize];
            if n > 0 {
                w.write_all(b",")?;
            }
            write!(w, "\"{}\":{{\"a\":", key_hex(&node.key))?;
            opt_str(&mut w, node.san.as_deref())?;
            w.write_all(b",\"b\":")?;
            opt_str(&mut w, node.best_move.as_deref())?;
            w.write_all(b",\"c\":")?;
            opt_str(&mut w, closure_json(node.closure))?;
            write!(w, ",\"d\":{},\"di\":{},\"e\":", node.depth, node.depth_invested)?;
            match node.eval {
                Some(e) => write!(w, "{e}")?,
                None => w.write_all(b"null")?,
            }
            write!(w, ",\"ex\":{},\"f\":", node.expanded)?;
            canon::write_str(&mut w, &node.fen)?;
            write!(w, ",\"i\":{},\"k\":[", node.incoming)?;
            for (j, &c) in node.children.iter().enumerate() {
                if j > 0 {
                    w.write_all(b",")?;
                }
                write!(w, "\"{}\"", hexes(c))?;
            }
            w.write_all(b"],\"m\":")?;
            node.m.write(&mut w)?;
            w.write_all(b",\"p\":")?;
            opt_str(&mut w, proof_json(node.proof))?;
            w.write_all(b",\"r\":")?;
            match node.parent {
                Some(p) => write!(w, "\"{}\"", hexes(p))?,
                None => w.write_all(b"null")?,
            }
            w.write_all(b",\"s\":")?;
            canon::write_str(&mut w, status_v1(node.status))?;
            w.write_all(b",\"u\":")?;
            opt_str(&mut w, node.mv.as_deref())?;
            write!(w, ",\"v\":{},\"wa\":{},\"wq\":{},\"x\":{}}}", node.visits, node.wa, node.wq, node.alternate)?;
        }
        w.write_all(b"},\"schema\":")?;
        canon::write_str(&mut w, &self.schema)?;
        w.write_all(b",\"snapshot\":")?;
        let mut meta = self.meta.raw.clone();
        if with_id && let Some(id) = &self.meta.id {
            meta.push(("id".into(), Json::str(id.clone())));
        }
        canon::write_json(&mut w, &Json::Obj(meta))?;
        w.write_all(b"}")?;
        w.flush()
    }

    /// The content identity: SHA-256 of the canonical JSON without `id`.
    pub fn digest(&self) -> String {
        let mut h = HashWriter(sha2::Sha256::new());
        self.write_canonical(&mut h, false).expect("canonical snapshot");
        hex::encode(h.0.finalize())
    }

    /// `seal_snapshot`: set the identity covering every other field.
    pub fn seal(&mut self) {
        self.meta.id = Some(self.digest());
    }

    /// The artifact's JSON text (canonical, sealed).
    pub fn to_canonical_vec(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.write_canonical(&mut v, true).expect("canonical snapshot");
        v
    }

    // ------------------------------------------------------------ reading

    /// `json.loads` + `validate_snapshot`.
    pub fn parse(text: &[u8]) -> Result<Snapshot, SnapshotError> {
        let s = Snapshot::parse_unchecked(text)?;
        s.validate()?;
        Ok(s)
    }

    /// The JSON read into memory, without authentication or the structural
    /// checks; children and parents outside the file read as [`ABSENT`].
    pub fn parse_unchecked(text: &[u8]) -> Result<Snapshot, SnapshotError> {
        let mut de = serde_json::Deserializer::from_slice(text);
        let raw = TopSeed.deserialize(&mut de).map_err(|e| SnapshotError(format!("snapshot is not strict UTF-8 JSON: {e}")))?;
        de.end().map_err(|_| SnapshotError("snapshot is not strict UTF-8 JSON".into()))?;
        raw.resolve()
    }

    /// `validate_snapshot`: authenticate the identity and check every
    /// structural invariant, with v1's messages.
    pub fn validate(&self) -> Result<(), SnapshotError> {
        if self.schema != SNAPSHOT_SCHEMA {
            return err("unsupported snapshot schema");
        }
        let Some(id) = &self.meta.id else { return err("invalid snapshot identity") };
        if parse_key(id).is_none() {
            return err("invalid snapshot identity");
        }
        if &self.digest() != id {
            return err("snapshot content hash mismatch");
        }
        let root_text = self.meta.get("root_key").and_then(Json::as_str);
        let start_text = self.meta.get("start_key").and_then(Json::as_str);
        if root_text != start_text || self.meta.root == ABSENT {
            return err("invalid snapshot root");
        }
        if self.meta.get("positions").and_then(Json::as_int) != Some(self.nodes.len() as i64) {
            return err("position count mismatch");
        }
        let counter = |name: &str| {
            matches!(self.meta.get(name), Some(Json::Int(_) | Json::Num(_)))
                && self.meta.get(name).and_then(Json::as_int).is_some_and(|v| v >= 0)
        };
        if !counter("edges") || !counter("max_depth") {
            return err("invalid snapshot counters");
        }
        for node in &self.nodes {
            if node.children.contains(&ABSENT) {
                return err("missing display child");
            }
            if node.parent == Some(ABSENT) {
                return err("invalid display-tree edge");
            }
            if node.children.len() != node.children.iter().collect::<HashSet<_>>().len() {
                return err("invalid display children");
            }
            if node.alternate > node.incoming {
                return err("invalid transposition counters");
            }
            let m = &node.m;
            if node.wa > m.get(M_ACTIVE) || node.wq > m.get(M_QUEUED) {
                return err("exact work exceeds subtree work");
            }
            if m.get(M_CLOSED) + m.get(M_UNKNOWN) != m.get(M_POSITIONS) {
                return err("closed/unknown aggregate mismatch");
            }
            if (M_WHITE_WIN..=M_STATUS_UNKNOWN).map(|i| m.get(i)).sum::<u64>() != m.get(M_POSITIONS) {
                return err("status aggregate mismatch");
            }
            if (M_TB..=M_CLOSURE_NONE).map(|i| m.get(i)).sum::<u64>() + m.solve() != m.get(M_POSITIONS) {
                return err("closure aggregate mismatch");
            }
            if (M_ANDOR..=M_PROOF_NONE).map(|i| m.get(i)).sum::<u64>() != m.get(M_POSITIONS) {
                return err("proof aggregate mismatch");
            }
            if m.get(M_FRONTIER) > m.get(M_UNKNOWN) {
                return err("frontier aggregate mismatch");
            }
        }
        let root = self.node(self.meta.root);
        if root.parent.is_some() || root.depth != 0 || root.mv.is_some() {
            return err("root has a display parent");
        }
        let mut attributed = vec![false; self.nodes.len()];
        let mut attributed_count = 0usize;
        let mut maximum_depth = 0u64;
        for (pi, parent) in self.nodes.iter().enumerate() {
            maximum_depth = maximum_depth.max(parent.depth as u64);
            let mut child_positions = 0u64;
            let mut child_active = 0u64;
            let mut child_queued = 0u64;
            for &c in &parent.children {
                let child = self.node(c);
                if child.parent != Some(pi as u32) || child.depth != parent.depth + 1 {
                    return err("invalid display-tree edge");
                }
                if attributed[c as usize] {
                    return err("display child attributed more than once");
                }
                attributed[c as usize] = true;
                attributed_count += 1;
                child_positions += child.m.get(M_POSITIONS);
                child_active += child.m.get(M_ACTIVE);
                child_queued += child.m.get(M_QUEUED);
            }
            if child_positions + 1 != parent.m.get(M_POSITIONS) {
                return err("position aggregate is not additive");
            }
            if parent.wa + child_active != parent.m.get(M_ACTIVE) {
                return err("active work aggregate is not additive");
            }
            if parent.wq + child_queued != parent.m.get(M_QUEUED) {
                return err("queued work aggregate is not additive");
            }
        }
        if attributed[self.meta.root as usize] || attributed_count != self.nodes.len() - 1 {
            return err("display tree contains unattributed nodes");
        }
        if self.meta.get("max_depth").and_then(Json::as_int) != Some(maximum_depth as i64) {
            return err("maximum depth mismatch");
        }
        if let Some(work_json) = self.meta.get("work_keys") {
            let Some(items) = work_json.as_array() else { return err("invalid exact work index") };
            let Some(work) = &self.meta.work else { return err("invalid exact work index") };
            if work.len() != items.len() || work.contains(&ABSENT) {
                return err("invalid exact work index");
            }
            let set: HashSet<u32> = work.iter().copied().collect();
            if set.len() != work.len() {
                return err("invalid exact work index");
            }
            let expected: HashSet<u32> = (0..self.nodes.len() as u32).filter(|&i| self.node(i).wa > 0 || self.node(i).wq > 0).collect();
            if set != expected {
                return err("exact work index mismatch");
            }
        }
        Ok(())
    }

    /// `read_snapshot`: a gzip artifact, at most `MAX_SNAPSHOT_BYTES`
    /// uncompressed, read in bounded chunks, validated.
    pub fn read_artifact(path: &Path) -> Result<Snapshot, SnapshotError> {
        let raw = read_gzip_bounded(path)?;
        Snapshot::parse(&raw)
    }

    /// `publish_snapshot`: validate, write gzip (level 6, mtime 0) to a
    /// temporary file in the same directory, fsync, rename over `path`.
    pub fn publish(&self, path: &Path) -> Result<(), SnapshotError> {
        self.validate()?;
        let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(|e| SnapshotError(format!("cannot publish snapshot: {e}")))?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = dir.join(format!(".{name}.{}.{}.tmp", std::process::id(), unique()));
        let result = (|| -> io::Result<()> {
            let file = std::fs::File::create(&tmp)?;
            let mut gz = flate2::GzBuilder::new().mtime(0).write(file, flate2::Compression::new(6));
            self.write_canonical(&mut gz, true)?;
            let file = gz.finish()?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, path)
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(SnapshotError(format!("cannot publish snapshot: {e}")));
        }
        Ok(())
    }
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// The uncompressed bytes of a gzip file, refusing more than the ceiling
/// (`read_snapshot`'s loop: chunks of `SNAPSHOT_READ_CHUNK`).
pub fn read_gzip_bounded(path: &Path) -> Result<Vec<u8>, SnapshotError> {
    let file = std::fs::File::open(path).map_err(|_| SnapshotError("cannot read snapshot".into()))?;
    let mut gz = flate2::read::MultiGzDecoder::new(io::BufReader::new(file));
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; SNAPSHOT_READ_CHUNK];
    while raw.len() <= MAX_SNAPSHOT_BYTES {
        let want = SNAPSHOT_READ_CHUNK.min(MAX_SNAPSHOT_BYTES + 1 - raw.len());
        let n = gz.read(&mut chunk[..want]).map_err(|_| SnapshotError("cannot read snapshot".into()))?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    if raw.len() > MAX_SNAPSHOT_BYTES {
        return err("snapshot exceeds uncompressed size budget");
    }
    Ok(raw)
}

fn opt_str<W: Write + ?Sized>(w: &mut W, s: Option<&str>) -> io::Result<()> {
    match s {
        Some(s) => canon::write_str(w, s),
        None => w.write_all(b"null"),
    }
}

// ---------------------------------------------------------------- serde

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNode {
    f: String,
    s: String,
    c: Option<String>,
    p: Option<String>,
    e: Option<i64>,
    b: Option<String>,
    d: i64,
    r: Option<String>,
    u: Option<String>,
    a: Option<String>,
    i: i64,
    x: i64,
    k: Vec<String>,
    m: Vec<serde_json::Number>,
    wa: i64,
    wq: i64,
    di: i64,
    v: i64,
    ex: bool,
}

struct RawTop {
    schema: Option<String>,
    meta: Option<serde_json::Map<String, serde_json::Value>>,
    nodes: Option<Vec<(String, RawNode)>>,
}

struct TopSeed;

impl<'de> DeserializeSeed<'de> for TopSeed {
    type Value = RawTop;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<RawTop, D::Error> {
        d.deserialize_map(TopVisitor)
    }
}

struct TopVisitor;

impl<'de> Visitor<'de> for TopVisitor {
    type Value = RawTop;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a snapshot object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawTop, A::Error> {
        let mut top = RawTop { schema: None, meta: None, nodes: None };
        while let Some(k) = map.next_key::<String>()? {
            match k.as_str() {
                "schema" => top.schema = map.next_value::<Option<String>>()?,
                "snapshot" => top.meta = map.next_value::<Option<serde_json::Map<String, serde_json::Value>>>()?,
                "nodes" => top.nodes = Some(map.next_value_seed(NodesSeed)?),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    return Err(serde::de::Error::custom("unexpected top-level field"));
                }
            }
        }
        Ok(top)
    }
}

struct NodesSeed;

impl<'de> DeserializeSeed<'de> for NodesSeed {
    type Value = Vec<(String, RawNode)>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Vec<(String, RawNode)>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("the nodes object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some(k) = map.next_key::<String>()? {
                    let n: RawNode = map.next_value()?;
                    out.push((k, n));
                }
                Ok(out)
            }
        }
        d.deserialize_map(V)
    }
}

/// serde's value as av2-view's ordered `Json` (numbers kept as text).
pub fn value_to_json(v: &serde_json::Value) -> Json {
    match v {
        serde_json::Value::Null => Json::Null,
        serde_json::Value::Bool(b) => Json::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Json::Int(i)
            } else if n.is_u64() {
                Json::Num(n.to_string())
            } else {
                Json::Float(n.as_f64().unwrap_or(f64::NAN))
            }
        }
        serde_json::Value::String(s) => Json::Str(s.clone()),
        serde_json::Value::Array(a) => Json::Arr(a.iter().map(value_to_json).collect()),
        serde_json::Value::Object(o) => Json::Obj(o.iter().map(|(k, v)| (k.clone(), value_to_json(v))).collect()),
    }
}

impl RawTop {
    fn resolve(self) -> Result<Snapshot, SnapshotError> {
        let (Some(meta_raw), Some(raw_nodes)) = (self.meta, self.nodes) else {
            return err("missing snapshot metadata or nodes");
        };
        let schema = self.schema.unwrap_or_default();
        let mut index = HashMap::with_capacity(raw_nodes.len());
        for (i, (k, _)) in raw_nodes.iter().enumerate() {
            let key = parse_key(k).ok_or_else(|| SnapshotError("invalid position key".into()))?;
            if index.insert(key, i as u32).is_some() {
                return err("invalid position key");
            }
        }
        let lookup = |s: &str| -> u32 { parse_key(s).and_then(|k| index.get(&k).copied()).unwrap_or(ABSENT) };
        let mut nodes = Vec::with_capacity(raw_nodes.len());
        for (k, n) in raw_nodes {
            let key = parse_key(&k).unwrap();
            let status = Status::from_v1(&n.s).filter(|_| !n.s.is_empty()).ok_or_else(|| SnapshotError("invalid node status".into()))?;
            let closure = match n.c.as_deref() {
                None => Closure::None,
                Some(c) => Closure::from_v1(c).filter(|_| !c.is_empty()).ok_or_else(|| SnapshotError("invalid node closure".into()))?,
            };
            let proof = match n.p.as_deref() {
                None => Proof::None,
                Some(p) => Proof::from_v1(p).filter(|_| !p.is_empty()).ok_or_else(|| SnapshotError("invalid node proof".into()))?,
            };
            if n.d < 0 || n.d > u32::MAX as i64 {
                return err("invalid node depth");
            }
            if n.i < 0 || n.x < 0 {
                return err("invalid transposition counters");
            }
            if n.wa < 0 || n.wq < 0 {
                return err("invalid exact work counter");
            }
            let m = metrics_of(&n.m)?;
            nodes.push(Node {
                key,
                fen: n.f.into_boxed_str(),
                status,
                closure,
                proof,
                eval: n.e,
                best_move: n.b.map(String::into_boxed_str),
                depth: n.d as u32,
                parent: n.r.as_deref().map(lookup),
                mv: n.u.map(String::into_boxed_str),
                san: n.a.map(String::into_boxed_str),
                incoming: n.i as u64,
                alternate: n.x as u64,
                children: n.k.iter().map(|c| lookup(c)).collect(),
                m,
                wa: n.wa as u64,
                wq: n.wq as u64,
                depth_invested: n.di,
                visits: n.v,
                expanded: n.ex,
            });
        }
        let mut id = None;
        let mut raw = Vec::with_capacity(meta_raw.len());
        for (k, v) in &meta_raw {
            if k == "id" {
                id = v.as_str().map(str::to_string);
                if id.is_none() {
                    return err("invalid snapshot identity");
                }
            } else {
                raw.push((k.clone(), value_to_json(v)));
            }
        }
        let text = |name: &str| meta_raw.get(name).and_then(|v| v.as_str()).unwrap_or("");
        let int = |name: &str| meta_raw.get(name).and_then(|v| v.as_u64()).unwrap_or(0);
        let work = match meta_raw.get("work_keys") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Array(a)) => Some(a.iter().map(|k| k.as_str().map(lookup).unwrap_or(ABSENT)).collect()),
            Some(_) => return err("invalid exact work index"),
        };
        let meta = Meta {
            id,
            generated_at: text("generated_at").to_string(),
            root: lookup(text("root_key")),
            start: lookup(text("start_key")),
            positions: int("positions"),
            edges: int("edges"),
            max_depth: int("max_depth"),
            work,
            raw,
        };
        if meta.root == ABSENT {
            return err("invalid snapshot root");
        }
        Ok(Snapshot { schema, meta, nodes, index })
    }
}

fn metrics_of(values: &[serde_json::Number]) -> Result<Metrics, SnapshotError> {
    if values.len() != METRIC_COLUMNS && values.len() != LEGACY_METRIC_COLUMNS {
        return err("invalid aggregate metric vector");
    }
    let mut m = Metrics { cols: values.len() as u8, ..Metrics::default() };
    for (i, v) in values.iter().enumerate() {
        if i == M_SECONDS {
            let f = v.as_f64().unwrap_or(f64::NAN);
            if !f.is_finite() || f < 0.0 {
                return err("invalid aggregate metric");
            }
            m.seconds = f;
            m.seconds_int = !v.is_f64();
        } else {
            if v.is_f64() {
                let f = v.as_f64().unwrap_or(f64::NAN);
                if !f.is_finite() || f < 0.0 {
                    return err("invalid aggregate metric");
                }
                return err("non-integral aggregate counter");
            }
            m.c[i] = v.as_u64().ok_or_else(|| SnapshotError("invalid aggregate metric".into()))?;
        }
    }
    Ok(m)
}
