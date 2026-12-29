//! AtomicDB v2 shim: positions written as the rows of v1's tables, for the
//! tests and the fixtures of the pages and the API.
//!
//! - [`v1`]: a v1 `atomicdb_position` row <-> the v2 records, exact or an
//!   error naming the column;
//! - [`graph`]: `ShimGraph`, v1 rows loaded into the in-memory v2 graph,
//!   and the rows to write back after a call.

pub mod graph;
pub mod v1;

pub use graph::{Changes, EdgeRow, LoadIssue, ShimGraph};
