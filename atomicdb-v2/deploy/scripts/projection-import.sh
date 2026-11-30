#!/usr/bin/env bash
# AtomicDB v2: v1's relational tables into the projection (meta.sqlite) at
# the cut-over, without a restored backup (docs/projection.md 7.1, docs/ops.md 8).
#
#   projection-import.sh bulk [--yes]          hours before the pause, on the LIVE v1
#   projection-import.sh status                the dry run: is the bulk ready? (cutover.sh preflight)
#   projection-import.sh refresh               a delta on the live v1 (moves the watermarks)
#   projection-import.sh refresh-until         refresh until one takes <= 60 s (cutover.sh, before the pause)
#   projection-import.sh delta --seq N [--dry-run]   IN the pause (cutover.sh), v1 quiescent
#   projection-import.sh install               the staged file -> AV2_META, before the writer starts
#   projection-import.sh check                 after the switch, v1 frozen: the big tables' counts
#
# bulk: sql/projection_bulk.sql in one REPEATABLE READ READ ONLY snapshot of
#   the live v1 (no graph table; the backend reniced and ioniced), into
#   $AV2_V1_EXPORT/bulk, then `av2-projection import` into the staged file
#   $AV2_PROJ_STAGED (not the live AV2_META).  ~12 min export + the import.
# delta: sql/projection_delta.sql from the bulk's watermarks (rows since a
#   margin before the bulk's snapshot, open tasks, unseen notifications, the
#   small tables whole, v1's exact counts) into $AV2_V1_EXPORT/delta-<stamp>,
#   then `av2-projection import-delta --seq N --counts` into the staged file:
#   one SQLite transaction, rolled back on any error or count mismatch
#   (--dry-run: always rolled back).  N is the follower's last frame: the
#   writer's projector continues after it.  A committed delta moves the
#   bulk's watermarks and open tasks to its own snapshot.
# refresh: the same delta on the live v1, committed with seq 0, just before
#   the pause: the final delta then carries minutes of changes, not hours
#   (its cost is one provenance probe per position closed since the
#   watermark, ~2,100 a minute).
# install: the current AV2_META (if any, e.g. left by a rehearsal) moves to
#   $AV2_CUTOVER_DIR/meta-before-<stamp>.sqlite; the staged file takes its place.
# check: v1's exact counts of dbevent, closureprovenance and the first
#   requests against AV2_META (`av2-projection verify`): events exactly up to
#   v1's last id, the other two at least v1's.  Only meaningful once v1 no
#   longer writes.
#
# Every step is idempotent: bulk replaces the previous bulk and staged file;
# a delta can be applied again (a second cut-over attempt) on the same staged
# file.  After an install the staged file is gone: run bulk again.
. "$(dirname "$0")/common.sh"
here=$(cd "$(dirname "$0")" && pwd)

AV2_HOME=${AV2_HOME:-/var/lib/atomicdb-v2}
AV2_V1_EXPORT=${AV2_V1_EXPORT:-$AV2_HOME/v1-export}
AV2_META=${AV2_META:-$AV2_HOME/meta.sqlite}
AV2_CUTOVER_DIR=${AV2_CUTOVER_DIR:-$AV2_HOME/cutover}
AV2_PROJ_STAGED=${AV2_PROJ_STAGED:-$AV2_HOME/meta.import.sqlite}
# The SQL files: next to deploy/ in the release, or the repository's sql/.
AV2_SQL=${AV2_SQL:-$(cd "$here/../.." && pwd)/sql}
# A bulk older than this is refused by `status` (the delta grows ~150k events
# and ~150k provenance rows an hour; 12 h is still under a minute).
AV2_PROJ_MAX_AGE_H=${AV2_PROJ_MAX_AGE_H:-12}
# Free space the bulk needs: ~12 GB of CSV + the staged file (~15 GB) + margin.
AV2_PROJ_MIN_FREE_GB=${AV2_PROJ_MIN_FREE_GB:-45}
bulk_dir="$AV2_V1_EXPORT/bulk"

# psql as postgres, from DIR (the \copy files land there), on FILE.
run_psql() {  # DIR FILE [extra psql args]
  local dir=$1 file=$2; shift 2
  if [ -n "${AV2_PSQL_FILE:-}" ]; then (cd "$dir" && "$AV2_PSQL_FILE" "$file" "$@"); return; fi
  (cd "$dir" && sudo -u postgres psql -d "${V1_DB:-atomicdb}" -X -q -v ON_ERROR_STOP=1 -f "$file" "$@")
}

