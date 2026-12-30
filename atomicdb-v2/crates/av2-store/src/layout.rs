//! File layout of `graph/`: which files exist, their strides and the control
//! block.  See `docs/store.md` for the rationale.

use av2_model::fen::FEN_SIZE;
use av2_model::record::{CORE_SIZE, EXT_SIZE};

/// Magic at the start of `ctl`: "AV2GRAPH".
pub const MAGIC: u64 = 0x4850_4152_4732_5641;
/// Format version of the files in `graph/`.  Bump on any layout change.
/// 4: the ext record grew to 72 bytes (the queue's two ladder fields).
/// 5: 80 bytes (`searched_exact`, the exact searched budget).
/// 6: claims on edges (D4): `claim.arena`, the core's `claims` pointer
/// (bytes 27..32, zero before), the claim tail and the claim mode in `ctl`.
/// A format-5 graph is a format-6 graph without claims: it is opened as it
/// is and becomes format 6 with the first frame that writes a claim or
/// switches the mode (`FORMAT_NO_CLAIMS`); older formats are upgraded to 5.
pub const FORMAT_VERSION: u64 = 6;
/// The ext layout's format, read as a format-6 graph without claims.
pub const FORMAT_NO_CLAIMS: u64 = 5;
/// 7: a format 5 or 6 graph with packed blobs (`blobcodec`).  It becomes 7
/// with the first frame that writes one (`Config::pack_blobs`), so that a
/// build that cannot read them refuses the graph instead of missing text.
pub const FORMAT_PACKED: u64 = 7;

pub type FileId = u8;
pub const F_CTL: FileId = 0;
pub const F_CORE: FileId = 1;
pub const F_EXT: FileId = 2;
pub const F_OUT: FileId = 3;
pub const F_PARENT: FileId = 4;
pub const F_FEN: FileId = 5;
pub const F_OUT_ARENA: FileId = 6;
pub const F_INX_ARENA: FileId = 7;
pub const F_BLOB_ARENA: FileId = 8;
pub const F_KM_DIR: FileId = 9;
/// The key-map arena of the current generation lives in the slot of its
/// parity: even generations in `F_KM_ARENA`, odd ones in `F_KM_ARENA_ODD`.
/// While a compaction runs, the next generation fills the other slot.
pub const F_KM_ARENA: FileId = 10;
pub const F_KM_ARENA_ODD: FileId = 11;
/// D4: claim blocks, append-only, `[count u16][capacity u16][move u16 + eval i16]*capacity`;
/// a block is rewritten in place while its claims fit its capacity.
pub const F_CLAIM_ARENA: FileId = 12;
pub const NFILES: usize = 13;

/// The file slot of arena generation `generation`.
#[inline]
pub fn arena_slot(generation: u64) -> FileId {
    if generation.is_multiple_of(2) { F_KM_ARENA } else { F_KM_ARENA_ODD }
}
/// Bit 63 of a directory entry's region: the region lives in the odd slot.
pub const REGION_ODD: u64 = 1 << 63;
/// Not a file: the logical redo record of a key-map shard rebuild (see
/// `batch::rebuild_region`).  Offset = shard index, payload = region, slots.
pub const F_KM_REBUILD: FileId = 0x80;
/// Not a file: the logical record of a key-map insert (slot + filter bits)
/// into the even slot; `F_KM_INSERT_ODD` into the odd one.
pub const F_KM_INSERT: FileId = 0x81;
pub const F_KM_INSERT_ODD: FileId = 0x83;
/// Not a file: start of an incremental compaction into arena generation
/// `offset` (a new, empty file in that generation's slot).
pub const F_KM_MIGRATE_START: FileId = 0x82;
/// Not a file: one shard moved into the next generation (old region named,
/// new region given; replay copies it again).
pub const F_KM_MOVE: FileId = 0x84;
/// Not a file: end of the compaction: generation `offset` becomes current.
pub const F_KM_MIGRATE_END: FileId = 0x85;

/// File name of generation `generation` of the key-map arena.
pub fn arena_name(generation: u64) -> String {
    if generation == 0 { "keymap.arena".to_string() } else { format!("keymap.arena.{generation}") }
}

/// Generation of a key-map arena file name, if it is one.
pub fn arena_generation(name: &str) -> Option<u64> {
    if name == "keymap.arena" {
        return Some(0);
    }
    name.strip_prefix("keymap.arena.").and_then(|g| g.parse().ok())
}

pub const NAMES: [&str; NFILES] = [
    "ctl",
    "core.col",
    "ext.col",
    "out.col",
    "parent.col",
    "fen.col",
    "out.arena",
    "inx.arena",
    "blob.arena",
    "keymap.dir",
    "keymap.arena",
    "keymap.arena.1",
    "claim.arena",
];

