//! The nightly report and the days-clean counter (the phase 6 gate).
//!
//! A day's report is a pure function of that day's attempts
//! (`obs/<day>.jsonl`), the passes (`passes.jsonl`) and the expectations
//! file, so it can be rebuilt at any time (after an unexplained difference
//! is understood and listed, for example) and the counter recomputed.
//!
//! A day is
//! - `clean`: no unexplained difference, and enough was compared (at least
//!   `min_positions` positions with a conclusive outcome over at least
//!   `min_passes` passes, with no pass failing outright);
//! - `dirty`: at least one unexplained difference;
//! - `incomplete`: not enough was compared.
//!
//! The counter is the number of consecutive clean days ending with the
//! latest reported day; any other day, or a day missing in between, sets it
//! back to zero.  The gate passes at 14.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::classify::{CLASSES, Expectations, UNEXPLAINED, classify};
use crate::obs::{Attempt, FieldDiff, day_number};
use crate::pass::PassSummary;
use crate::settle::{Outcome, by_key, settle};

/// Days the gate wants (plan section 9, phase 6).
pub const GATE_DAYS: u32 = 14;

#[derive(Clone, Debug)]
pub struct Thresholds {
    pub min_positions: usize,
    pub min_passes: usize,
    pub settle_secs: u64,
}

impl Default for Thresholds {
    fn default() -> Thresholds {
        Thresholds { min_positions: 2000, min_passes: 12, settle_secs: 600 }
    }
}

/// One unexplained (or example) difference, for the report.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Case {
    pub key: String,
    pub source: String,
    pub at_unix: u64,
    pub classes: Vec<String>,
    pub fields: Vec<CaseField>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaseField {
    pub what: String,
    pub field: String,
    pub v1: serde_json::Value,
    pub v2: serde_json::Value,
    pub class: String,
}

