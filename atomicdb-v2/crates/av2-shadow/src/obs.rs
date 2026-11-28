//! What one comparison of one position leaves on disk: an [`Attempt`].
//!
//! A pass writes one attempt per position it compared, as a line of
//! `obs/YYYY-MM-DD.jsonl` (UTC day of the attempt).  The report reads them
//! back, decides per position whether a difference held still long enough to
//! count ([`crate::settle`]), and classifies it ([`crate::classify`]).  The
//! raw attempts never change, so a report can be rebuilt at any time with a
//! newer expectations file.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A v1 `atomicdb_position` row: column -> value, as Django or the
/// recorder give it (see `av2_shim::v1`).
pub type Row = serde_json::Map<String, Value>;

/// Why a position was compared.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Searched or created in v1 recently (from the follower's facts).
    Touched,
    /// A parent of a touched position (where a climb lands).
    Parent,
    /// Uniform over v2's ids.
    Random,
    /// On the line the roots' arrows follow.
    MainLine,
    /// A position of the golden fixture (development and the sample report).
    Fixture,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Touched => "touched",
            Source::Parent => "parent",
            Source::Random => "random",
            Source::MainLine => "main_line",
            Source::Fixture => "fixture",
        }
    }
}

/// How far through v1's three append-only tables a side was: for v2 the
/// follower's cursor (what it has applied), for v1 the largest ids in the
/// snapshot the rows were read from.  `at_unix` is when that was true.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ids {
    pub edge: u64,
    pub job: u64,
    pub event: u64,
    pub at_unix: u64,
}

impl Ids {
    /// Has this side seen everything `other` had seen?
    pub fn covers(&self, other: &Ids) -> bool {
        self.edge >= other.edge && self.job >= other.job && self.event >= other.event
    }
}

/// One field that differs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FieldDiff {
    /// `presence` (the position exists on one side only), `row` (a stored
    /// column), `edge` (an out-edge: move -> child key) or `body` (the
    /// `api/query` answer, path as av2-compat prints it).
    pub what: String,
    pub field: String,
    pub v1: Value,
    pub v2: Value,
    /// For body differences, av2-compat's verdict: `failure`, `warning`
    /// (a budgeted path: v1 is not deterministic there) or `info` (an owner
    /// decision listed in `normalize.json`), then what differs.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl FieldDiff {
    pub fn new(what: &str, field: &str, v1: Value, v2: Value) -> FieldDiff {
        FieldDiff { what: what.into(), field: field.into(), v1, v2, note: String::new() }
    }

    pub fn label(&self) -> String {
        format!("{} {}", self.what, self.field)
    }
}

/// What the classifier needs besides the differing fields, measured on v2
/// while the position was read.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    /// Both rows in full when anything differs (the classes read columns
    /// that did not differ, e.g. `status` for a `proof` difference).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v1_row: Option<Row>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2_row: Option<Row>,
    /// For a `best_move` / `backed_move` difference: whether v1's move and
    /// v2's move lead to children equal for the side to move (status,
    /// `mate_in`, best known eval), read on v2's graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tie: Option<bool>,
    /// For a `best_move` difference: the child each side's move leads to,
    /// as that side holds it (v1's child row from v1, v2's from v2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v1_best: Option<BestChild>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2_best: Option<BestChild>,
    /// For served differences in the move table (`$.moves[i]...`): the
    /// child that row shows, compared on its own, by the row's path
    /// (`$.moves[3]`).  A parent's row that differs because its child does
    /// takes the child's class.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub children: std::collections::BTreeMap<String, ChildObs>,
}

/// A child of a compared position, compared on its stored row only.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ChildObs {
    pub uci: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<FieldDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v1_row: Option<Row>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2_row: Option<Row>,
}

/// The child a `best_move` leads to.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct BestChild {
    pub mv: String,
    pub key: String,
    pub status: Option<String>,
    pub mate_in: Option<i64>,
}