# One value from v1, with a long timeout: only for `check` (v1 frozen).
v1_sql_long() {  # SQL
  if [ -n "${AV2_PSQL:-}" ]; then "$AV2_PSQL" "$1"; return; fi
  sudo -u postgres psql -d "${V1_DB:-atomicdb}" -AtqX -v ON_ERROR_STOP=1 \
    -c "SET statement_timeout = '600s'" -c "$1" | tail -n 1
}

projection_bin() {
  [ -x "$AV2_BIN/av2-projection" ] || die "$AV2_BIN/av2-projection missing (release older than this script?)"
  echo "$AV2_BIN/av2-projection"
}

# Lower the CPU and I/O priority of the backend serving APPLICATION_NAME as
# soon as it appears (the psql client itself is already niced).
renice_backend() {  # APPLICATION_NAME
  [ -n "${AV2_PSQL_FILE:-}" ] && return 0
  local pid="" i
  for i in $(seq 1 30); do
    pid=$(v1_sql "SELECT pid FROM pg_stat_activity WHERE application_name = '$1' LIMIT 1" 2>/dev/null || true)
    [ -n "$pid" ] && break
    sleep 1
  done
  if [ -n "$pid" ]; then
    renice -n 10 -p "$pid" >/dev/null 2>&1 || true
    ionice -c2 -n7 -p "$pid" 2>/dev/null || true
    log "backend $pid ($1): nice 10, ionice best-effort 7"
  fi
}

# A field of watermarks.csv.
wm() {  # FIELD
  python3 - "$bulk_dir/watermarks.csv" "$1" <<'EOF'
import csv, sys
row = next(csv.DictReader(open(sys.argv[1])))
v = row[sys.argv[2]]
assert v.isdigit(), (sys.argv[2], v)
print(v)
EOF
}

meta_get() {  # FILE NAME
  python3 - "$1" "$2" <<'EOF'
import sqlite3, sys
c = sqlite3.connect("file:%s?mode=ro" % sys.argv[1], uri=True)
r = c.execute("SELECT value FROM meta WHERE name = ?", (sys.argv[2],)).fetchone()
print(r[0] if r else "")
EOF
}

free_gb() { echo $(( $(df --output=avail -B1 "$1" | tail -n 1) / 1000000000 )); }

cmd=${1:-}; shift || true
seq_n=""; dry=0
while [ $# -gt 0 ]; do
  case "$1" in
    --yes) export AV2_YES=1; shift ;;
    --seq) seq_n=$2; shift 2 ;;
    --dry-run) dry=1; shift ;;
    *) die "unknown option $1" ;;
  esac
done

case "$cmd" in
# ------------------------------------------------------------ refresh-until
# cutover.sh, before the pause: refresh until one export takes at most
# AV2_PROJ_REFRESH_MS (default 60 s; at most 3 runs), so that the final
# delta covers about that much time plus the drain.
refresh-until)
  for i in 1 2 3; do
    "$here/projection-import.sh" refresh
    newest=$(find "$AV2_V1_EXPORT" -maxdepth 1 -name 'delta-*' -type d | sort | sed -n '$p')
    ms=$(json_get export_ms < "$newest/delta.json")
    log "refresh $i: export ${ms} ms"
    [ "$ms" -le "${AV2_PROJ_REFRESH_MS:-60000}" ] && break
  done
  ;;