/// Bytes per position in each per-position column.
pub const OUT_SIZE: usize = 5; // offset + 1 of the out block, 40 bits
pub const PARENT_SIZE: usize = 5; // parent id + 1, or LIST | cell
pub const EDGE_SIZE: usize = 7; // child 40 bits + move 16 bits
pub const INX_CELL: usize = 10; // parent 40 bits + next cell 40 bits
pub const BLOCK_HEADER: usize = 2; // edge count u16
pub const CLAIM_HEADER: usize = 4; // claim count u16 + capacity u16
pub const CLAIM_ENTRY: usize = 4; // move u16 + eval i16
/// Capacity of a new claim block holding `n` claims: room to grow, so that
/// the passes that follow rewrite it in place.
pub fn claim_capacity(n: usize) -> usize {
    n.next_power_of_two().max(4)
}
/// Marks a parent-column value as the head of a parent list (bit 39).
pub const PARENT_LIST: u64 = 1 << 39;

pub fn stride(f: FileId) -> usize {
    match f {
        F_CORE => CORE_SIZE,
        F_EXT => EXT_SIZE,
        F_OUT => OUT_SIZE,
        F_PARENT => PARENT_SIZE,
        F_FEN => FEN_SIZE,
        _ => 1,
    }
}

// ---- ctl: 4 KiB, u64 fields at fixed offsets.  Everything here except the
// constants written at creation is updated through redo records.
pub const CTL_SIZE: u64 = 4096;
pub const C_MAGIC: usize = 0;
pub const C_FORMAT: usize = 8;
pub const C_SHARD_BITS: usize = 16;
/// Positions (ids `0..n`).
pub const C_POSITIONS: usize = 24;
/// Ext records allocated.
pub const C_EXTS: usize = 32;
/// Bytes used in `out.arena`.
pub const C_OUT_TAIL: usize = 40;
/// Cells used in `inx.arena` (cell 0 is never used, so this starts at 1).
pub const C_INX_TAIL: usize = 48;
/// Bytes used in `blob.arena` (starts at 8 so that offset 0 means "none").
pub const C_BLOB_TAIL: usize = 56;
/// Bytes used in `keymap.arena`.
pub const C_KM_TAIL: usize = 64;
/// Bytes of `keymap.arena` in live shard regions (the rest is garbage left
/// by rebuilds, reclaimed by compaction).
pub const C_KM_LIVE: usize = 72;
/// The counters a batch rewrites, as one contiguous run.
pub const C_COUNTERS: usize = C_POSITIONS;
pub const C_COUNTERS_LEN: usize = 56;
/// Generation of the key-map arena file (written by compaction).
pub const C_KM_GEN: usize = 80;
/// While a compaction runs: bytes used and live in the next generation's
/// file, and the next shard to move + 1 (0 = no compaction running).
pub const C_KM_NEXT_TAIL: usize = 88;
pub const C_KM_NEXT_LIVE: usize = 96;
pub const C_KM_CURSOR: usize = 104;
/// Bytes used in `claim.arena` (format 5; zero before).
pub const C_CLAIM_TAIL: usize = 112;
/// The claim mode (D4): 0 = v1 (the claim is the child's `eval_cp`), 1 =
/// claims on edges.  `GraphRead::claims_on_edges` reads it.
pub const C_CLAIM_MODE: usize = 120;
/// How many positions opened less how many closed, in every batch since the
/// field exists (30-Dec-2026; wrapping).  Only the difference between two
/// readings means something: the field starts at zero in a graph that already
/// has positions, and a release without it leaves it alone.
pub const C_OPEN: usize = 128;
/// Bytes of shard regions moved per commit by a running compaction (at
/// least one shard): about 0.4 ms of copying on the tower.
pub const MOVE_BUDGET: u64 = 1 << 20;

// ---- key map
/// Bytes per key-map slot: 96-bit fingerprint + id+1 in 40 bits.
pub const SLOT: usize = 17;
/// Bytes per directory entry: region offset u64, slots u32, count u32.
pub const DIR_ENTRY: usize = 16;
/// A shard is regrown (doubled) before its load passes this.
pub const MAX_LOAD_NUM: u64 = 3;
pub const MAX_LOAD_DEN: u64 = 4;
/// Load a shard is built at by the bulk loader (dense: the graph is loaded once).
pub const BUILD_LOAD: f64 = 0.6;
/// Load a shard is rebuilt at when an insert pushes it past the maximum
/// (doubling: the amortised cost of a rebuild stays constant per insert).
pub const REBUILD_LOAD: f64 = 0.375;
pub const MIN_SLOTS: u64 = 16;
/// Bloom filter: bits per entry at the maximal load, 6 probes in one 64-byte block.
pub const FILTER_BITS_PER_KEY: u64 = 10;
pub const FILTER_PROBES: u32 = 6;

/// Filter blocks of a shard with `slots` slots.
pub fn filter_blocks(slots: u64) -> u64 {
    (slots * MAX_LOAD_NUM / MAX_LOAD_DEN * FILTER_BITS_PER_KEY).div_ceil(512).max(1)
}

/// Bytes of a shard region with `slots` slots: the filter, then the slots.
pub fn region_bytes(slots: u64) -> u64 {
    filter_blocks(slots) * 64 + slots * SLOT as u64
}

/// Granularity of file growth (also the Windows allocation granularity).
pub const GROW_ALIGN: u64 = 64 << 10;
/// Largest single growth of a column or arena file.
pub const MAX_GROW_STEP: u64 = 1 << 30;

/// Chunk size of the page-checksum manifest.
pub const CHUNK: u64 = 1 << 20;
