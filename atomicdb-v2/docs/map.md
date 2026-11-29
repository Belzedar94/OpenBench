# The move-tree map (`api/map/v1`) in v2

Crate `av2-map`, a port of v1's `atomicdb/conquest_map.py` (and the build
half of `build_conquest_map`). Wired into `av2-server` as
`api::map::MapService` (flags `--map-snapshot PATH [--map-build-at HH:MM]`).

## What it is

v1 never renders the map from the live tree. A daily job (05:30 UTC) reads a
bounded slice of the tree outward from the start position, builds a display
tree, and publishes it as a gzip JSON artifact whose identity is the SHA-256
of its canonical JSON. The API renders views of that artifact. v2 keeps the
same design and the same artifact format:

| v1 | av2-map |
|---|---|
| `bounded_database_rows` (best-first by `nodes_invested`, ties by discovery depth then key, a parent's children all or none, stop at the first overflow) | `build::bounded_rows` over `MapSource` (the store's `GraphRead`, v1's stored priority, open task counts) |
| `build_snapshot_data` (BFS depth, stable or lowest-regret display parent, post-order aggregates) | `build::build_snapshot_data` |
| `seal_snapshot`, `validate_snapshot`, `read_snapshot`, `publish_snapshot` | `snapshot::Snapshot::{seal, validate, read_artifact, publish}` |
| `render_map` | `render::render_map` |
| `map_api` (checks, ETag, 304, gzip, errors) | `api::map_api` (pure), `MapService::answer` in the server |
| `_canonical_json` | `canon` |

The in-memory snapshot is a vector of nodes with index links; it reads v1's
artifacts (23 or 24 metric columns) and writes the same bytes.

## Determinism

Every order v1 uses is a total order on content: UCI text, then the 64-hex
position key, the budget is a count of positions. Nothing depends on a clock
except the `generated_at` the caller passes (D1 has nothing to replace: the
only wall-clock limits in v1 are the Postgres statement timeout and the
shared-cache lock, which v2 does not have). Ties are already by key, which
is what makes the v2 build byte-identical to v1's; D3 (ties by id) is not
applied here because it would change the published bytes.

## Checked against v1

- `tests/render_golden.rs`: every recorded GET of `api/map/v1` in
  `tests/golden/v1-20261128` (11 renders, 8 refusals), **19/19
  byte-identical** (body, ETag, cache headers), rendered from
  `map-render-fixture.json.gz`: the 1,538 nodes of production artifact
  `cbbce903...` (599,966 positions) those renders read, cut by
  `tools/golden/extract_map_fixture.py` after v1's own `render_map` re-produced
  every recorded body from the full artifact.
- `tests/build_golden.rs`: v1's `bounded_database_rows` +
  `build_snapshot_data` on 1,032 real positions with varied values
  (`tools/golden/export_map_build.py`, `map-build-expected.jsonl.gz`), seven
  budgets and one rebuild against a prior with flipped display parents:
  **8/8 identities equal to v1's**, full bytes compared for two of them. The
  rows go through a real av2-store.
- The full production artifact authenticates in v2: the canonical
  re-serialisation of its ~350 MB of JSON hashes to its own id.
- `tests/projection.rs`: the portable tests of `test_conquest_map.py`,
  `test_conquest_map_cache.py::BoundedBuildTests` and the two map tests of
  `test_headline_value.py` (plus the map line of the "one number" test).

## Numbers (tower, release, single thread)

On the production artifact of 28-Nov-2026 (599,966 positions, 97 MB gzip):

| | |
|---|---|
| read + parse + validate + authenticate | 4.7 s warm (8.7 s cold file cache); v1 took tens of seconds per gunicorn worker |
| identity alone (canonical re-serialisation + SHA-256) | 1.0 s |
| render + canonical JSON, page views (limit 600, depth 16) | 4.8 to 8.2 ms, bodies ~740 KB |
| render, 20 first moves as root | p50 4.8 ms, p99 5.7 ms |
| render, 500 roots spread over the snapshot | p50 0.29 ms, p99 0.86 ms |
| peak working set, artifact loaded (incl. the raw text while parsing) | 1.1 GB |
| build from a store of the same 600k positions, prior given (SAN reused) | 7.6 s |
| build, no prior (SAN by the movegen, 600k calls) | 11.2 s |
| publish (validate, gzip 6, fsync, rename) | 10.4 s, 92 MB |

`cargo run --release -p av2-map --example map_bench -- <artifact> <catalogue> <scratch> [build]`.

## Priority and the "historical" count

A position counts as historical (a tombstone, not frontier) when its
scheduler priority is at or below `HISTORICAL_PRIORITY_CUTOFF` (v1's
`DEAD / 2`). Coordinator decision of 29-Nov: v2 keeps reading v1's stored
priority (`v1prio.col` through `av2_queue::env::V1Priority`, as the server's
`--map-build-at` does) until computed priority is switched on
(`QueueConfig::computed_priority`). At that switch the selector provides a
tombstone flag through `MapSource::priority`: a value at or below the cutoff
for a tombstone, above it otherwise (`docs/queue.md` 7.1).

## Not ported (v1 infrastructure)

The process cache keyed by inode/ctime and the shared Redis response cache
with its lock and waiters: the server keeps the loaded snapshot (reloaded
when the file's size or mtime change, a corrupt file stays a 503 until it
changes) and up to 64 rendered views per snapshot. Python's `int()` accepts
Unicode digits in `limit`/`depth`; `api::py_int` accepts ASCII ones only.