fn case_of(a: &Attempt, classes: &[String], per: &[String]) -> Case {
    let preview = |v: &serde_json::Value| {
        let t = v.to_string();
        if t.chars().count() > 200 {
            serde_json::Value::String(format!("{}...", t.chars().take(200).collect::<String>()))
        } else {
            v.clone()
        }
    };
    Case {
        key: a.key.clone(),
        source: a.source.name().into(),
        at_unix: a.at_unix,
        classes: classes.to_vec(),
        fields: a
            .diffs
            .iter()
            .zip(per)
            .map(|(d, c): (&FieldDiff, &String)| CaseField {
                what: d.what.clone(),
                field: d.field.clone(),
                v1: preview(&d.v1),
                v2: preview(&d.v2),
                class: c.clone(),
            })
            .collect(),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DayReport {
    pub day: String,
    pub status: String,
    pub generated_unix: u64,
    pub expectations: String,
    pub passes: usize,
    pub failed_passes: usize,
    pub attempts: usize,
    pub positions: usize,
    pub positions_by_source: BTreeMap<String, usize>,
    pub bodies_compared: usize,
    /// Of `positions`: clean comparisons the passes only counted.
    #[serde(default)]
    pub clean_comparisons: usize,
    /// same / caught_up / settled / moving.
    pub outcomes: BTreeMap<String, usize>,
    pub settled_explained: usize,
    pub unexplained: usize,
    /// Settled and explained positions by class (a position with two
    /// classes counts in both).
    pub by_class: BTreeMap<String, usize>,
    /// v1 ingest jobs v2 had not applied yet, per pass: max and median.
    pub behind_jobs_max: Option<u64>,
    pub behind_jobs_median: Option<u64>,
    pub conclusive: usize,
    pub thresholds: (usize, usize, u64),
    /// Every unexplained position (up to 200).
    pub unexplained_cases: Vec<Case>,
    /// Up to three examples per class.
    pub examples: BTreeMap<String, Vec<Case>>,
    /// Positions that never held still (up to 20).
    pub moving_keys: Vec<String>,
}

/// Read a JSON-lines file (or its `.zst`), skipping (and counting)
/// unreadable lines.
fn read_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> (Vec<T>, usize) {
    let text = crate::files::read_text(path);
    let mut out = Vec::new();
    let mut bad = 0;
    for l in text.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str(l) {
            Ok(v) => out.push(v),
            Err(_) => bad += 1,
        }
    }
    (out, bad)
}

pub fn obs_path(out: &Path, day: &str) -> PathBuf {
    out.join("obs").join(format!("{day}.jsonl"))
}

pub fn reports_dir(out: &Path) -> PathBuf {
    out.join("reports")
}

/// Build the report of `day` from the files under `out`.  The previous
/// day's attempts of the same positions are read too, so a difference first
/// seen just before midnight can settle just after it.
pub fn build(out: &Path, day: &str, exp: &Expectations, th: &Thresholds, now: u64) -> DayReport {
    let (mut attempts, _) = read_lines::<Attempt>(&obs_path(out, day));
    if let Some(n) = day_number(day).filter(|n| *n > 0) {
        let prev = crate::obs::day_of((n - 1) as u64 * 86_400);
        let today: std::collections::HashSet<String> = attempts.iter().map(|a| a.key.clone()).collect();
        let (earlier, _) = read_lines::<Attempt>(&obs_path(out, &prev));
        let cut = (n as u64 * 86_400).saturating_sub(2 * 3600);
        attempts.extend(earlier.into_iter().filter(|a| a.at_unix >= cut && today.contains(&a.key)));
    }
    let (passes, _) = read_lines::<PassSummary>(&out.join("passes.jsonl"));
    let passes: Vec<PassSummary> = passes.into_iter().filter(|p| crate::obs::day_of(p.at_unix) == day).collect();
    day_report(day, &attempts, &passes, exp, th, now)
}

/// The report of one day's attempts and passes (attempts of the day before
/// may be included: they only help a difference settle; the positions and
/// their sources are this day's).
pub fn day_report(day: &str, attempts: &[Attempt], passes: &[PassSummary], exp: &Expectations, th: &Thresholds, now: u64) -> DayReport {
    let mut r = DayReport {
        day: day.into(),
        generated_unix: now,
        expectations: exp.digest(),
        passes: passes.len(),
        failed_passes: passes.iter().filter(|p| p.compared == 0 && !p.errors.is_empty()).count(),
        attempts: attempts.len(),
        bodies_compared: attempts.iter().filter(|a| a.body).count(),
        thresholds: (th.min_positions, th.min_passes, th.settle_secs),
        ..DayReport::default()
    };
    let mut behind: Vec<u64> = passes.iter().filter_map(|p| p.behind_jobs).collect();
    behind.sort_unstable();
    r.behind_jobs_max = behind.last().copied();
    r.behind_jobs_median = behind.get(behind.len() / 2).copied();
    for (key, group) in by_key(attempts) {
        r.positions += 1;
        *r.positions_by_source.entry(group[0].source.name().to_string()).or_default() += 1;
        let (outcome, at) = settle(&group, th.settle_secs);
        *r.outcomes.entry(outcome.name().to_string()).or_default() += 1;
        match outcome {
            Outcome::Same | Outcome::CaughtUp => r.conclusive += 1,
            Outcome::Moving => {
                if r.moving_keys.len() < 20 {
                    r.moving_keys.push(key.to_string());
                }
            }
            Outcome::Settled => {
                r.conclusive += 1;
                let a = group[at.expect("settled has an attempt")];
                let v = classify(a, exp, day);
                if v.explained {
                    r.settled_explained += 1;
                    for c in &v.classes {
                        *r.by_class.entry(c.clone()).or_default() += 1;
                    }
                    for c in &v.classes {
                        let ex = r.examples.entry(c.clone()).or_default();
                        if ex.len() < 3 {
                            ex.push(case_of(a, &v.classes, &v.per_diff));
                        }
                    }
                } else {
                    r.unexplained += 1;
                    if r.unexplained_cases.len() < 200 {
                        r.unexplained_cases.push(case_of(a, &v.classes, &v.per_diff));
                    }
                }
            }
        }
    }
    // Clean comparisons of positions nobody was waiting on are only counted
    // by the passes (`PassSummary::clean`): each is a position compared and
    // found the same (a position compared clean in two passes counts twice).
    for p in passes {
        for (src, n) in &p.clean {
            r.clean_comparisons += n;
            r.attempts += n;
            r.positions += n;
            r.conclusive += n;
            *r.positions_by_source.entry(src.clone()).or_default() += n;
            *r.outcomes.entry(Outcome::Same.name().to_string()).or_default() += n;
        }
    }
    r.status = if r.unexplained > 0 {
        "dirty"
    } else if r.conclusive < th.min_positions || r.passes < th.min_passes || r.failed_passes > 0 {
        "incomplete"
    } else {
        "clean"
    }
    .into();
    r
}

/// The days-clean counter, from the day reports on disk.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Gate {
    pub days_clean: u32,
    pub required: u32,
    pub passed: bool,
    /// First day of the current clean run.
    pub since: Option<String>,
    pub last_day: Option<String>,
    pub last_status: Option<String>,
    /// Every reported day and its status, oldest first.
    pub history: Vec<(String, String)>,
}

