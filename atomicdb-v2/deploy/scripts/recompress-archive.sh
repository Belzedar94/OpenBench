#!/usr/bin/env bash
# Recompress the facts archive in place (docs/store.md, "archive").
#
# The writer packs each released segment with a pure-Rust encoder (about zstd
# level 1).  The zstd tool at level 12 halves the files, and the service reads
# them as before: its decoder takes windows up to 100 MiB, and the window here
# is at most 64 MiB (--long=26).
#
# One segment at a time: decompress, recompress to a work file outside the
# archive, decompress that again and compare the sha256 of the contents, fsync,
# and only then rename it over the original.  A segment that fails any step
# keeps its original.  Finished names go to a list, so a run can stop at any
# point and the next one continues; losing the list only repeats work.
#
#   recompress-archive.sh ARCHIVE_DIR WORK_DIR [--jobs N] [--until HH:MM] [--max N]
#
# WORK_DIR must be on the same filesystem as ARCHIVE_DIR.  --until is UTC.
set -euo pipefail
arch=${1:?archive directory}; work=${2:?work directory}; shift 2
jobs=1; until=""; max=0
while [ $# -gt 0 ]; do
  case "$1" in
    --jobs) jobs=$2; shift 2 ;;
    --until) until=$2; shift 2 ;;
    --max) max=$2; shift 2 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
done
[ -d "$arch" ] || { echo "$arch is not a directory" >&2; exit 2; }
mkdir -p "$work"
[ "$(stat -c %d "$arch")" = "$(stat -c %d "$work")" ] || { echo "$work is on another filesystem" >&2; exit 2; }
exec 9>"$work/lock"
flock -n 9 || { echo "another run is active" >&2; exit 1; }
rm -f "$work"/*.part "$work"/*.raw
# The decompressed copy goes to memory: on disk it would push the graph's
# pages out of the page cache, segment after segment.
rawdir=$(mktemp -d /dev/shm/av2-recompress.XXXXXX)
trap 'rm -rf "$rawdir"' EXIT
list="$work/done.list"; touch "$list"
stop=0
if [ -n "$until" ]; then
  stop=$(date -u -d "$until" +%s)
  [ "$stop" -gt "$(date +%s)" ] || stop=$((stop + 86400))
fi

one() {
  local f=$1 src="$arch/$1" raw="$rawdir/$1.raw" out="$work/$1.part" a b before after
  if [ "$stop" != 0 ] && [ "$(date +%s)" -ge "$stop" ]; then return 0; fi
  before=$(stat -c %s "$src")
  # A real file as input: zstd then knows the size and fits the window to it.
  if ! zstd -q -d -f "$src" -o "$raw" || ! zstd -q -f -12 --long=26 "$raw" -o "$out"; then
    echo "FAILED $f"; rm -f "$raw" "$out"; return 0
  fi
  a=$(sha256sum < "$raw"); b=$(zstd -q -d -c --long=26 "$out" | sha256sum); rm -f "$raw"
  after=$(stat -c %s "$out")
  if [ "$a" != "$b" ]; then echo "MISMATCH $f"; rm -f "$out"; return 0; fi
  if [ "$after" -lt "$before" ]; then
    chown --reference="$src" "$out"; chmod --reference="$src" "$out"
    sync "$out"; mv -f "$out" "$src"
  else
    rm -f "$out"; after=$before
  fi
  echo "$f" >> "$list"
  echo "ok $before $after"
}
export -f one; export arch work rawdir list stop

# Not the newest files: a segment being written now is left for the next run.
todo=$(find "$arch" -maxdepth 1 -name '*.seg.zst' -mmin +10 -printf '%f\n' | sort | grep -v -x -F -f "$list" || true)
[ "$max" = 0 ] || todo=$(head -n "$max" <<< "$todo")
[ -n "$todo" ] || { echo "nothing to do"; exit 0; }
xargs -P "$jobs" -I{} nice -n 19 ionice -c3 bash -c 'one "$1"' _ {} <<< "$todo" | tee "$work/last.log" \
  | awk '/^ok/ {n++; b+=$2; a+=$3} !/^ok/ {print; bad++} END {printf "recompressed %d segments: %.2f GB -> %.2f GB, %d failed\n", n, b/1e9, a/1e9, bad}'
sync "$arch"
