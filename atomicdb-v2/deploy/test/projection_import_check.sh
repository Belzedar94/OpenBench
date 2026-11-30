#!/usr/bin/env bash
# CI (atomicdb-v2-release.yml, job projection-import): the cut-over import of
# the projection end to end, on v1's real schema (Django's migrations on
# Postgres 16): projection-import.sh bulk -> refresh -> delta --dry-run ->
# delta -> install -> check, with v1 changing in between, then every
# projected table compared with v1's rows (projection_fixture.py).
#
# Needs: PGHOST/PGUSER/PGPASSWORD/PGDATABASE pointing at the migrated
# database, the OPENBENCH_POSTGRES_* environment for Django, python3 with
# the repository's requirements, and AV2_PROJ_BIN (the av2-projection binary).
set -euo pipefail
repo=$(cd "$(dirname "$0")/../../.." && pwd)
bin=${AV2_PROJ_BIN:?set AV2_PROJ_BIN to the av2-projection binary}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

export AV2_ENV=/dev/null AV2_YES=1 AV2_QUIET_WINDOWS=0000-0000 AV2_PROJ_MIN_FREE_GB=1
export AV2_HOME="$work/home" AV2_V1_EXPORT="$work/home/v1-export" AV2_META="$work/home/meta.sqlite"
export AV2_CUTOVER_DIR="$work/home/cutover" AV2_BIN="$work/bin"
export AV2_PSQL_FILE="$work/psql_file" AV2_PSQL="$work/psql_one" AV2_SYSTEMCTL="$work/systemctl"
mkdir -p "$AV2_HOME" "$AV2_BIN"
ln -s "$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")" "$AV2_BIN/av2-projection"
printf '#!/usr/bin/env bash\nexec psql -X -q -v ON_ERROR_STOP=1 -f "$1"\n' > "$AV2_PSQL_FILE"
printf '#!/usr/bin/env bash\npsql -X -Atq -v ON_ERROR_STOP=1 -c "$1" | tail -n 1\n' > "$AV2_PSQL"
printf '#!/bin/sh\nexit 3\n' > "$AV2_SYSTEMCTL"   # no unit is active
chmod +x "$AV2_PSQL_FILE" "$AV2_PSQL" "$AV2_SYSTEMCTL"

s="$repo/atomicdb-v2/deploy/scripts"
fx() { (cd "$repo" && python3 atomicdb-v2/deploy/test/projection_fixture.py "$@"); }
meta() { python3 -c 'import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute("SELECT value FROM meta WHERE name=?", (sys.argv[2],)).fetchone()[0])' "$@"; }

echo "== seed (the bulk era)"; fx seed
if "$s/projection-import.sh" status; then echo "status passed without a bulk"; exit 1; fi
echo "== bulk"; "$s/projection-import.sh" bulk
"$s/projection-import.sh" status
echo "== v1 changes, refresh"; fx mutate1
"$s/projection-import.sh" refresh
echo "== v1 changes, the pause: delta --dry-run, delta, install"; fx mutate2
before=$(meta "$AV2_HOME/meta.import.sqlite" import_deltas)
"$s/projection-import.sh" delta --seq 42 --dry-run
[ "$(meta "$AV2_HOME/meta.import.sqlite" import_deltas)" = "$before" ] || { echo "the dry run committed"; exit 1; }
"$s/projection-import.sh" delta --seq 42
echo "stale" > "$AV2_META"   # what a rehearsal's writer may leave behind
"$s/projection-import.sh" install
ls "$AV2_CUTOVER_DIR"/meta-before-*.sqlite >/dev/null
[ ! -e "$AV2_HOME/meta.import.sqlite" ] || { echo "the staged file is still there"; exit 1; }
[ "$(meta "$AV2_META" applied_seq)" = 42 ] || { echo "applied_seq is not 42"; exit 1; }
echo "== compare with v1"; fx compare "$AV2_META"
echo "== check (v1 frozen)"; "$s/projection-import.sh" check
# A refresh after the hand-over is refused.
if "$s/projection-import.sh" refresh 2>/dev/null; then echo "refresh ran without a staged file"; exit 1; fi
echo "projection import: OK"
