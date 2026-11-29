//! AtomicDB v2: the move-tree map (v1 `atomicdb/conquest_map.py`), as a
//! pure library over the store's graph reader.
//!
//! - [`build`]: `bounded_database_rows` over [`build::MapSource`] (the
//!   graph, plus v1's stored priority and the open tasks) and
//!   `build_snapshot_data`: the bounded, cycle-safe display tree with its
//!   post-order aggregates, sealed with v1's content identity
//! - [`snapshot`]: the `atomicdb.map.snapshot.v1` artifact: canonical JSON,
//!   identity, `validate_snapshot`, bounded gzip read, atomic publication
//! - [`render`]: `render_map`, the body of `api/map/v1`
//! - [`api`]: `map_api`: query validation, ETag, 304, gzip, errors
//! - [`canon`]: the map's canonical JSON (`sort_keys`, compact, UTF-8)
//!
//! A snapshot built here from the rows v1 reads is byte-identical to v1's
//! (same identity), and a render of v1's published artifact is
//! byte-identical to v1's answer: `tests/build_golden.rs` and
//! `tests/render_golden.rs`.  Nothing here writes to the store.

pub mod api;
pub mod build;
pub mod canon;
pub mod render;
pub mod snapshot;

pub use build::{BuildOptions, EdgeRow, MapSource, PositionRow, Projection, TaskState, build_from_source, build_snapshot_data};
pub use render::{MapCatalog, MapOpenings, Weight, render_map};
pub use snapshot::{Key32, Snapshot, SnapshotError};