# ---------------------------------------------------------------------- bulk
bulk)
  in_quiet_window && die "inside a quiet window ($AV2_QUIET_WINDOWS UTC): the bulk reads ~25 GB of v1's tables"
  [ -f "$AV2_SQL/projection_bulk.sql" ] || die "$AV2_SQL/projection_bulk.sql missing"
  bin=$(projection_bin)
  mkdir -p "$AV2_V1_EXPORT"
  [ "$(free_gb "$AV2_V1_EXPORT")" -ge "$AV2_PROJ_MIN_FREE_GB" ] || die "need $AV2_PROJ_MIN_FREE_GB GB free in $AV2_V1_EXPORT ($(free_gb "$AV2_V1_EXPORT") GB)"
  confirm "Export the projection's tables from the live v1 (read-only snapshot, ~12 min) and import them into $AV2_PROJ_STAGED?"
  part="$AV2_V1_EXPORT/bulk.partial"
  rm -rf "$part" "$AV2_PROJ_STAGED.partial" "$AV2_PROJ_STAGED.partial-wal" "$AV2_PROJ_STAGED.partial-shm"
  mkdir -p "$part"
  [ -n "${AV2_PSQL_FILE:-}" ] || chown postgres "$part"
  t0=$(date +%s)
  log "bulk export: $AV2_SQL/projection_bulk.sql -> $part"
  run_psql "$part" "$AV2_SQL/projection_bulk.sql" &
  psql_pid=$!
  renice -n 10 -p "$psql_pid" >/dev/null 2>&1 || true
  renice_backend av2-projection-bulk
  wait "$psql_pid" || die "bulk export failed (nothing replaced)"
  t1=$(date +%s)
  log "bulk export done in $((t1 - t0)) s: $(du -sh "$part" | cut -f1)"
  log "bulk import into $AV2_PROJ_STAGED.partial"
  nice -n 10 ionice -c2 -n7 "$bin" import --csv "$part" --db "$AV2_PROJ_STAGED.partial" --seq 0 | tee "$part/import.txt" ||
    die "bulk import failed (nothing replaced)"
  grep -q '^ROWS DIFFER' "$part/import.txt" && die "the bulk has duplicate keys (above): the delta's counts would fail; investigate"
  t2=$(date +%s)
  # Replace the previous bulk and staged file only now.
  rm -rf "$bulk_dir"
  mv "$part" "$bulk_dir"
  mv "$AV2_PROJ_STAGED.partial" "$AV2_PROJ_STAGED"
  rm -f "$AV2_PROJ_STAGED.partial-wal" "$AV2_PROJ_STAGED.partial-shm"
  python3 - "$bulk_dir/bulk.json" "$((t1 - t0))" "$((t2 - t1))" "$bulk_dir" "$AV2_PROJ_STAGED" <<'EOF'
import csv, json, os, sys, time
out, export_s, import_s, d, staged = sys.argv[1:6]
wm = next(csv.DictReader(open(os.path.join(d, "watermarks.csv"))))
files = {f: os.path.getsize(os.path.join(d, f)) for f in sorted(os.listdir(d)) if f.endswith(".csv")}
json.dump({"finished_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "export_seconds": int(export_s),
           "import_seconds": int(import_s), "watermarks": wm, "csv_bytes": files,
           "staged": staged, "staged_bytes": os.path.getsize(staged)}, open(out, "w"), indent=2)
EOF
  log "bulk ready: $bulk_dir (export $((t1 - t0)) s, import $((t2 - t1)) s), staged $AV2_PROJ_STAGED ($(du -h "$AV2_PROJ_STAGED" | cut -f1))"
  ;;

