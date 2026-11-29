# Vendored Fairy-Stockfish

These are the C++ sources of the `pyffish` that AtomicDB v1 runs, so that v2
asks the very same movegen (plan section 6, "Rules of chess").

- Repository: https://github.com/Belzedar94/KOTH-Stockfish (the owner's fork
  of Fairy-Stockfish, renamed from `Belzedar94/Fairy-Stockfish`).
- Commit: `b523fd1d9cb93cf7a151cb9bebe03001dcdd640c`, branch
  `pyffish-variant-cache` (PR #102, "pyffish: skip rebuilding the variant
  tables on every call"), on top of `f69f4878d4996737f1578285fdd4420cbdf786c5`
  (branch `pyffish-0.0.89`, the "Bump versions (#1000)" commit that PyPI's
  `pyffish==0.0.89` is built from).  The patch touches `src/pyffish.cpp` only.
- Production (checked read-only on 28-Nov-2026): `/opt/openbench/.venv` runs
  `pyffish 0.0.89+variantcache` built from that commit
  (`/root/pyffish-wheels/pyffish-0.0.89+variantcache-cp312-cp312-linux_x86_64.whl`,
  sha256 `3f62111a...6a16`; banner `Fairy-Stockfish 231126 LB`).
- Copied: `src/*.cpp`, `src/*.h` and the `syzygy/`, `nnue/`, `incbin/`
  subdirectories, unchanged, except `main.cpp`, `pyffish.cpp` and
  `ffishjs.cpp` (the Python and JavaScript bindings and the UCI entry point,
  replaced here by `../shim/av2fsf.cpp`), plus `Copying.txt` (GPL-3.0) and
  `AUTHORS`.
- Build flags: pyffish's `setup.py` (C++17, `LARGEBOARDS ALLVARS
  PRECOMPUTED_MAGICS NNUE_EMBEDDING_OFF IS_64BIT`) plus Python's `NDEBUG` and,
  with gcc/clang, `-fwrapv`.  See `../build.rs`.
- `NO_THREADS` (upstream's own switch for its JavaScript build) is defined
  too: it is read in two places, both in `Position::do_move`, and removes the
  bump of the thread's node counter (one cache line every calling thread
  wrote on every move) and a prefetch of its material table.  Neither
  changes an answer.

## The one local change (29-Nov-2026)

`src/position.cpp` parses a FEN with `FenIn` instead of `std::istringstream`
(`Position::set`) and writes one with `FenOut` instead of `std::ostringstream`
(`Position::fen`); both classes are in `src/av2_fenio.h` (new file, not
upstream).  Three lines change in `position.cpp` (an include and the two
declarations), each marked `AtomicDB v2`.

Why: with the Microsoft C++ library every stream construction and every
formatted number or whitespace skip takes the process-wide locale lock, and
`Position::set` / `fen` run once per position the shim is asked about, so
threads serialised on it (8 threads proved mates slower than 1).  The classes
do exactly what the streams did for the operations `position.cpp` uses,
failure states included (see the header).  Evidence that nothing changed:
`examples/equiv.rs` against v1's pyffish outputs (90,137 positions, 2,053,979
children, 0 differences) and `examples/fen_dump.rs`, the old and the new
build on the same fuzzed inputs that pass the gates (74,987 inputs over three
seeds, identical output files).  `docs/proofs-perf.md` has the numbers.

When updating to a new upstream commit, re-apply these three lines (or drop
them and accept the lock).

To update: check out the new commit, copy the same files over, rerun the
equivalence check against the pyffish production runs (`tools/golden.py`,
`examples/equiv.rs`) and record the result in the PR.
