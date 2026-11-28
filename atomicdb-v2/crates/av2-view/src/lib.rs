//! AtomicDB v2 read side: the values served but not stored (rules-spec
//! section 11, VIEW), as one pure library over a graph reader, for the
//! website (`av2-web`) and the public API alike.
//!
//! - [`moves`]: VIEW-2.1 the move table (`views._child_moves`), VIEW-2.2 the
//!   header's move and the arrow (`_header_move`, `_arrow_move`)
//! - [`lines`]: VIEW-3.1 `ingest.line_moves`, rows valued on the visitor's
//!   route, with the returning path and its exit (D1 counted budgets)
//! - [`query`]: the bodies of `api/query`, `api/principal-variations`,
//!   `api/backed-source` (VIEW-1.1 one number per node, VIEW-2 sign flips)
//! - [`api`]: those endpoints by path and query string: status and body
//! - [`fen`]: the public FEN parser, `_parse_public_fen`
//! - [`json`]: JSON as Django's `JsonResponse` writes it, byte for byte
//! - [`source`]: what a caller plugs in (graph, searched budgets, openings)
//!
//! Nothing here writes.  Checked against v1's recorded answers by
//! `tests/api_golden.rs` (the api-golden fixture of 28-Nov-2026).

pub mod api;
pub mod fen;
pub mod json;
pub mod lines;
pub mod moves;
pub mod query;
pub mod source;
