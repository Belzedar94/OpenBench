//! AtomicDB v2: the Alice Atomic fun side quest (v1 `atomicdb/funquests/`).
//!
//! - [`rules`]: the rules (a port of `alice_atomic.py`), checked against
//!   v1's shared vectors and perft counts.
//! - [`game`]: the games between two people (`views.py`'s API) as pure
//!   decisions over the `AliceGame` rows, and v1's JSON answers.
//!
//! The writer keeps the rows (`av2-server`, `alice.rs`); the website
//! (`av2-web`) serves the page and the API.  Nothing here reads or writes the
//! analysis tree.

pub mod game;
pub mod json;
pub mod rules;
pub mod sha1;

pub use game::{Answer, Game, Games, Request};
