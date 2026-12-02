<#
.SYNOPSIS
    Elevated同機 (same-machine) benchmark comparing DataTree MFT, DataTree USN
    Incremental Scan, and WizTree CLI on the same NTFS volume.
.DESCRIPTION
    Must be run from an Administrator PowerShell terminal. Measures:
      1. DataTree raw NTFS MFT scan (Warm/Repeat passes via `--bench-ui`)
      2. DataTree USN Journal incremental rescan (`DATATREE_JOURNAL_CACHE=1`)
      3. Optional DataTree user-mode NtQueryDirectoryFileEx walk (`-IncludeWalk`)
      4. Optional WizTree CLI (`/export`) if WizTree64.exe is installed
    Outputs a Markdown comparison table and optional JSON report (`-OutJson`).
#>
param(
    [Parameter(Mandatory = $false)]
    [string]$TargetDrive = "C:\",
    [Parameter(Mandatory = $false)]
    [string]$Binary = "",
    [Parameter(Mandatory = $false)]
    [string]$WizTreeExe = "C:\Program Files\WizTree\WizTree64.exe",
    [Parameter(Mandatory = $false)]
    [int]$Passes = 2,
    [switch]$IncludeWalk,
    [Parameter(Mandatory = $false)]
    [string]$OutJson = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Verify elevation without attempting any privilege bypass.
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "[ERROR] This benchmark requires an elevated Administrator PowerShell session to read raw NTFS MFT and USN Journal."
    exit 1
}

if ([string]::IsNullOrWhiteSpace($Binary)) {
    $repoRoot = if ($PSScriptRoot) { Split-Path $PSScriptRoot -Parent } else { (Get-Location).Path }
    $Binary = Join-Path $repoRoot "target\release\datatree.exe"
}

if (-not (Test-Path -LiteralPath $Binary)) {
    Write-Error "[ERROR] Release binary not found at $Binary. Run 'cargo build --release --bin datatree' first."
    exit 1
}

function Invoke-DataTreeBench {
    param(
        [string]$Label,
        [string[]]$ExtraArgs,
        [hashtable]$EnvOverrides = @{}
    )

    $saved = @{}
    foreach ($k in $EnvOverrides.Keys) {
        $saved[$k] = [Environment]::GetEnvironmentVariable($k, "Process")
        [Environment]::SetEnvironmentVariable($k, $EnvOverrides[$k], "Process")
    }

    try {
        $allArgs = @($TargetDrive, "--bench-ui") + $ExtraArgs
        $raw = & $Binary @allArgs | Select-Object -Last 1
        $obj = $raw | ConvertFrom-Json
        return [PSCustomObject]@{
            Tool            = $Label
            Engine          = $obj.engine
            Nodes           = [int64]$obj.nodes
            ScanMs          = [math]::Round([double]$obj.scan_ms, 2)
            LayoutMs        = [math]::Round([double]$obj.layout_ms, 2)
            TTIMs           = [math]::Round([double]$obj.time_to_interactive_ms, 2)
            SettledRamMB    = [math]::Round([double]$obj.settled_working_set_bytes / 1MB, 2)
            PeakRamMB       = [math]::Round([double]$obj.peak_working_set_bytes / 1MB, 2)
            PrivateCommitMB = [math]::Round([double]$obj.private_commit_bytes / 1MB, 2)
            BytesPerNode    = [math]::Round([double]$obj.bytes_per_node, 2)
        }
    }
    finally {
        foreach ($k in $saved.Keys) {
            [Environment]::SetEnvironmentVariable($k, $saved[$k], "Process")
        }
    }
}

