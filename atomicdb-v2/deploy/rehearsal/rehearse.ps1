<#
.SYNOPSIS
  Local rehearsal of the AtomicDB v2 cut-over and rollback (docs/ops.md,
  "Rehearsal"), on a Windows or Linux development machine: a local v1
  (Django dev server, SQLite) and a small v2 store, no nginx, no systemd.

.DESCRIPTION
  What is real: v1's own code (lease, the replay command, the ingest
  processor, the public API), v2's service (av2-server: /status, /explain,
  POST /admin/backup, perf events), av2-ops (restore-verify,
  rollback-export), and the perf report run by v1's report script.
  What is simulated: the worker submits that v2 accepted after the cut-over
  are written into the v2 store with `av2-ops inject` (v2's worker protocol
  does not exist yet); nginx's switch is replaced by talking to each
  backend directly (the nginx side is tested by deploy/nginx/test/check.sh
  in CI).

  Steps (each prints one line; the report is $Work\report.json):
    1  v1: fresh SQLite, migrate, a root with its children, two tasks
    2  v1 dev server; a worker leases both tasks (they are LEASED in v1)
    3  v2: a store with the same positions; av2-server with --backup-root
       and --perf-dir; a backup while it runs; /status; /explain
    4  cut-over record: v2's seq, v1's max task id
    5  v2 "accepts" four submits after the cut-over (v1 tasks A and B, a v2
       task on A1, which v1 only creates when it applies A's search, and a
       v2 task on X, which only v2 has) plus a lease event
    6  restore drill on the backup copy (av2-ops restore-verify)
    7  rollback: rollback-export, v1's ingest processor, atomicdb_v2_replay
    8  v1 caught up: every task COMPLETED, every job DONE, A expanded,
       A1 and X searched, answered by v1's public API
    9  the replay rerun replays nothing (idempotent)
   10  perf: av2-server bench writes v1-format events; v1's report reads them

.PARAMETER Work
  Scratch directory (created; deleted unless -Keep).
