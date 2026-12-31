#!/bin/bash
#
# Usage: Scripts/deploy.sh
#
set -euo pipefail

cd /opt/openbench

# The reset below is unconditional and silent, so anything edited straight on
# the host dies here without a trace. It has already been aimed at a live
# 162-line edit of Engines/Spell-Stockfish.json. Refuse instead, and show what
# would have been destroyed.
if ! git diff --quiet HEAD -- ; then
    echo "ABORTA: hay ediciones locales en ficheros versionados." >&2
    echo "El reset --hard de abajo las destruiria sin avisar. Canonizalas en" >&2
    echo "la rama (o descartalas a mano) y vuelve a lanzar:" >&2
    echo >&2
    git status --porcelain -uno >&2
    exit 1
fi

git fetch origin spell-runner
git reset --hard origin/spell-runner

PYTHON=./.venv/bin/python

./.venv/bin/pip -q install -r req-linux.txt 2>/dev/null || true

"$PYTHON" manage.py migrate --no-input | tail -1

"$PYTHON" manage.py collectstatic --no-input | tail -1

systemctl restart openbench

sleep 2
curl --fail --silent --show-error --output /dev/null \
    --write-out "deploy OK: %{http_code}\n" \
    http://127.0.0.1:8000/index/