function Invoke-WizTreeBench {
    param([string]$ExePath, [string]$Drive)

    $tmpCsv = Join-Path ([System.IO.Path]::GetTempPath()) ("wiztree_bench_" + [guid]::NewGuid().ToString("N") + ".csv")
    try {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $proc = Start-Process -FilePath $ExePath `
            -ArgumentList "`"$Drive`" /admin=1 /export=`"$tmpCsv`" /exportfiles=1 /sortby=0" `
            -NoNewWindow -PassThru
        $peakWs = [int64]0
        while (-not $proc.HasExited) {
            try {
                $proc.Refresh()
                if ($proc.PeakWorkingSet64 -gt $peakWs) {
                    $peakWs = $proc.PeakWorkingSet64
                }
            }
            catch {
                # Process may exit between checks
            }
            Start-Sleep -Milliseconds 25
        }
        $sw.Stop()

        $lineCount = 0
        if (Test-Path -LiteralPath $tmpCsv) {
            $reader = [System.IO.File]::OpenText($tmpCsv)
            try {
                while ($null -ne $reader.ReadLine()) {
                    $lineCount++
                }
            }
            finally {
                $reader.Dispose()
            }
        }
        $nodes = [math]::Max(0, $lineCount - 1)
        return [PSCustomObject]@{
            Tool            = "WizTree CLI (/export)"
            Engine          = "MFT (WizTree)"
            Nodes           = $nodes
            ScanMs          = [math]::Round($sw.Elapsed.TotalMilliseconds, 2)
            LayoutMs        = 0.0
            TTIMs           = [math]::Round($sw.Elapsed.TotalMilliseconds, 2)
            SettledRamMB    = 0.0
            PeakRamMB       = [math]::Round($peakWs / 1MB, 2)
            PrivateCommitMB = 0.0
            BytesPerNode    = if ($nodes -gt 0) { [math]::Round($peakWs / $nodes, 2) } else { 0.0 }
        }
    }
    finally {
        if (Test-Path -LiteralPath $tmpCsv) {
            Remove-Item -LiteralPath $tmpCsv -Force -ErrorAction SilentlyContinue
        }
    }
}

Write-Host "[INFO] Elevated MFT/USN Benchmark on $TargetDrive (Passes=$Passes)"
$results = New-Object System.Collections.Generic.List[object]

for ($i = 1; $i -le $Passes; $i++) {
    $label = "DataTree MFT (Pass $i)"
    Write-Host "[INFO] Running $label..."
    $results.Add((Invoke-DataTreeBench -Label $label -ExtraArgs @()))
}

# USN Journal incremental scan: seed baseline cache then measure incremental rescan
Write-Host "[INFO] Seeding USN Journal cache baseline..."
$null = Invoke-DataTreeBench -Label "DataTree USN Seed" -ExtraArgs @() -EnvOverrides @{ "DATATREE_JOURNAL_CACHE" = "1" }
Write-Host "[INFO] Running DataTree USN Incremental Rescan..."
$results.Add((Invoke-DataTreeBench -Label "DataTree USN Incremental" -ExtraArgs @() -EnvOverrides @{ "DATATREE_JOURNAL_CACHE" = "1" }))

if ($IncludeWalk) {
    Write-Host "[INFO] Running DataTree BulkWalk (--no-mft)..."
    $results.Add((Invoke-DataTreeBench -Label "DataTree BulkWalk (--no-mft)" -ExtraArgs @("--no-mft")))
}

if (Test-Path -LiteralPath $WizTreeExe) {
    for ($i = 1; $i -le $Passes; $i++) {
        Write-Host "[INFO] Running WizTree CLI (Pass $i)..."
        $r = Invoke-WizTreeBench -ExePath $WizTreeExe -Drive $TargetDrive
        $r.Tool = "WizTree CLI (Pass $i)"
        $results.Add($r)
    }
}
else {
    Write-Host "[INFO] WizTree executable not found at $WizTreeExe; skipping WizTree comparison."
}

Write-Host ""
Write-Host "| Tool / Mode | Engine | Nodes | Scan (ms) | Layout (ms) | TTI (ms) | Settled RAM (MB) | Peak RAM (MB) | B/node |"
Write-Host "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
foreach ($r in $results) {
    Write-Host "| $($r.Tool) | $($r.Engine) | $($r.Nodes) | $($r.ScanMs) | $($r.LayoutMs) | $($r.TTIMs) | $($r.SettledRamMB) | $($r.PeakRamMB) | $($r.BytesPerNode) |"
}

if (-not [string]::IsNullOrWhiteSpace($OutJson)) {
    $payload = [PSCustomObject]@{
        timestamp_utc = (Get-Date).ToUniversalTime().ToString("o")
        target_drive  = $TargetDrive
        results       = $results
    }
    $payload | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $OutJson -Encoding UTF8
    Write-Host "[DONE] Saved JSON report to $OutJson"
}
