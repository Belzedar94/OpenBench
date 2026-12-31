//! AtomicDB v2 operations (docs/ops.md): [`verify`] opens a restored copy
//! (recovery replays its log), scrubs it, counts it, optionally digests it:
//! the restore drill's verdict.

pub mod verify;

/// Open a store for reading by tools: no background checkpoint thread.
pub fn open_quiet(dir: &std::path::Path) -> Result<av2_store::Store, String> {
    av2_store::Store::open(dir, av2_store::Config { background_checkpoint: false, ..av2_store::Config::default() })
        .map_err(|e| format!("{}: {e}", dir.display()))
}
