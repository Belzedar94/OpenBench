//! AtomicDB v2 operations (docs/ops.md).
//!
//! - [`rollback`]: the worker payloads v2 accepted after the cut-over, read
//!   back from the log and the archive, as the input of v1's
//!   `manage.py atomicdb_v2_replay` (plan section 8, step 6).
//! - [`verify`]: open a restored copy (recovery replays its log), scrub it,
//!   count it, optionally digest it: the restore drill's verdict.
//! - [`inject`]: rehearsals only: commit hand-written facts and positions to
//!   a stopped store, so that the rollback can be rehearsed before v2's
//!   worker protocol exists.

pub mod inject;
pub mod rollback;
pub mod verify;

/// The segment directories of a store, oldest facts first.
pub fn fact_dirs(store: &std::path::Path) -> Vec<std::path::PathBuf> {
    av2_server::explain::fact_dirs(store)
}

/// Walk every frame of `dirs` once, in sequence order (a frame present both
/// in `archive/` and `log/` is visited once).
pub fn frames(dirs: &[std::path::PathBuf], mut f: impl FnMut(av2_store::log::Frame<'_>) -> Result<(), String>) -> Result<u64, String> {
    let mut last = 0u64;
    let mut n = 0u64;
    for d in dirs {
        let mut err = None;
        av2_store::log::for_each_frame(d, |_, fr| {
            if fr.seq > last && err.is_none() {
                last = fr.seq;
                n += 1;
                if let Err(e) = f(fr) {
                    err = Some(e);
                }
            }
            Ok(())
        })
        .map_err(|e| format!("{}: {e}", d.display()))?;
        if let Some(e) = err {
            return Err(e);
        }
    }
    Ok(n)
}
