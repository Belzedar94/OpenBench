# shellcheck shell=bash
# Sourced by every AtomicDB v2 ops script (docs/ops.md).  Not executable.
#
# Reads /etc/atomicdb-v2/atomicdb-v2.env (AV2_ENV overrides the path) and
# gives the scripts a few helpers.  The helpers that touch v1 or the system
# (systemctl, psql, manage.py, nginx) can be replaced with environment
# variables for a rehearsal on another machine: AV2_SYSTEMCTL, AV2_PSQL,
# AV2_NGINX, AV2_CURL.

set -euo pipefail

AV2_ENV=${AV2_ENV:-/etc/atomicdb-v2/atomicdb-v2.env}
if [ -f "$AV2_ENV" ]; then
  set -a
  # shellcheck disable=SC1090
  . "$AV2_ENV"
  set +a
fi
AV2_BIN=${AV2_BIN:-/opt/atomicdb-v2/current/bin}
AV2_ADMIN_LISTEN=${AV2_ADMIN_LISTEN:-127.0.0.1:9187}
AV2_SYSTEMCTL=${AV2_SYSTEMCTL:-systemctl}
AV2_NGINX=${AV2_NGINX:-nginx}
AV2_CURL=${AV2_CURL:-curl}

log() { printf '%s %s: %s\n' "$(date -u +%FT%TZ)" "${0##*/}" "$*" >&2; }
die() { log "ERROR: $*"; exit 1; }

# True when now (UTC) is inside one of AV2_QUIET_WINDOWS ("HHMM-HHMM ...").
in_quiet_window() {
  local now w a b
  now=$((10#$(date -u +%H%M)))
  for w in ${AV2_QUIET_WINDOWS:-0430-0715}; do
    a=$((10#${w%-*})); b=$((10#${w#*-}))
    if [ "$now" -ge "$a" ] && [ "$now" -lt "$b" ]; then return 0; fi
  done
  return 1
}

# True during the deploy-forbidden minutes (:02-:08 of every hour).
in_deploy_minutes() {
  local m
  m=$((10#$(date -u +%M)))
  [ "$m" -ge 2 ] && [ "$m" -le 8 ]
}

# GET/POST on the service listener.
admin() {  # METHOD PATH
  "$AV2_CURL" -fsS --max-time "${AV2_ADMIN_TIMEOUT:-30}" -X "$1" "http://$AV2_ADMIN_LISTEN$2"
}

# A field of a JSON document on stdin: json_get last_seq  /  json_get follow.ingestjob_id
json_get() {
  python3 -c '
import json, sys
v = json.load(sys.stdin)
for part in sys.argv[1].split("."):
    v = v.get(part) if isinstance(v, dict) else None
print("" if v is None else (json.dumps(v) if isinstance(v, (dict, list)) else v))
' "$1"
}

# One value from v1's Postgres, read-only, with a statement timeout.
v1_sql() {  # SQL (must be cheap: keys or small tables only)
  if [ -n "${AV2_PSQL:-}" ]; then "$AV2_PSQL" "$1"; return; fi
  sudo -u postgres psql -d atomicdb -AtqX -v ON_ERROR_STOP=1 \
    -c "SET statement_timeout = '30s'" -c "$1" | tail -n 1
}

# A v1 management command in v1's environment.
v1_manage() {
  if [ -n "${AV2_V1_MANAGE:-}" ]; then "$AV2_V1_MANAGE" "$@"; return; fi
  (
    cd "${V1_DIR:-/opt/openbench}"
    set -a
    # shellcheck disable=SC1090
    . "${V1_ENV:-/etc/openbench/atomicdb-pg.env}"
    set +a
    OPENBENCH_SECRET_KEY="$(cat Config/secret.key)"
    export OPENBENCH_SECRET_KEY
    "${V1_PYTHON:-/opt/openbench/.venv/bin/python}" manage.py "$@"
  )
}

# The units of a space-separated list that are active now.
active_units() {
  local u out=""
  for u in $1; do
    if "$AV2_SYSTEMCTL" is-active --quiet "$u" 2>/dev/null; then out="$out $u"; fi
  done
  echo "${out# }"
}

# Wait until COMMAND prints something non-empty and not "0", or time out.
wait_until() {  # TIMEOUT_SECONDS DESCRIPTION COMMAND...
  local deadline=$(( $(date +%s) + $1 )) what=$2
  shift 2
  while :; do
    if "$@"; then return 0; fi
    [ "$(date +%s)" -ge "$deadline" ] && { log "timed out waiting for: $what"; return 1; }
    sleep 5
  done
}

# Confirmation for the steps that change production, unless --yes.
confirm() {
  [ "${AV2_YES:-0}" = 1 ] && return 0
  printf '%s [type yes] ' "$1" >&2
  local a; read -r a
  [ "$a" = yes ] || die "not confirmed"
}