/// Count consecutive clean days ending at the latest one.
pub fn gate(days: &[(String, String)]) -> Gate {
    let mut days: Vec<(String, String)> = days.to_vec();
    days.sort();
    let mut g = Gate { required: GATE_DAYS, history: days.clone(), ..Gate::default() };
    g.last_day = days.last().map(|d| d.0.clone());
    g.last_status = days.last().map(|d| d.1.clone());
    let mut prev: Option<i64> = None;
    for (day, status) in days.iter().rev() {
        let n = day_number(day);
        let consecutive = match (prev, n) {
            (None, _) => true,
            (Some(p), Some(n)) => p - n == 1,
            _ => false,
        };
        if status != "clean" || !consecutive {
            break;
        }
        g.days_clean += 1;
        g.since = Some(day.clone());
        prev = n;
    }
    g.passed = g.days_clean >= GATE_DAYS;
    g
}

/// The statuses of every day report under `out/reports`.
pub fn reported_days(out: &Path) -> Vec<(String, String)> {
    let mut days = Vec::new();
    let Ok(rd) = std::fs::read_dir(reports_dir(out)) else { return days };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(day) = name.strip_prefix("day-").and_then(|n| n.strip_suffix(".json")) else { continue };
        if let Ok(t) = std::fs::read_to_string(e.path())
            && let Ok(r) = serde_json::from_str::<DayReport>(&t)
        {
            days.push((day.to_string(), r.status));
        }
    }
    days.sort();
    days
}

