<#
.SYNOPSIS
  Nightly shadow report: build yesterday's report (UTC), update the days-clean
  counter, and (only with -Post) send the short summary to Discord.

.DESCRIPTION
  Runs `av2-shadow report --out OUT --day DAY`, which writes
    OUT\reports\day-DAY.json, OUT\reports\day-DAY.md,
    OUT\reports\discord-DAY.txt and OUT\gate.json.
  Without -Post the summary is printed and nothing is sent.  With -Post and
  -Channel it is posted by C:\Users\djime\.claude\belzedar-tools\discord_post.py
  (the bot's token never leaves that script).

  Schedule it after the last pass of the day, e.g. 00:30 UTC.  It reads only
  files under OUT; it does not touch v1 or v2.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File nightly.ps1 -Out C:\av2-shadow
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File nightly.ps1 -Out C:\av2-shadow -Post -Channel 123456789012345678 -Link https://...
#>
param(
    [Parameter(Mandatory = $true)][string]$Out,
    [string]$Day = "",
    [string]$Exe = "",
    [string]$Expected = "",
    [string]$Channel = "",
    [switch]$Post,
    [string]$Link = "",
    [int]$MinPositions = 2000,
    [int]$MinPasses = 12,
    [string]$Poster = "C:\Users\djime\.claude\belzedar-tools\discord_post.py"
)
$ErrorActionPreference = "Stop"

if (-not $Exe) {
    $Exe = Join-Path $PSScriptRoot "..\..\target\release\av2-shadow.exe"
}
if (-not (Test-Path $Exe)) {
    throw "av2-shadow not found at $Exe (cargo build --release -p av2-shadow)"
}
if (-not $Day) {
    $Day = (Get-Date).ToUniversalTime().AddDays(-1).ToString("yyyy-MM-dd")
}

$a = @("report", "--out", $Out, "--day", $Day, "--min-positions", "$MinPositions", "--min-passes", "$MinPasses")
if ($Expected) { $a += @("--expected", $Expected) }
if ($Link) { $a += @("--link", $Link) }
& $Exe @a
if ($LASTEXITCODE -ne 0) {
    throw "av2-shadow report failed with exit code $LASTEXITCODE"
}

$summary = Join-Path $Out "reports\discord-$Day.txt"
if (-not (Test-Path $summary)) {
    throw "no summary at $summary"
}
if ($Post) {
    if (-not $Channel) {
        throw "-Post needs -Channel"
    }
    python $Poster send $Channel $summary
    if ($LASTEXITCODE -ne 0) {
        throw "discord_post.py failed with exit code $LASTEXITCODE"
    }
} else {
    Write-Output "Summary (not posted, pass -Post -Channel ID to send it): $summary"
    Get-Content $summary -Encoding UTF8
}
