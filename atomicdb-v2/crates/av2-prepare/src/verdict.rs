//! SOL-2.1 steps 1-2: the verification `apply_solve_result` runs outside its
//! transaction, as a preparer.  The result travels with the submit input:
//! the queue's `SolveVerdict` takes `verified` and `reason`, the task row
//! [`TaskFields`], and the writer half (`av2_closure::solve`) the
//! [`Verification`].

use crate::container::{MAX_TEXT_BYTES, decompress};
use crate::solve::{self, Report};
use crate::survive::{self, SurvivalLimits};
use serde_json::Value;

/// What the preparers established about a submission
/// (`av2_closure::solve::Verification` is this type).
#[derive(Clone, Debug, PartialEq)]
pub enum Verification {
    /// A `PROVED` whose SOLVE certificate replayed (SOL-1).
    Proof(Report),
    /// A `DISPROVED_WHITE_WIN` whose survival certificate verified (SOL-3):
    /// its report as v1 builds it (`result`, `root`, `entry_clock`,
    /// `root_tau`, `states`, `edges`, `reachable`, `zeroing_edges`,
    /// `terminal_exits`, `max_tau`, `positions`, `verifier`, ...).
    Survival(Value),
    /// A `PROVED` or `DISPROVED_WHITE_WIN` that did not verify, or came
    /// without a certificate: v1's reason string.
    Rejected(String),
    /// `DISPROVED` or `UNKNOWN`: nothing to verify.
    None,
}

/// The `SolveTask` columns v1 writes for a submission (steps 4-5; the blob
/// itself is the caller's, stored when `verified`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFields {
    pub verified: bool,
    pub reject_reason: String,
    pub certificate_bytes: u64,
    pub certificate_nodes: u64,
    pub certificate_format: String,
    pub survival_tau: Option<i64>,
    pub survival_states: Option<u64>,
}

/// The preparer's answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Prepared {
    pub verification: Verification,
    /// `len(certificate_blob)` (0 without one).
    pub certificate_bytes: usize,
    /// `verify_seconds` (telemetry only: the event's `seconds`; measured
    /// here and logged with the input, never read by a rule).
    pub verify_seconds: f64,
}

impl Prepared {
    pub fn verified(&self) -> bool {
        matches!(self.verification, Verification::Proof(_) | Verification::Survival(_))
    }

    /// A `PROVED`/survival claim the server refused (the task goes FAILED,
    /// `SOLVE_REJECTED`, the tree is not touched).
    pub fn rejected(&self) -> Option<&str> {
        match &self.verification {
            Verification::Rejected(r) => Some(r),
            _ => None,
        }
    }

    pub fn task_fields(&self) -> TaskFields {
        let mut t = TaskFields {
            verified: false,
            reject_reason: String::new(),
            certificate_bytes: 0,
            certificate_nodes: 0,
            certificate_format: String::new(),
            survival_tau: None,
            survival_states: None,
        };
        match &self.verification {
            Verification::Rejected(r) => t.reject_reason = r.chars().take(2000).collect(),
            Verification::Proof(r) => {
                t.verified = true;
                t.certificate_bytes = self.certificate_bytes as u64;
                t.certificate_nodes = r.nodes;
                t.certificate_format = solve::CERTIFICATE_FORMAT.into();
            }
            Verification::Survival(r) => {
                t.verified = true;
                t.certificate_bytes = self.certificate_bytes as u64;
                t.certificate_nodes = r["states"].as_u64().unwrap_or(0);
                t.certificate_format = survive::CERTIFICATE_FORMAT.into();
                t.survival_tau = r["root_tau"].as_i64();
                t.survival_states = r["states"].as_u64();
            }
            Verification::None => {}
        }
        t
    }
}

/// SOL-2.1 steps 1-2: verify a submission against the task's position and
/// goal.  `native_present` only labels a survival report (SOL-3.3).
pub fn prepare_solve(outcome: &str, blob: Option<&[u8]>, root_fen: &str, goal: &str, native_present: bool) -> Prepared {
    // `certificate_blob=blob or None`: an empty upload is no certificate.
    let blob = blob.filter(|b| !b.is_empty());
    let survival = outcome == "DISPROVED_WHITE_WIN";
    let mut p = Prepared { verification: Verification::None, certificate_bytes: blob.map(|b| b.len()).unwrap_or(0), verify_seconds: 0.0 };
    if outcome != "PROVED" && !survival {
        return p;
    }
    let Some(blob) = blob else {
        p.verification = Verification::Rejected(format!("{outcome} without a certificate"));
        return p;
    };
    let started = std::time::Instant::now();
    let result = decompress(Some(blob), MAX_TEXT_BYTES).and_then(|text| {
        if survival {
            survive::verify_certificate_auto(&text, Some(root_fen), native_present, SurvivalLimits::default())
                .map(|r| Verification::Survival(serde_json::to_value(r).expect("a report serialises")))
        } else {
            solve::verify(&text, Some(root_fen), Some(goal), solve::MAX_NODES, solve::MAX_DEPTH, solve::MAX_FANOUT).map(Verification::Proof)
        }
    });
    p.verify_seconds = started.elapsed().as_secs_f64();
    p.verification = match result {
        Ok(v) => v,
        Err(e) => Verification::Rejected(e.reason()),
    };
    p
}