fn n(x: usize) -> String {
    let s = x.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn class_title(c: &str) -> &str {
    match c {
        "D1-mate-proof" => "D1 mate-proof budget",
        "D1-walk-budget" => "D1 walk budget (v1 not deterministic)",
        "decision" => "owner decision in normalize.json",
        "D2-noise-cut" => "D2 noise cut",
        "D3-tie-order" => "D3 tie order",
        "D4-claim-on-edge" => "D4 claim on the edge",
        "DEV-DTM-1" => "DEV-DTM-1 (v1 move contradicts its distance)",
        "searched-nodes-pending" => "searched_nodes not fed to v2 yet",
        other => other,
    }
}

/// The report as markdown.
pub fn markdown(r: &DayReport, g: &Gate) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# AtomicDB v2 shadow: {}\n", r.day);
    let _ = writeln!(
        s,
        "**{}**. Days clean: **{} of {}**{}.\n",
        r.status.to_uppercase(),
        g.days_clean,
        g.required,
        if g.passed { " (gate passed)" } else { "" }
    );
    let _ = writeln!(s, "| | |\n|---|---:|");
    let _ = writeln!(s, "| passes | {} ({} failed) |", r.passes, r.failed_passes);
    let _ = writeln!(s, "| positions compared | {} |", n(r.positions));
    for (src, k) in &r.positions_by_source {
        let _ = writeln!(s, "| &nbsp; {src} | {} |", n(*k));
    }
    let _ = writeln!(s, "| comparisons (attempts) | {} |", n(r.attempts));
    let _ = writeln!(s, "| served answers compared | {} |", n(r.bodies_compared));
    for o in ["same", "caught_up", "settled", "moving"] {
        let _ = writeln!(s, "| outcome `{o}` | {} |", n(r.outcomes.get(o).copied().unwrap_or(0)));
    }
    let _ = writeln!(s, "| settled and explained | {} |", n(r.settled_explained));
    let _ = writeln!(s, "| **unexplained** | **{}** |", n(r.unexplained));
    if let Some(m) = r.behind_jobs_max {
        let _ = writeln!(s, "| ingest jobs v2 was behind (median / max per pass) | {} / {m} |", r.behind_jobs_median.unwrap_or(0));
    }
    let _ = writeln!(
        s,
        "\nConclusive positions: {} (a clean day needs {} over {} passes). A difference counts once both sides held it for {} s past v2's catch-up. Expectations `{}`.\n",
        n(r.conclusive),
        n(r.thresholds.0),
        r.thresholds.1,
        r.thresholds.2,
        r.expectations
    );
    if !r.by_class.is_empty() {
        let _ = writeln!(s, "## Settled differences by class\n\n| class | positions |\n|---|---:|");
        for c in CLASSES.iter().copied().chain(r.by_class.keys().map(String::as_str).filter(|c| !CLASSES.contains(c))) {
            if let Some(k) = r.by_class.get(c) {
                let _ = writeln!(s, "| {} | {} |", class_title(c), n(*k));
            }
        }
        s.push('\n');
    }
    // Body values are av2-compat's previews (already text): shown as they are.
    let shown = |v: &serde_json::Value| match v {
        serde_json::Value::String(t) => t.replace('`', "'"),
        other => other.to_string(),
    };
    let fields = |s: &mut String, c: &Case| {
        for f in &c.fields {
            let (a, b) = if f.what == "body" { (shown(&f.v1), shown(&f.v2)) } else { (f.v1.to_string(), f.v2.to_string()) };
            let _ = writeln!(s, "  - {} `{}`: v1 `{a}`, v2 `{b}` ({})", f.what, f.field, f.class);
        }
    };
    if !r.unexplained_cases.is_empty() {
        let _ = writeln!(s, "## Unexplained\n");
        for c in &r.unexplained_cases {
            let _ = writeln!(s, "- `{}` ({}, {})", c.key, c.source, crate::obs::stamp(c.at_unix));
            fields(&mut s, c);
        }
        let _ = writeln!(s, "\nEach needs a reason: a v2 bug to fix, or an entry in `tests/shadow/expected.json`.\n");
    }
    if !r.examples.is_empty() {
        let _ = writeln!(s, "## Examples of explained differences\n");
        for (class, cases) in &r.examples {
            let _ = writeln!(s, "**{}**\n", class_title(class));
            for c in cases {
                let _ = writeln!(s, "- `{}` ({})", c.key, c.source);
                fields(&mut s, c);
            }
            s.push('\n');
        }
    }
    if !r.moving_keys.is_empty() {
        let _ = writeln!(s, "## Still moving at the end of the day\n");
        for k in &r.moving_keys {
            let _ = writeln!(s, "- `{k}`");
        }
    }
    s
}

