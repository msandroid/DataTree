<#
.SYNOPSIS
    Reproducible SOTA benchmark harness for DataTree (`--bench-ui` + RAM telemetry).
.DESCRIPTION
    Measures DataTree scan latency, treemap layout latency, time-to-interactive,
    and process Working Set / Private Commit / bytes-per-node for both default
    (MFT when elevated, BulkWalk otherwise) and forced user-mode (`--no-mft`).
#>
param(
    [Parameter(Mandatory = $false)]
    [string]$TargetPath = (Get-Location).Path,
    [Parameter(Mandatory = $false)]
    [string]$Binary = "",
    [switch]$SameFilesystem
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($Binary)) {
    $repoRoot = if ($PSScriptRoot) { Split-Path $PSScriptRoot -Parent } else { (Get-Location).Path }
    $Binary = Join-Path $repoRoot "target\release\datatree.exe"
}

if (-not (Test-Path -LiteralPath $Binary)) {
    Write-Error "[ERROR] Release binary not found at $Binary. Run 'cargo build --release --bin datatree' first."
}

$extra = @()
if ($SameFilesystem) {
    $extra += "-x"
}

function Invoke-BenchRun {
    param([string]$Label, [string[]]$ModeArgs)
    $allArgs = @($TargetPath, "--bench-ui") + $extra + $ModeArgs
    $raw = & $Binary @allArgs | Select-Object -Last 1
    $obj = $raw | ConvertFrom-Json
    [PSCustomObject]@{
        Mode               = $Label
        Engine             = $obj.engine
        Nodes              = $obj.nodes
        ScanMs             = [math]::Round([double]$obj.scan_ms, 2)
        LayoutMs           = [math]::Round([double]$obj.layout_ms, 2)
        TTIMs              = [math]::Round([double]$obj.time_to_interactive_ms, 2)
        SettledRamMB       = [math]::Round([double]$obj.settled_working_set_bytes / 1MB, 2)
        PeakRamMB          = [math]::Round([double]$obj.peak_working_set_bytes / 1MB, 2)
        PrivateCommitMB    = [math]::Round([double]$obj.private_commit_bytes / 1MB, 2)
        BytesPerNode       = [math]::Round([double]$obj.bytes_per_node, 2)
    }
}

Write-Host "[INFO] Benchmarking target: $TargetPath"
$rows = @(
    (Invoke-BenchRun -Label "Default (Auto MFT/BulkWalk)" -ModeArgs @()),
    (Invoke-BenchRun -Label "User-Mode (--no-mft)" -ModeArgs @("--no-mft"))
)

Write-Host ""
Write-Host "| Mode | Engine | Nodes | Scan (ms) | Layout (ms) | TTI (ms) | Settled RAM (MB) | Peak RAM (MB) | B/node |"
Write-Host "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
foreach ($r in $rows) {
    Write-Host "| $($r.Mode) | $($r.Engine) | $($r.Nodes) | $($r.ScanMs) | $($r.LayoutMs) | $($r.TTIMs) | $($r.SettledRamMB) | $($r.PeakRamMB) | $($r.BytesPerNode) |"
}
