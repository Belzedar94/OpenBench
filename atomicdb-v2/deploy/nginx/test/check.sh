#!/usr/bin/env bash
# The nginx side of the cut-over, tested for real: the proposed site file and
# the four mode files load (`nginx -t`), and a running nginx in front of two
# stand-in backends routes, blocks and rate-limits as docs/ops.md says, in
# every mode, switched the way switch-nginx.sh switches them (symlink +
# reload).  Needs nginx, curl, openssl and python3; runs as any user.
#
#   atomicdb-v2/deploy/nginx/test/check.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
deploy=$(cd "$here/../.." && pwd)
T=$(mktemp -d)
pids=()
cleanup() {
  [ -f "$T/nginx.pid" ] && kill "$(cat "$T/nginx.pid")" 2>/dev/null || true
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  rm -rf "$T"
}
trap cleanup EXIT

mkdir -p "$T"/{conf.d,modes,sites,snippets,logs,tmp,ssl,openbench-static/atomicdb,v1-static-root,v2-site/static/atomicdb,engines}
ln -s "$T/openbench-static" "$T/v1-static-root/static"
echo "v1 css" > "$T/openbench-static/atomicdb/atomicdb.css"
echo "v2 css" > "$T/v2-site/static/atomicdb/atomicdb.css"
mkdir -p "$T/v2-site/static/atomicdb/pkg"
echo "v2 bundle" > "$T/v2-site/static/atomicdb/pkg/av2_web.js"
echo "engine" > "$T/engines/manifest.json"
echo "ob css" > "$T/openbench-static/other.css"
: > "$T/snippets/arrels-api.conf"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=localhost \
  -keyout "$T/ssl/key.pem" -out "$T/ssl/cert.pem" 2>/dev/null

sed -e "s/127.0.0.1:8000/127.0.0.1:18000/; s/127.0.0.1:8090/127.0.0.1:18090/" \
  "$deploy/nginx/conf.d/atomicdb-upstreams.conf" > "$T/conf.d/atomicdb-upstreams.conf"
# The per-person API keys file (mode 600 on the server, only its example in
# git), with one test key.
sed -e 's|^    # "<48 hex characters>" 1;.*|    "test-key-0123456789abcdef0123456789abcdef01234567" 1;|' \
  "$deploy/nginx/conf.d/atomicdb-api-keys.conf.example" > "$T/conf.d/atomicdb-api-keys.conf"
for m in v1 v2 maint-v1 maint-v2; do
  sed -e "s#/opt/atomicdb-v2/v1-static-root#$T/v1-static-root#; s#/opt/atomicdb-v2/current/site#$T/v2-site#" \
    "$deploy/nginx/modes/$m.conf" > "$T/modes/$m.conf"
done
# The site: test ports, test paths, a self-signed certificate in place of
# certbot's lines.
sed -e "s#127.0.0.1:8000#127.0.0.1:18000#g" \
    -e "s#/opt/openbench/staticfiles/#$T/openbench-static/#" \
    -e "s#/var/www/atomicdb-engines/#$T/engines/#" \
    -e "s#/etc/nginx/snippets/#$T/snippets/#" \
    -e "s#listen 443 ssl http2;.*#listen 127.0.0.1:18443 ssl;#" \
    -e "s#ssl_certificate /etc.*#ssl_certificate $T/ssl/cert.pem;#" \
    -e "s#ssl_certificate_key /etc.*#ssl_certificate_key $T/ssl/key.pem;#" \
    -e "/options-ssl-nginx.conf/d; /ssl-dhparams.pem/d" \
    -e "s#listen 80;#listen 127.0.0.1:18080;#" \
    "$deploy/nginx/sites/openbench" > "$T/sites/openbench"