/// The short summary for Discord (under 2,000 characters).
pub fn discord(r: &DayReport, g: &Gate, link: Option<&str>) -> String {
    let mut s = String::new();
    let head = match r.status.as_str() {
        "clean" => format!("clean, day {} of {}", g.days_clean, g.required),
        "dirty" => format!("{} unexplained difference{}, counter back to 0", r.unexplained, if r.unexplained == 1 { "" } else { "s" }),
        _ => "incomplete day, counter back to 0".to_string(),
    };
    let _ = writeln!(s, "**AtomicDB v2 shadow, {}**: {head}", r.day);
    let src: Vec<String> = r.positions_by_source.iter().map(|(k, v)| format!("{} {}", k.replace('_', " "), n(*v))).collect();
    let _ = writeln!(
        s,
        "Compared {} positions ({}) and {} API answers over {} passes.",
        n(r.positions),
        src.join(", "),
        n(r.bodies_compared),
        r.passes
    );
    let same = r.outcomes.get("same").copied().unwrap_or(0) + r.outcomes.get("caught_up").copied().unwrap_or(0);
    let classes: Vec<String> = r.by_class.iter().map(|(c, k)| format!("{} {}", class_title(c), n(*k))).collect();
    let _ = write!(s, "Identical: {}. Expected differences: {}", n(same), n(r.settled_explained));
    if !classes.is_empty() {
        let _ = write!(s, " ({})", classes.join(", "));
    }
    let _ = writeln!(s, ". Still moving: {}.", n(r.outcomes.get("moving").copied().unwrap_or(0)));
    if r.status == "incomplete" {
        let _ = writeln!(
            s,
            "Not enough was compared: {} conclusive positions over {} passes (needs {} over {}).",
            n(r.conclusive),
            r.passes,
            n(r.thresholds.0),
            r.thresholds.1
        );
    }
    for c in r.unexplained_cases.iter().take(5) {
        let what: Vec<String> =
            c.fields.iter().filter(|f| f.class == UNEXPLAINED).take(3).map(|f| format!("{} {}", f.what, f.field)).collect();
        let _ = writeln!(s, "- `{}`: {}", &c.key[..c.key.len().min(16)], what.join(", "));
    }
    if r.unexplained_cases.len() > 5 {
        let _ = writeln!(s, "- and {} more", r.unexplained_cases.len() - 5);
    }
    if let Some(m) = r.behind_jobs_max {
        let _ = writeln!(s, "v2 was at most {m} ingest jobs behind v1.");
    }
    if let Some(l) = link {
        let _ = writeln!(s, "{l}");
    }
    let mut out = s.trim_end().to_string();
    if out.chars().count() > 1900 {
        out = out.chars().take(1890).collect::<String>() + "\n...";
    }
    out
}

/// Write `reports/day-<day>.{json,md}`, `reports/discord-<day>.txt` and
/// `gate.json`; returns the gate.
pub fn write(out: &Path, r: &DayReport, link: Option<&str>) -> Result<Gate, String> {
    let dir = reports_dir(out);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let put = |p: PathBuf, text: String| std::fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()));
    put(dir.join(format!("day-{}.json", r.day)), serde_json::to_string_pretty(r).unwrap())?;
    let g = gate(&reported_days(out));
    put(dir.join(format!("day-{}.md", r.day)), markdown(r, &g))?;
    put(dir.join(format!("discord-{}.txt", r.day)), discord(r, &g, link))?;
    put(out.join("gate.json"), serde_json::to_string_pretty(&g).unwrap())?;
    Ok(g)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn days(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn the_counter() {
        let g = gate(&days(&[("2026-12-01", "clean"), ("2026-12-02", "clean"), ("2026-12-03", "clean")]));
        assert_eq!((g.days_clean, g.since.as_deref(), g.passed), (3, Some("2026-12-01"), false));
        let g = gate(&days(&[("2026-12-01", "clean"), ("2026-12-02", "dirty"), ("2026-12-03", "clean")]));
        assert_eq!(g.days_clean, 1);
        let g = gate(&days(&[("2026-12-01", "clean"), ("2026-12-02", "incomplete")]));
        assert_eq!(g.days_clean, 0);
        // a missing day breaks the run
        let g = gate(&days(&[("2026-12-01", "clean"), ("2026-12-03", "clean")]));
        assert_eq!(g.days_clean, 1);
        // across a month end
        let v: Vec<(String, String)> = (0..14).map(|i| (crate::obs::day_of((20_780 + i) * 86_400), "clean".to_string())).collect();
        assert!(v[0].0.ends_with("-11-23") && v.iter().any(|d| d.0.ends_with("-12-01")), "{v:?}");
        let g = gate(&v);
        assert_eq!((g.days_clean, g.passed), (14, true));
        assert_eq!(gate(&[]).days_clean, 0);
    }

    #[test]
    fn numbers_print_with_separators() {
        assert_eq!(n(0), "0");
        assert_eq!(n(999), "999");
        assert_eq!(n(1000), "1,000");
        assert_eq!(n(1234567), "1,234,567");
    }
}
