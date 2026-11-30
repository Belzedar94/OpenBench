#!/usr/bin/env python3
"""Compare v1's live PENDING/LEASED counts with what av2-queue-import imported.

    queue_counts.py V1_COUNTS_CSV IMPORT_JSON [--summary]

V1_COUNTS_CSV: `kind,n` rows (`PENDING/USER,4760`), from v1-queue-export.sh.
IMPORT_JSON: av2-queue-import's output.  Exit 0 when every kind matches
(and the import says `verified`, unless it is a dry run); with --summary,
print one line and exit 0.
"""
import csv
import json
import sys


def main():
    v1_path, imp_path = sys.argv[1], sys.argv[2]
    with open(v1_path, newline="") as f:
        v1 = {r["kind"]: int(r["n"]) for r in csv.DictReader(f)}
    with open(imp_path) as f:
        imp = json.load(f)
    got = {k: v for k, v in imp.get("report", {}).get("imported_tasks", {}).items()
           if k.startswith(("PENDING/", "LEASED/"))}
    kinds = sorted(set(v1) | set(got))
    diff = {k: (v1.get(k, 0), got.get(k, 0)) for k in kinds if v1.get(k, 0) != got.get(k, 0)}
    verified = imp.get("verified", imp.get("mode") == "dry-run")
    if "--summary" in sys.argv:
        parts = [f"{k} v1={v1.get(k, 0)} imported={got.get(k, 0)}" for k in kinds]
        rep = imp.get("report", {})
        print("; ".join(parts) + f"; lost_live={rep.get('lost_live')}; frames={imp.get('frames')}; "
              f"verified={imp.get('verified')}; secs={imp.get('secs_total')}"
              + (f"; DIFFERENT: {diff}" if diff else ""))
        return 0
    return 0 if not diff and verified else 1


if __name__ == "__main__":
    sys.exit(main())