impl BestChild {
    pub fn of_row(mv: &str, key: &str, row: &Row) -> BestChild {
        BestChild {
            mv: mv.into(),
            key: key.into(),
            status: row.get("status").and_then(Value::as_str).map(str::to_string),
            mate_in: row.get("mate_in").and_then(Value::as_i64),
        }
    }
}

impl Evidence {
    pub fn is_empty(&self) -> bool {
        self.v1_row.is_none()
            && self.v2_row.is_none()
            && self.tie.is_none()
            && self.v1_best.is_none()
            && self.v2_best.is_none()
            && self.children.is_empty()
    }
}

/// One comparison of one position.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Attempt {
    pub key: String,
    pub source: Source,
    /// The pass that made it (`YYYYMMDDTHHMMSSZ`).
    pub pass: String,
    /// Unix seconds when v1 was read.
    pub at_unix: u64,
    /// v1's ids in the snapshot its rows came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v1_ids: Option<Ids>,
    /// v2's cursor when v2 was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2_ids: Option<Ids>,
    /// Hashes of what each side answered (row, edges, body): two attempts
    /// with the same hash saw the same values.
    pub v1_hash: u64,
    pub v2_hash: u64,
    /// Whether the served answer was compared too (the API is rate limited,
    /// so only some positions get one).
    #[serde(default)]
    pub body: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<FieldDiff>,
    #[serde(default, skip_serializing_if = "Evidence::is_empty")]
    pub evidence: Evidence,
}

impl Attempt {
    pub fn differs(&self) -> bool {
        !self.diffs.is_empty()
    }
}

/// `YYYY-MM-DD` (UTC) of a unix time.
pub fn day_of(unix: u64) -> String {
    let (y, m, d) = civil(unix / 86_400);
    format!("{y:04}-{m:02}-{d:02}")
}

/// `YYYYMMDDTHHMMSSZ` of a unix time.
pub fn stamp(unix: u64) -> String {
    let (y, m, d) = civil(unix / 86_400);
    let s = unix % 86_400;
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// Unix day number of `YYYY-MM-DD`.
pub fn day_number(day: &str) -> Option<i64> {
    let mut it = day.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, d) = (it.next()??, it.next()??, it.next()??);
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from civil (Howard Hinnant).
    let (yy, mo) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * mo + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn civil(days: u64) -> (i64, i64, i64) {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_stamps() {
        assert_eq!(day_of(0), "1970-01-01");
        assert_eq!(day_of(1_795_863_354), "2026-11-28");
        assert_eq!(stamp(1_795_863_354), "20261128T105554Z");
        assert_eq!(day_number("2026-11-28"), Some(1_795_863_354 / 86_400));
        assert_eq!(day_number("1970-01-01"), Some(0));
        assert_eq!(day_number("2024-02-29").map(|d| day_of(d as u64 * 86_400)), Some("2024-02-29".into()));
        assert_eq!(day_number("2026-13-01"), None);
        assert_eq!(day_number("x"), None);
    }

    #[test]
    fn attempts_roundtrip_and_stay_small() {
        let a = Attempt {
            key: "ab".into(),
            source: Source::Random,
            pass: stamp(5),
            at_unix: 5,
            v1_ids: None,
            v2_ids: Some(Ids { edge: 1, job: 2, event: 3, at_unix: 4 }),
            v1_hash: 7,
            v2_hash: 7,
            body: false,
            diffs: vec![],
            evidence: Evidence::default(),
        };
        let text = serde_json::to_string(&a).unwrap();
        assert!(!text.contains("diffs") && !text.contains("evidence") && !text.contains("v1_ids"), "{text}");
        assert_eq!(serde_json::from_str::<Attempt>(&text).unwrap(), a);
        let v2 = Ids { edge: 5, job: 5, event: 5, at_unix: 0 };
        assert!(v2.covers(&Ids { edge: 5, job: 4, event: 0, at_unix: 9 }));
        assert!(!v2.covers(&Ids { edge: 6, job: 4, event: 0, at_unix: 9 }));
    }
}