# -------------------------------------------------------------------- status
status)
  problems=()
  if [ ! -f "$bulk_dir/bulk.json" ]; then
    problems+=("no bulk ($bulk_dir/bulk.json): run projection-import.sh bulk before the pause")
  else
    for f in watermarks.csv task_open.csv; do [ -f "$bulk_dir/$f" ] || problems+=("$bulk_dir/$f missing"); done
    # The age of the newest snapshot the staged file holds (bulk or refresh).
    if [ -f "$bulk_dir/watermarks.csv" ]; then
      age_h=$(( ($(date +%s) - $(wm snapshot_ms) / 1000) / 3600 ))
      [ "$age_h" -le "$AV2_PROJ_MAX_AGE_H" ] || problems+=("the staged projection is ${age_h} h old (max $AV2_PROJ_MAX_AGE_H): run bulk (or refresh) again")
    fi
  fi
  if [ ! -f "$AV2_PROJ_STAGED" ]; then
    problems+=("no staged projection $AV2_PROJ_STAGED")
  else
    [ -n "$(meta_get "$AV2_PROJ_STAGED" import_seq)" ] || problems+=("$AV2_PROJ_STAGED has no import (import_seq unset)")
    staged_b=$(stat -c %s "$AV2_PROJ_STAGED")
    # The delta's transaction writes into the WAL: room for a tenth of the file.
    [ "$(free_gb "$(dirname "$AV2_PROJ_STAGED")")" -ge $(( staged_b / 10000000000 + 5 )) ] || problems+=("disk: too little room beside $AV2_PROJ_STAGED")
  fi
  [ -x "$AV2_BIN/av2-projection" ] || problems+=("$AV2_BIN/av2-projection missing")
  for f in projection_delta.sql projection_small.sql; do [ -f "$AV2_SQL/$f" ] || problems+=("$AV2_SQL/$f missing"); done
  if [ -f "$bulk_dir/watermarks.csv" ]; then
    # What the delta would carry now (primary-key reads).
    ev=$(( $(v1_sql "SELECT coalesce(max(id),0) FROM atomicdb_dbevent") - $(wm floor_event) ))
    tk=$(( $(v1_sql "SELECT coalesce(max(id),0) FROM atomicdb_analysistask") - $(wm floor_task) ))
    log "projection: bulk $bulk_dir (${age_h:-?} h old), staged $AV2_PROJ_STAGED; the delta now: ~$ev events, ~$tk new tasks (+ open and finished ones)"
  fi
  if [ ${#problems[@]} -gt 0 ]; then
    for p in "${problems[@]}"; do log "projection: $p"; done
    exit 1
  fi
  log "projection: ready for the cut-over"
  ;;

# --------------------------------------------------------------------- delta
refresh|delta)
  if [ "$cmd" = refresh ]; then
    # A delta on the live v1, committed with seq 0 (no hand-over yet).
    seq_n=0
    applied=$(meta_get "$AV2_PROJ_STAGED" applied_seq 2>/dev/null || true)
    [ "${applied:-0}" = 0 ] || die "$AV2_PROJ_STAGED already took the final delta (applied_seq $applied)"
    dry=0
  fi
  [ -n "$seq_n" ] || die "delta needs --seq N (the follower's last frame)"
  case "$seq_n" in *[!0-9]*) die "--seq $seq_n: not a number" ;; esac
  [ -f "$bulk_dir/watermarks.csv" ] || die "no bulk in $bulk_dir"
  [ -f "$AV2_PROJ_STAGED" ] || die "no staged projection $AV2_PROJ_STAGED (installed already? run bulk again)"
  bin=$(projection_bin)
  stamp=$(date -u +%Y%m%dT%H%M%SZ)
  d="$AV2_V1_EXPORT/delta-$stamp"
  mkdir -p "$d"
  cp "$bulk_dir/task_open.csv" "$bulk_dir/watermarks.csv" "$d/"
  cp "$AV2_SQL/projection_small.sql" "$d/"
  "$bin" meta-unseen --db "$AV2_PROJ_STAGED" --floor "$(wm floor_notif)" > "$d/meta_unseen.csv"
  sed -e "s/@FLOOR_TASK@/$(wm floor_task)/g" -e "s/@FLOOR_EVENT@/$(wm floor_event)/g" \
      -e "s/@FLOOR_NOTIF@/$(wm floor_notif)/g" -e "s/@FLOOR_REQLOG@/$(wm floor_reqlog)/g" \
      -e "s/@MARGIN_MS@/$(wm margin_ms)/g" "$AV2_SQL/projection_delta.sql" > "$d/projection_delta.sql"
  grep -q '@[A-Z_]*@' "$d/projection_delta.sql" && die "unreplaced mark in $d/projection_delta.sql"
  [ -n "${AV2_PSQL_FILE:-}" ] || chown -R postgres "$d"
  t0=$(date +%s%N)
  log "delta export -> $d"
  # Relative to $d (psql's working directory): postgres may not traverse the
  # path to it ($AV2_HOME is 0750 atomicdb-v2 on production).
  run_psql "$d" "projection_delta.sql" || die "delta export failed"
  t1=$(date +%s%N)
  [ -n "${AV2_PSQL_FILE:-}" ] || chown -R root "$d"
  log "delta export done in $(( (t1 - t0) / 1000000 )) ms: $(du -sh "$d" | cut -f1)"
  args=(import-delta --csv "$d" --db "$AV2_PROJ_STAGED" --seq "$seq_n" --counts "$d/counts.csv")
  [ "$dry" = 1 ] && args+=(--dry-run)
  "$bin" "${args[@]}" | tee "$d/import.txt" || die "delta import failed: the staged file is unchanged (one transaction)"
  t2=$(date +%s%N)
  if [ "$dry" = 0 ]; then
    # The staged file now holds v1 as of this delta's snapshot: the next
    # delta starts from this snapshot's watermarks and open tasks.
    cp "$d/watermarks_next.csv" "$bulk_dir/watermarks.csv.new" && mv "$bulk_dir/watermarks.csv.new" "$bulk_dir/watermarks.csv"
    cp "$d/task_open_next.csv" "$bulk_dir/task_open.csv.new" && mv "$bulk_dir/task_open.csv.new" "$bulk_dir/task_open.csv"
  fi
  log "delta import done in $(( (t2 - t1) / 1000000 )) ms (export + import $(( (t2 - t0) / 1000000 )) ms)$([ "$dry" = 1 ] && echo ', dry run: rolled back')"
  printf '{"%s": "%s", "seq": %s, "dry_run": %s, "export_ms": %s, "import_ms": %s}\n' "$cmd" \
    "$d" "$seq_n" "$([ "$dry" = 1 ] && echo true || echo false)" "$(( (t1 - t0) / 1000000 ))" "$(( (t2 - t1) / 1000000 ))" > "$d/delta.json"
  ;;