.PARAMETER Repo
  The OpenBench checkout (default: two levels above this script's deploy/).
.PARAMETER V1Report
  Path of Scripts/atomicdb_perf_report.py from spell-runner (with
  atomicdb_perf_sample.py next to it), for step 10; skipped if absent.
#>
param(
  [Parameter(Mandatory = $true)][string]$Work,
  [string]$Repo = "",
  [string]$V1Report = "",
  [int]$V1Port = 8010,
  [int]$AdminPort = 9197,
  [switch]$Keep
)
$ErrorActionPreference = 'Stop'
if (-not $Repo) { $Repo = (Resolve-Path (Join-Path (Split-Path -Parent $MyInvocation.MyCommand.Path) '..\..\..')).Path }
$v2 = Join-Path $Repo 'atomicdb-v2'
$exe = if ($IsLinux) { '' } else { '.exe' }
$bin = Join-Path $v2 'target\release'
$report = [ordered]@{}
$procs = @()
New-Item -ItemType Directory -Force $Work | Out-Null

function Step($n, $text) { Write-Host ("[{0,2}] {1}" -f $n, $text) }
# A native command: stdout returned, stderr to $Work\stderr.log; Windows
# PowerShell turns native stderr into errors, hence the local Continue.
function Native([string]$file, [string[]]$argv) {
  $prev = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
  try {
    $out = & $file @argv 2>> "$Work\stderr.log"
    $script:LastExit = $LASTEXITCODE
  } finally { $ErrorActionPreference = $prev }
  return ($out | Out-String)
}
function Run([string]$file, [string[]]$argv) {
  $out = Native $file $argv
  if ($script:LastExit -ne 0) { throw "$file $($argv -join ' ') failed ($script:LastExit): $out (see $Work\stderr.log)" }
  return $out
}
function V1Py([string]$step, [string]$out, [hashtable]$extra = @{}) {
  $env:AV2_REHEARSAL_STEP = $step; $env:AV2_REHEARSAL_OUT = $out
  foreach ($k in $extra.Keys) { Set-Item "env:$k" $extra[$k] }
  $script = (Join-Path $v2 'deploy\rehearsal\v1_side.py') -replace '\\', '/'
  Push-Location $Repo
  try { Run python @('manage.py', 'shell', '-c', "exec(open('$script').read())") | Out-Null } finally { Pop-Location }
  return Get-Content $out -Raw | ConvertFrom-Json
}
function Post($url, [hashtable]$form) {
  return Invoke-RestMethod -Method Post -Uri $url -Body $form -TimeoutSec 60
}
function FactLine([int]$code, [string]$kind, $fact) {
  return (@{ kind = $kind; code = $code; v = 1; fact = $fact } | ConvertTo-Json -Compress -Depth 8)
}
function Form($taskId, $lines, $nodes, $machine = 'rehearsal-m1') {
  return [ordered]@{
    task_id = "$taskId"; lines = (ConvertTo-Json -InputObject @($lines) -Compress -Depth 5)
    nodes = "$nodes"; elapsed = '2.5'; machine = $machine; engine_sha = ''; searchmoves = ''
  }
}

try {
  Push-Location $v2
  Step 0 'building av2-server, av2-ops, av2-tools (release)'
  Run cargo @('build', '-j', '6', '--release', '-p', 'av2-server', '-p', 'av2-ops', '-p', 'av2-tools') | Out-Null
  Pop-Location

  # ------------------------------------------------------------------ 1
  Step 1 'v1: fresh SQLite database, migrate, root + children, two tasks'
  Push-Location $Repo
  foreach ($f in 'db.sqlite3', 'db.sqlite3-wal', 'db.sqlite3-shm') { if (Test-Path $f) { throw "$Repo\$f exists: the rehearsal needs a fresh local database" } }
  Run python @('manage.py', 'migrate', '--noinput') | Out-Null
  Pop-Location
  $setup = V1Py 'setup' "$Work\setup.json"

  # ------------------------------------------------------------------ 2
  Step 2 "v1 dev server on :$V1Port; the worker leases both tasks"
  $p = Start-Process python -ArgumentList @('manage.py', 'runserver', '--noreload', "127.0.0.1:$V1Port") -WorkingDirectory $Repo -PassThru -WindowStyle Hidden -RedirectStandardOutput "$Work\v1.out" -RedirectStandardError "$Work\v1.err"
  $procs += $p
  $base = "http://127.0.0.1:$V1Port"
  for ($i = 0; $i -lt 60; $i++) { try { Invoke-WebRequest "$base/atomicdb/api/roots" -UseBasicParsing -TimeoutSec 5 | Out-Null; break } catch { Start-Sleep 1 } }
  # One machine per task: v1 hands a machine that already holds a live lease
  # the same lease again.
  $leased = @{}; $machineOf = @{}
  foreach ($k in 1..2) {
    $r = Post "$base/atomicdb/api/lease" @{ username = 'rehearsal'; password = 'rehearsal-pw'; machine = "rehearsal-m$k"; worker_build = '2026112501'; lease_session = "s$k" }
    foreach ($t in $r.tasks) { $leased["$($t.id)"] = $t.lease_token; $machineOf["$($t.id)"] = "rehearsal-m$k" }
  }
  if (-not ($leased.ContainsKey("$($setup.ta)") -and $leased.ContainsKey("$($setup.tb)"))) { throw "lease did not hand out tasks $($setup.ta) and $($setup.tb): got $($leased.Keys -join ',')" }
  $report.leased = @($leased.Keys)

  # ------------------------------------------------------------------ 3
  Step 3 'v2: store with the same positions; av2-server; backup while running; /status; /explain'
  $db = "$Work\v2db"; $backups = "$Work\backups"; $perf = "$Work\perf"
  New-Item -ItemType Directory -Force $backups, $perf | Out-Null
  Run "$bin\av2-ops$exe" @('create', '--db', $db, '--rehearsal') | Out-Null
  $pre = foreach ($n in 'root', 'a', 'b') { (@{ position = $setup.$n.fen } | ConvertTo-Json -Compress) }
  Set-Content -Encoding ascii "$Work\pre.jsonl" $pre
  Run "$bin\av2-ops$exe" @('inject', '--db', $db, '--input', "$Work\pre.jsonl", '--rehearsal') | Out-Null
  $s = Start-Process "$bin\av2-server$exe" -ArgumentList @('--db', $db, '--listen', "127.0.0.1:$AdminPort", '--backup-root', $backups, '--perf-dir', $perf) -PassThru -WindowStyle Hidden -RedirectStandardOutput "$Work\v2.out" -RedirectStandardError "$Work\v2.err"
  $procs += $s
  $admin = "http://127.0.0.1:$AdminPort"
  for ($i = 0; $i -lt 30; $i++) { try { Invoke-RestMethod "$admin/healthz" -TimeoutSec 2 | Out-Null; break } catch { Start-Sleep 1 } }
  $bk = Invoke-RestMethod -Method Post "$admin/admin/backup?name=graph-rehearsal"
  $status = Invoke-RestMethod "$admin/status"
  $explain = Invoke-RestMethod "$admin/explain?key=$($setup.a.key)&history=1"
  $report.backup = $bk; $report.status_at_cutover = $status
  $report.explain_a = @{ version = $explain.position.core.version; batch_seq = $explain.batch.seq; facts_naming_it = $explain.batch.facts_naming_it; history = @($explain.history.facts).Count }
  Stop-Process -Id $s.Id -Force; Start-Sleep 1

  # ------------------------------------------------------------------ 4
  Step 4 'cut-over record (v2 seq, v1 marks)'
  $marks = V1Py 'marks' "$Work\marks.json"
  $cut = [ordered]@{ v2_seq = [int64]$status.last_seq; v1_marks = @{ analysistask = [int64]$marks.analysistask; ingestjob = [int64]$marks.ingestjob } }
  $cut | ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$Work\cutover.json"
  $report.cutover = $cut

  # ------------------------------------------------------------------ 5
  Step 5 'v2 accepts four submits after the cut-over (+ a lease event)'
  $now = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
  $v2task1 = [int64]$marks.analysistask + 101; $v2task2 = $v2task1 + 1
  $land = {
    param($task, $pos, $nodes, $budget)
    $m = if ($machineOf.ContainsKey("$task")) { $machineOf["$task"] } else { 'rehearsal-m1' }
    FactLine 4 'search_landed' ([ordered]@{
        task = [int64]$task; position = $pos.key; budget_nodes = [int64]$budget; multipv = 5; nodes = [int64]$nodes
        time_s = 2.5; engine_sha = ''; net_sha = ''; account = 'rehearsal'; machine = $m; received_unix_ms = $now
        payload = (Form $task $pos.lines $nodes $m)
      })
  }
  $after = @(
    (& $land $setup.ta $setup.a 900000 1000000),
    (& $land $setup.tb $setup.b 800000 1000000),
    (FactLine 7 'request_queued' ([ordered]@{ task = $v2task1; position = $setup.a1.key; budget_nodes = 8000000; multipv = 3; source = 'USER'; account = 'rehearsal'; route = 'a1' })),
    (& $land $v2task1 $setup.a1 7000000 8000000),
    (@{ position = $setup.x.fen } | ConvertTo-Json -Compress),
    (FactLine 7 'request_queued' ([ordered]@{ task = $v2task2; position = $setup.x.key; budget_nodes = 1000000; source = 'AUTO' })),
    (& $land $v2task2 $setup.x 500000 1000000),
    (FactLine 9 'lease_event' ([ordered]@{ task = $v2task2; event = 'leased'; machine = 'rehearsal-m1'; account = 'rehearsal' }))
  )
  Set-Content -Encoding ascii "$Work\after.jsonl" $after
  $report.inject = (Run "$bin\av2-ops$exe" @('inject', '--db', $db, '--input', "$Work\after.jsonl", '--rehearsal')) | ConvertFrom-Json

  # ------------------------------------------------------------------ 6
  Step 6 'restore drill on the backup copy'
  $copy = "$Work\drill-copy"; Copy-Item -Recurse $bk.dest $copy
  $report.restore_verify = (Run "$bin\av2-ops$exe" @('restore-verify', '--db', $copy, '--expect-seq', "$($bk.checkpoint_seq)", '--structure', '--digest')) | ConvertFrom-Json
  $report.archive_stats = (Run "$bin\av2-replay$exe" @('stats', '--store', $db)) | ConvertFrom-Json

  # ------------------------------------------------------------------ 7
  Step 7 'rollback: export, v1 ingest processor, replay'
  $exp = (Run "$bin\av2-ops$exe" @('rollback-export', '--store', $db, '--after-seq', "$($cut.v2_seq)", '--out', "$Work\payloads.jsonl", '--others', "$Work\not-replayed.jsonl")) | ConvertFrom-Json
  $report.export = $exp
  $ing = Start-Process python -ArgumentList @('manage.py', 'process_ingest_queue', '--idle-seconds', '1') -WorkingDirectory $Repo -PassThru -WindowStyle Hidden -RedirectStandardOutput "$Work\ingest.out" -RedirectStandardError "$Work\ingest.err"
  $procs += $ing
  Push-Location $Repo
  $t0 = Get-Date
  $replay = (Native python @('manage.py', 'atomicdb_v2_replay', "$Work\payloads.jsonl", '--v1-max-task-id', "$($cut.v1_marks.analysistask)", '--wait-seconds', '120')) -split "`r?`n" | Where-Object { $_.Trim() }
  $report.replay_exit = $script:LastExit
  Pop-Location
  $report.replay = @($replay | ForEach-Object { try { $_ | ConvertFrom-Json } catch { "$_" } })
  for ($i = 0; $i -lt 120; $i++) { $m = V1Py 'marks' "$Work\marks2.json"; if ($m.open_jobs -eq 0) { break }; Start-Sleep 1 }
  $report.replay_seconds = ((Get-Date) - $t0).TotalSeconds

  # ------------------------------------------------------------------ 8
  Step 8 'v1 caught up (database and public API)'
  $check = V1Py 'check' "$Work\check.json" @{ AV2_REHEARSAL_SETUP = "$Work\setup.json" }
  $report.v1_after = $check
  $api = [ordered]@{}
  foreach ($n in 'a', 'a1', 'x') {
    $q = Invoke-RestMethod "$base/atomicdb/api/query?fen=$([uri]::EscapeDataString($setup.$n.fen))"
    $api[$n] = @{ status = $q.status; point = $q.point; score = $q.score; best_move = $q.best_move; visits = $q.visits; nodes = $q.nodes; moves = @($q.moves).Count }
  }
  $report.v1_api = $api

  # ------------------------------------------------------------------ 9
  Step 9 'replay rerun (idempotence)'
  Push-Location $Repo
  $again = (Native python @('manage.py', 'atomicdb_v2_replay', "$Work\payloads.jsonl", '--v1-max-task-id', "$($cut.v1_marks.analysistask)")) -split "`r?`n" | Where-Object { $_.Trim() }
  Pop-Location
  $report.replay_again = ($again | Select-Object -Last 1) | ConvertFrom-Json

  # ------------------------------------------------------------------ 10
  Step 10 'perf events in v1 format and the v1 report over them'
  $pdb = "$Work\perfdb"; $pdir = "$Work\perf-bench"; New-Item -ItemType Directory -Force $pdir | Out-Null
  Run "$bin\av2-server$exe" @('--db', $pdb, '--create', '--listen', '127.0.0.1:0', '--bench-secs', '5', '--clients', '16', '--perf-dir', $pdir, '--fsync-delay-ms', '16') | Out-Null
  if ($V1Report -and (Test-Path $V1Report)) {
    $since = [DateTime]::UtcNow.AddMinutes(-10).ToString('yyyy-MM-ddTHH:mm'); $until = [DateTime]::UtcNow.AddMinutes(5).ToString('yyyy-MM-ddTHH:mm')
    $rep = Native python @((Join-Path $v2 'deploy\perf\av2_perf_report.py'), '--v1-scripts', (Split-Path $V1Report), '--no-v1-db', '--since', $since, '--until', $until, '--perf-dir', $pdir, '--no-http')
    $rep | Out-String | Set-Content -Encoding utf8 "$Work\perf-report.md"
    $report.perf_report = "$Work\perf-report.md"
  }
}
finally {
  foreach ($p in $procs) { try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {} }
  $report | ConvertTo-Json -Depth 8 | Set-Content -Encoding utf8 "$Work\report.json"
  Write-Host "report: $Work\report.json"
  foreach ($f in 'db.sqlite3', 'db.sqlite3-wal', 'db.sqlite3-shm') { $pth = Join-Path $Repo $f; if (-not $Keep -and (Test-Path $pth)) { Start-Sleep 1; Remove-Item -Force $pth -ErrorAction SilentlyContinue } }
}
