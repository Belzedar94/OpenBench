//! AtomicDB v2 shadow (plan section 7.4; phase 6 gate: "14 days with zero
//! unexplained differences").
//!
//! v2 follows production by tailing v1's append-only tables (`av2-follow`).
//! This crate compares what the two hold and serve, position by position:
//!
//! - [`pass`]: one sampling pass (positions v1 touched and their parents,
//!   the main lines from the roots, a uniform sample, and whatever differed
//!   before), v1 read-only ([`v1`]: rows by key over `ssh psql`, the public
//!   API at two requests a second at most), v2 through any graph reader
//!   ([`v2`]); one [`obs::Attempt`] per position, appended to
//!   `obs/<day>.jsonl`;
//! - [`compare`]: field by field, with av2-shim's column normalisation and
//!   av2-compat's rules for the served answer;
//! - [`settle`]: a difference counts only once both sides held it still past
//!   v2's catch-up;
//! - [`classify`]: owner decisions (D1 to D4), documented deviations and
//!   listed entries (`tests/shadow/expected.json`) against unexplained;
//! - [`report`]: the nightly report (markdown, JSON, a Discord summary) and
//!   the days-clean counter;
//! - [`live`]: the pass on its own thread inside the follower's process;
//! - [`files`]: closed days compressed, raw detail kept for 14 days;
//! - [`fixture`]: the api-golden fixture as both sides, for development and
//!   the sample report.
//!
//! See `atomicdb-v2/docs/shadow.md`.

pub mod classify;
pub mod compare;
pub mod files;
pub mod fixture;
pub mod live;
pub mod obs;
pub mod pass;
pub mod report;
pub mod settle;
pub mod v1;
pub mod v2;
