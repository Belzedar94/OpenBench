# Fetch the newest v1 snapshot (a `pg_dump -Fc` archive) to this machine without
# touching the live database.  See docs/fullscale.md section 1.
#
#   powershell -File scripts/prod/fetch_v1_snapshot.ps1 -Out D:\v1\atomicdb-pg.dump
#   powershell -File scripts/prod/fetch_v1_snapshot.ps1 -Out D:\v1\x.dump -LocalFile /var/backups/atomicdb/atomicdb-pg-20261128.dump
#
# Default source: the nightly restic snapshot (tag `pgdump`, file `/atomicdb-pg.dump`,
# written by /root/pgdump_to_restic.sh since 28-Nov-2026).  restic runs ON PRODUCTION
# with its own environment (/root/restic_env.sh): the repository password and the
# Storage Box key never leave production; only the archive's bytes come over ssh.
# On production it runs niced, idle-class I/O and under a 1 GB memory cap.
#
# Refuses to run in the backup window (04:30-07:15 UTC) and in the deploy window
# (:02-:08).  Checks the size against restic's record and the PGDMP magic.

param(
    [Parameter(Mandatory = $true)][string]$Out,
    [string]$HostName = "root@94.130.239.23",
    [string]$Key = "$env:USERPROFILE\.ssh\spellbench_key",
    [string]$LocalFile = "",
    [string]$Snapshot = "latest"
)
$ErrorActionPreference = "Stop"

$now = (Get-Date).ToUniversalTime()
$mins = $now.Hour * 60 + $now.Minute
if ($mins -ge (4 * 60 + 30) -and $mins -lt (7 * 60 + 15)) { throw "04:30-07:15 UTC is the backup window: try later" }
if ($now.Minute -ge 2 -and $now.Minute -lt 8) { throw ":02-:08 is the deploy window: wait a few minutes" }
if (Test-Path $Out) { throw "$Out exists" }

$ssh = @("-i", $Key, "-o", "BatchMode=yes", "-o", "ServerAliveInterval=30", "-c", "aes128-gcm@openssh.com", $HostName)
$capped = "systemd-run --quiet --scope -p MemoryMax=1G nice -n 19 ionice -c3"

if ($LocalFile) {
    $expected = [int64](& ssh @ssh "stat -c %s '$LocalFile'")
    $remote = "$capped cat '$LocalFile'"
} else {
    # Size of the stored file, from restic's own record of the snapshot.
    $sizeCmd = ". /root/restic_env.sh && $capped restic -o sftp.command=`"`$SFTP_CMD`" stats --mode restore-size --json --tag pgdump $Snapshot"
    $stats = & ssh @ssh $sizeCmd | ConvertFrom-Json
    $expected = [int64]$stats.total_size
    $remote = ". /root/restic_env.sh && $capped restic -o sftp.command=`"`$SFTP_CMD`" dump --tag pgdump $Snapshot /atomicdb-pg.dump"
}
Write-Host ("expecting {0:N0} bytes" -f $expected)

$err = "$Out.ssh.err"
$t0 = Get-Date
# Start-Process keeps the stream binary (PowerShell's > would re-encode it).
$p = Start-Process ssh -ArgumentList ($ssh + @($remote)) -NoNewWindow -PassThru -RedirectStandardOutput $Out -RedirectStandardError $err
while (-not $p.HasExited) {
    Start-Sleep -Seconds 60
    $got = (Get-Item $Out -ErrorAction SilentlyContinue).Length
    Write-Host ("{0:N1} of {1:N1} GB, {2:N1} MB/s" -f ($got / 1GB), ($expected / 1GB), ($got / 1MB / ((Get-Date) - $t0).TotalSeconds))
}
$got = (Get-Item $Out).Length
if ($p.ExitCode -ne 0 -or $got -ne $expected) {
    throw "transfer failed: exit $($p.ExitCode), $got of $expected bytes (see $err)"
}
$fs = [IO.File]::OpenRead($Out); $magic = New-Object byte[] 5; [void]$fs.Read($magic, 0, 5); $fs.Close()
if ([Text.Encoding]::ASCII.GetString($magic) -ne "PGDMP") { throw "$Out is not a pg_dump custom archive" }
Remove-Item $err -ErrorAction SilentlyContinue
Write-Host ("done: {0:N0} bytes in {1:N0} s" -f $got, ((Get-Date) - $t0).TotalSeconds)
