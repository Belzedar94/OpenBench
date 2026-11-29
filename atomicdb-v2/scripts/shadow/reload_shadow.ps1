# Reload the shadow store from a fresh v1 snapshot, then start the follower in
# hybrid mode from that snapshot (docs/fullscale.md sections 1, 3 and 9).
#
#   powershell -File scripts/shadow/reload_shadow.ps1 -Repo D:\ob-pub\v2-core\atomicdb-v2 `
#       -Dump D:\v2-shadow-dump\atomicdb-pg.dump [-Fetch] [-Yes]
#
# Steps (each checked before the next):
#   1. -Fetch: the newest restic snapshot to -Dump (fetch_v1_snapshot.ps1: restic
#      runs on production with its own credentials); otherwise -Dump must exist.
#   2. Stop the standing follower (stop file) and delete the old store.
#   3. av2-load --pgdump into the shadow folder's store (bucket files beside the dump).
#   4. A first follower run from the dump's ids (--start-dump), then the
#      supervisor in hybrid mode.
# Without -Yes it only prints what it would do.

param(
    [Parameter(Mandatory = $true)][string]$Repo,
    [Parameter(Mandatory = $true)][string]$Dump,
    [string]$Shadow = "C:\Users\djime\Documents\Chess_variants\Codex\Fairy-Stockfish organization\atomicdb-v2-shadow",
    [switch]$Fetch,
    [switch]$Yes
)
$ErrorActionPreference = "Stop"

function Free-GB([string]$path) {
    $d = (Get-Item $path).PSDrive.Name
    [math]::Round((Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='${d}:'").FreeSpace / 1GB, 1)
}
function Step([string]$what, [scriptblock]$do) {
    Write-Host "== $what"
    if ($Yes) { & $do } else { Write-Host "   (dry run: -Yes to do it)" }
}

$load = Join-Path $Repo "target\release\av2-load.exe"
$follow = Join-Path $Shadow "bin\av2-follow.exe"
if (-not (Test-Path $load)) { throw "missing $load (build av2-tools --release through the gate)" }
if (-not (Test-Path $follow)) { throw "missing $follow" }
$dumpDir = Split-Path $Dump -Parent
New-Item -ItemType Directory -Force $dumpDir | Out-Null
Write-Host ("free: C: {0} GB, dump disk {1} GB" -f (Free-GB $Shadow), (Free-GB $dumpDir))

if ($Fetch) {
    Step "fetch the newest restic snapshot to $Dump" {
        & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $Repo "scripts\prod\fetch_v1_snapshot.ps1") -Out $Dump
        if ($LASTEXITCODE -ne 0) { throw "fetch failed" }
    }
} elseif (-not (Test-Path $Dump)) {
    throw "$Dump does not exist (use -Fetch)"
}

Step "stop the follower and delete the old store" {
    & python (Join-Path $Shadow "av2_shadow.py") stop
    if (Get-Process av2-follow -ErrorAction SilentlyContinue) { throw "a follower is still running" }
    $old = Join-Path $Shadow "store"
    if (Test-Path $old) { Remove-Item -Recurse -Force $old }
    Remove-Item -Recurse -Force (Join-Path $Shadow "store.load-tmp") -ErrorAction SilentlyContinue
}

Step "load $Dump into $Shadow\store" {
    $tmp = Join-Path $dumpDir "load-tmp"
    $json = Join-Path $Shadow "logs\load.jsonl"
    & $load --pgdump $Dump --out (Join-Path $Shadow "store") --tmp $tmp --shard-bits 14 `
        --positions-hint 240000000 --edges-hint 250000000 --json $json
    if ($LASTEXITCODE -ne 0) { throw "load failed" }
    Get-Content $json -Tail 1
}

Step "first follower run from the dump's ids, then the supervisor in hybrid mode" {
    Set-Content (Join-Path $Shadow "mode") "hybrid" -NoNewline
    & $follow --db (Join-Path $Shadow "store") --host root@94.130.239.23 --ssh-key "$env:USERPROFILE\.ssh\spellbench_key" `
        --mode hybrid --start-dump $Dump --secs 60 --report-secs 60 --json (Join-Path $Shadow "logs\follow.jsonl")
    if ($LASTEXITCODE -ne 0) { throw "first follower run failed" }
    & python (Join-Path $Shadow "av2_shadow.py") start
    & python (Join-Path $Shadow "av2_shadow.py") status
}
Write-Host ("free afterwards: C: {0} GB" -f (Free-GB $Shadow))