# ------------------------------------------------------------------- install
install)
  [ -f "$AV2_PROJ_STAGED" ] || die "no staged projection $AV2_PROJ_STAGED"
  [ "$(meta_get "$AV2_PROJ_STAGED" import_deltas)" != "" ] || die "$AV2_PROJ_STAGED has no delta imported: run delta first"
  "$AV2_SYSTEMCTL" is-active --quiet atomicdb-v2 && die "atomicdb-v2 is running: it holds $AV2_META"
  mkdir -p "$AV2_CUTOVER_DIR"
  stamp=$(date -u +%Y%m%dT%H%M%SZ)
  if [ -f "$AV2_META" ]; then
    log "the existing $AV2_META moves to $AV2_CUTOVER_DIR/meta-before-$stamp.sqlite"
    mv "$AV2_META" "$AV2_CUTOVER_DIR/meta-before-$stamp.sqlite"
    for x in -wal -shm; do [ -f "$AV2_META$x" ] && mv "$AV2_META$x" "$AV2_CUTOVER_DIR/meta-before-$stamp.sqlite$x"; done
  fi
  rm -f "$AV2_PROJ_STAGED-shm"
  [ -s "$AV2_PROJ_STAGED-wal" ] && die "$AV2_PROJ_STAGED-wal is not empty (the delta import checkpoints it): open the file once with sqlite3 and retry"
  rm -f "$AV2_PROJ_STAGED-wal"
  mv "$AV2_PROJ_STAGED" "$AV2_META"
  chown atomicdb-v2:atomicdb-v2 "$AV2_META" 2>/dev/null || log "could not chown $AV2_META to atomicdb-v2"
  log "installed $AV2_META (applied_seq $(meta_get "$AV2_META" applied_seq))"
  ;;

# --------------------------------------------------------------------- check
check)
  bin=$(projection_bin)
  [ -f "$AV2_META" ] || die "no $AV2_META"
  out="$AV2_CUTOVER_DIR/projection-check-$(date -u +%Y%m%dT%H%M%SZ).csv"
  mkdir -p "$AV2_CUTOVER_DIR"
  # Events: exactly v1's rows up to v1's last id (the projector's own events
  # lie above it).  Provenance and first requests are kept by key and only
  # grow after the switch: at least v1's rows.
  {
    echo "table,rows,max_id"
    echo "dbevent,$(v1_sql_long "SELECT count(*) FROM atomicdb_dbevent"),$(v1_sql "SELECT coalesce(max(id),0) FROM atomicdb_dbevent")"
  } > "$out"
  {
    echo "table,rows"
    echo "closureprovenance,$(v1_sql_long "SELECT count(*) FROM atomicdb_closureprovenance")"
    echo "requestfirst,$(v1_sql_long "SELECT count(DISTINCT position_id) FROM atomicdb_requestlog")"
  } > "$out.ge"
  "$bin" verify --db "$AV2_META" --counts "$out"
  "$bin" verify --db "$AV2_META" --counts "$out.ge" --at-least
  ;;

*)
  die "usage: projection-import.sh bulk|status|refresh|refresh-until|delta --seq N [--dry-run]|install|check"
  ;;
esac
