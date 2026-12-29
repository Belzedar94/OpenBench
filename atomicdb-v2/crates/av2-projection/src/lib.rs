//! AtomicDB v2: the relational projection (plan D7, sections 3.1 and 3.2).
//!
//! Everything relational v1 keeps in Postgres apart from the graph (task
//! history, events, provenance, names, votes, campaigns, backlog,
//! notifications, workers, contributors, snapshots) lives in `meta.sqlite`,
//! a view of the log:
//!
//! - [`Projector`] applies log frames to the database, idempotently, from
//!   a checkpoint (`applied_seq`, stored in the same transaction), and can
//!   lag or be rebuilt from `archive/` + `log/`.
//! - [`tail::LogTail`] reads frames from a sequence number on while the
//!   writer appends and the checkpointer archives.
//! - [`query::MetaReader`] is what the site and the API read: one helper
//!   per v1 function (leaderboards, clubs, contributor pages, queues,
//!   notifications, milestones, campaigns, names, backlog, snapshots).
//! - [`import`] loads v1's relational tables from the CSV export of a
//!   restored backup (`atomicdb-v2/sql/export.sql`).
//!
//! The model inventory (graph / projection / dropped, for every v1 model)
//! and the facts each table is fed from are in `docs/projection.md`.

pub mod closing;
pub mod compact;
pub mod import;
pub mod project;
pub mod query;
pub mod schema;
pub mod tail;

pub use project::{FnResolver, NoResolver, ProjError, Projector, Resolver, Stats, key_from_graph};
pub use query::MetaReader;
/// The SQLite crate the reader's `with` hands a connection of (av2-server's
/// maintenance jobs read `db_event` through it).
pub use rusqlite;
pub use tail::LogTail;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What one catch-up did.
#[derive(Clone, Copy, Debug, Default)]
pub struct CatchUp {
    pub frames: u64,
    pub facts: u64,
    pub transactions: u64,
    pub last_seq: u64,
    pub elapsed: Duration,
}

impl Projector {
    /// Apply every frame in `(applied_seq, upto]` the log holds, committing
    /// every `frames_per_tx` frames.  `upto` is the writer's applied (=
    /// durable) sequence number in the service, so that a frame written but
    /// not yet fsynced is never projected; a standalone tool passes
    /// `u64::MAX`.
    pub fn catch_up(&mut self, tail: &mut LogTail, upto: u64, frames_per_tx: usize) -> project::Result<CatchUp> {
        let t0 = Instant::now();
        let facts0 = self.stats.facts;
        let mut out = CatchUp::default();
        loop {
            let after = self.applied_seq();
            let r = tail.read(after, upto, frames_per_tx.max(1), |seq, facts| self.apply_frame_bytes(seq, facts).map(|_| ()));
            match r {
                Ok(n) => {
                    self.commit()?;
                    if n == 0 {
                        break;
                    }
                    out.frames += n as u64;
                    out.transactions += 1;
                }
                Err(e) => {
                    self.rollback()?;
                    return Err(e);
                }
            }
        }
        out.facts = self.stats.facts - facts0;
        out.last_seq = self.applied_seq();
        out.elapsed = t0.elapsed();
        Ok(out)
    }

    /// Tail the log until `stop` is set: catch up, sleep `poll`, repeat.
    /// `upto()` is read before every catch-up.  Errors are returned (the
    /// owner decides whether to retry, alert or rebuild).
    pub fn run(
        &mut self,
        tail: &mut LogTail,
        upto: &dyn Fn() -> u64,
        poll: Duration,
        frames_per_tx: usize,
        stop: &AtomicBool,
    ) -> project::Result<()> {
        while !stop.load(Ordering::Relaxed) {
            let c = self.catch_up(tail, upto(), frames_per_tx)?;
            if c.frames == 0 {
                std::thread::sleep(poll);
            }
        }
        Ok(())
    }
}
