//! AtomicDB v2 stage (a): landing a search.
//!
//! Phase 3 of `docs/atomicdb/v2-plan.md`, steps 3, 4 and 9 of
//! `rules-spec.md` section 16: landing a pass (EXP-2.1..2.7), the arbiter
//! budget and the absorption it causes (EXP-5.1, EXP-5.2), the landing record
//! (EXP-6.1), claims (CLM-1..CLM-3) and the click and view doors (POS-3) as
//! inputs of the log.  Contract and measurements: `docs/landing.md`.
//!
//! The work splits the way the plan wants it (section 3.1):
//!
//! - [`prepare::prepare`] (any thread, before the writer, pure): parse the
//!   submit ([`payload`]), check the stored FEN with `pf::validate_fen`,
//!   normalise the lines (SB-6), run the movegen of the expansion, the mate
//!   proofs and TB checks (`av2_prepare::route::route_landing`, D1 step
//!   budgets).
//! - [`apply::land`] (the writer, inside a batch): `ingest_analysis` on the
//!   overlay: expansion, the line loop (claims, then the closure doors of
//!   `av2-closure`: MPV-2.6/2.7/2.8/3.1/4.1, MPV-5), visits,
//!   nodes, pass history, showcase, own eval and best move, the landing
//!   record.  Its only movegen is the closure doors' walk of a witness line
//!   (`av2_closure::chain`, MPV-5).  The climb is the caller's
//!   (`av2_rules::climb::climb` with [`landing::Landing`]'s seeds), so is the
//!   queue's side (absorption, revival).

pub mod apply;
pub mod claims;
pub mod landing;
pub mod line;
pub mod link;
pub mod payload;
pub mod prepare;
pub mod showcase;
pub mod time;
pub mod v1job;
pub mod verify;

pub use apply::{LandEnv, LandOutcome, land};
pub use av2_prepare::mate::PreparedLine;
pub use claims::ClaimMode;
pub use landing::Landing;
pub use payload::{Search, TaskContext};
pub use prepare::{PrepareCtx, PreparedLanding, ProofBudget, TbPlan, prepare};