cat > "$T/nginx.conf" <<EOF
worker_processes 1;
pid $T/nginx.pid;
error_log $T/logs/error.log warn;
events { worker_connections 256; }
http {
    access_log $T/logs/access.log;
    client_body_temp_path $T/tmp/body;
    proxy_temp_path $T/tmp/proxy;
    fastcgi_temp_path $T/tmp/fastcgi;
    uwsgi_temp_path $T/tmp/uwsgi;
    scgi_temp_path $T/tmp/scgi;
    default_type application/octet-stream;
    include $T/conf.d/*.conf;
    include $T/sites/openbench;
}
EOF

fail=0
check() {  # description, expected, actual
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: want [$2] got [$3]"; fail=1; fi
}

for m in v1 v2 maint-v1 maint-v2; do
  ln -sfn "$T/modes/$m.conf" "$T/conf.d/atomicdb-mode.conf"
  nginx -t -q -p "$T" -c "$T/nginx.conf"
  echo "ok   nginx -t with mode $m"
done

python3 "$here/backend.py" v1 18000 & pids+=($!)
python3 "$here/backend.py" v2 18090 & pids+=($!)
ln -sfn "$T/modes/v1.conf" "$T/conf.d/atomicdb-mode.conf"
nginx -p "$T" -c "$T/nginx.conf"
sleep 1

base=https://127.0.0.1:18443
H=(-sk -H "Host: belzedar.duckdns.org")
backend() { curl "${H[@]}" -X "$1" "$base$2" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("backend",""))' 2>/dev/null || echo "?"; }
status() { curl "${H[@]}" -o /dev/null -w '%{http_code}' -X "$1" "$base$2"; }
header() { curl "${H[@]}" -o /dev/null -D - -X GET "$base$1" | tr -d '\r' | awk -v h="$2" 'tolower($1)==tolower(h)":" {print $2}'; }
body() { curl "${H[@]}" "$base$1"; }

switch() {
  ln -sfn "$T/modes/$1.conf" "$T/conf.d/atomicdb-mode.conf"
  nginx -t -q -p "$T" -c "$T/nginx.conf"
  nginx -s reload -p "$T" -c "$T/nginx.conf"
  sleep 1
}

for m in v1 v2; do
  switch "$m"
  check "$m: api/query"                       "$m" "$(backend GET '/atomicdb/api/query?fen=x')"
  check "$m: explorer page"                   "$m" "$(backend GET /atomicdb/explore/abc/)"
  check "$m: home"                            "$m" "$(backend GET /atomicdb/)"
  check "$m: worker submit"                   "$m" "$(backend POST /atomicdb/api/submit)"
  check "$m: worker lease (GET)"              "$m" "$(backend GET /atomicdb/api/lease)"
  check "$m: solve submit"                    "$m" "$(backend POST /atomicdb/api/solve/submit)"
  check "$m: goto"                            "$m" "$(backend GET /atomicdb/goto/abc/)"
  check "$m: header"                          "$m" "$(header /atomicdb/api/roots X-AtomicDB-Backend)"
  check "$m: OpenBench stays on gunicorn"     "v1" "$(backend GET /index/)"
  check "$m: OpenBench static unchanged"      "ob css" "$(body /static/other.css)"
  check "$m: /static/atomicdb/ follows"       "$m css" "$(body /static/atomicdb/atomicdb.css)"
  check "$m: static engines path"             "engine" "$(body /atomicdb/engines/manifest.json)"
done

# v2's islands bundle keeps its names across releases: revalidated on every
# use, never cached for 30 days (the board glue of #469 stayed stale).
switch v2
check "v2: pkg served"                        "v2 bundle" "$(body /static/atomicdb/pkg/av2_web.js)"
check "v2: pkg revalidated"                   "no-cache" "$(header /static/atomicdb/pkg/av2_web.js Cache-Control)"
check "v2: pkg has no 30-day Expires"         "" "$(header /static/atomicdb/pkg/av2_web.js Expires)"
check "v2: pkg backend header"                "v2" "$(header /static/atomicdb/pkg/av2_web.js X-AtomicDB-Backend)"

for m in maint-v1 maint-v2; do
  switch "$m"
  want=${m#maint-}
  check "$m: reads still answered"            "$want" "$(backend GET '/atomicdb/api/query?fen=x')"
  check "$m: explorer still answered"         "$want" "$(backend GET /atomicdb/explore/abc/)"
  check "$m: submit blocked"                  "503" "$(status POST /atomicdb/api/submit)"
  check "$m: lease GET blocked"               "503" "$(status GET /atomicdb/api/lease)"
  check "$m: heartbeat blocked"               "503" "$(status POST /atomicdb/api/heartbeat)"
  check "$m: solve blocked"                   "503" "$(status POST /atomicdb/api/solve/lease)"
  check "$m: goto blocked"                    "503" "$(status GET /atomicdb/goto/abc/)"
  check "$m: public request blocked"          "503" "$(status POST /atomicdb/api/request)"
  check "$m: maintenance body"                "maintenance" "$(curl "${H[@]}" -X POST "$base/atomicdb/api/submit" | python3 -c 'import json,sys; print(json.load(sys.stdin)["error"])')"
  check "$m: Retry-After"                     "30" "$(curl "${H[@]}" -o /dev/null -D - -X POST "$base/atomicdb/api/submit" | tr -d '\r' | awk 'tolower($1)=="retry-after:" {print $2}')"
  check "$m: OpenBench POST untouched"        "v1" "$(backend POST /api/build/)"
done

# The API rate limit and its JSON 429 (20 r/s, burst 100), in mode v2.
switch v2
codes=$(for i in $(seq 1 160); do status GET "/atomicdb/api/query?fen=$i"; echo; done | sort | uniq -c | tr '\n' ' ')
case "$codes" in *429*) echo "ok   rate limit answers 429 ($codes)";; *) echo "FAIL rate limit: $codes"; fail=1;; esac
sleep 11
check "429 body is the JSON one" "rate-limited" "$(for i in $(seq 1 300); do curl "${H[@]}" "$base/atomicdb/api/roots" ; echo; done | python3 -c '
import json, sys
seen = ""
for line in sys.stdin:
    try:
        d = json.loads(line)
    except ValueError:
        continue
    if d.get("status") == "rate-limited":
        seen = "rate-limited"
print(seen)')"

exit $fail
