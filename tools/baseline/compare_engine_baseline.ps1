<#
.SYNOPSIS
Compares two collect_engine_baseline.ps1 summaries.

.DESCRIPTION
Reports absolute values and percentage deltas. It does not decide whether a
build is acceptable: functional parity and the AE host/VMware acceptance still
have to be reviewed manually. Negative resource deltas mean lower usage.

.EXAMPLE
powershell -File tools/baseline/compare_engine_baseline.ps1 `
  -Before E:\baseline\before\summary.json `
  -After E:\baseline\after\summary.json
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Before,
    [Parameter(Mandatory = $true)][string]$After,
    [string]$OutFile = ""
)

$ErrorActionPreference = "Stop"

function Read-Summary {
    param([string]$Path)
    $full = [IO.Path]::GetFullPath($Path)
    if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
        throw "Summary not found: $full"
    }
    $value = Get-Content -LiteralPath $full -Raw | ConvertFrom-Json
    if ($null -eq $value -or $value.schemaVersion -ne 1) {
        throw "Unsupported summary: $full"
    }
    return $value
}

function Get-DeltaPercent {
    param($BeforeValue, $AfterValue)
    if ($null -eq $BeforeValue -or $null -eq $AfterValue) { return $null }
    if ([double]$BeforeValue -eq 0) { return $null }
    return [Math]::Round((([double]$AfterValue - [double]$BeforeValue) / [Math]::Abs([double]$BeforeValue)) * 100.0, 2)
}

function Get-ProcessMap {
    param($Summary)
    $map = @{}
    foreach ($process in @($Summary.processes)) {
        if ($null -eq $process) { continue }
        $name = [string]$process.processName
        if (-not $map.ContainsKey($name)) {
            $map[$name] = @{
                workingSetAvgMB = [double]0
                workingSetMaxMB = [double]0
                privateAvgMB    = [double]0
                cpuAvgPercent   = [double]0
                cpuP95Percent   = [double]0
                handlesMax      = [int]0
                threadsMax      = [int]0
                samples         = [int]0
            }
        }
        $entry = $map[$name]
        foreach ($field in @("workingSetAvgMB", "workingSetMaxMB", "privateAvgMB", "cpuAvgPercent", "cpuP95Percent")) {
            $value = $process.$field
            if ($null -ne $value -and [double]$value -gt [double]$entry[$field]) {
                $entry[$field] = [double]$value
            }
        }
        foreach ($field in @("handlesMax", "threadsMax")) {
            $value = $process.$field
            if ($null -ne $value -and [int]$value -gt [int]$entry[$field]) {
                $entry[$field] = [int]$value
            }
        }
        $entry.samples = [int]$entry.samples + [int]$process.samples
    }
    return $map
}

function Get-PackageBytes {
    param($Summary)
    $total = [int64]0
    foreach ($package in @($Summary.packages)) {
        if ($null -ne $package -and $null -ne $package.bytes) {
            $total += [int64]$package.bytes
        }
    }
    return $total
}

function Get-FunctionalChecks {
    param($Summary)
    if ($null -eq $Summary.functional) { return $null }
    $checks = @($Summary.functional.checks | Where-Object { $null -ne $_ })
    if ($checks.Count -eq 0) { return $null }
    return $checks
}

function Get-FunctionalOk {
    param($Summary)
    $checks = Get-FunctionalChecks $Summary
    if ($null -eq $checks) { return $null }
    return @($checks | Where-Object { $_.ok -eq $true }).Count
}

$beforeSummary = Read-Summary $Before
$afterSummary = Read-Summary $After
$beforeMap = Get-ProcessMap $beforeSummary
$afterMap = Get-ProcessMap $afterSummary
$names = @($beforeMap.Keys + $afterMap.Keys | Sort-Object -Unique)
$metrics = @()

$metrics += [pscustomobject]@{
    scope        = "package"
    name         = "totalBytes"
    before       = Get-PackageBytes $beforeSummary
    after        = Get-PackageBytes $afterSummary
    deltaPercent = Get-DeltaPercent (Get-PackageBytes $beforeSummary) (Get-PackageBytes $afterSummary)
    lowerIsBetter = $true
}

$fields = @(
    @{ name = "workingSetAvgMB"; lower = $true },
    @{ name = "workingSetMaxMB"; lower = $true },
    @{ name = "privateAvgMB"; lower = $true },
    @{ name = "cpuAvgPercent"; lower = $true },
    @{ name = "cpuP95Percent"; lower = $true },
    @{ name = "handlesMax"; lower = $true },
    @{ name = "threadsMax"; lower = $true },
    @{ name = "samples"; lower = $false }
)

foreach ($name in $names) {
    $beforeProcess = if ($beforeMap.ContainsKey($name)) { $beforeMap[$name] } else { $null }
    $afterProcess = if ($afterMap.ContainsKey($name)) { $afterMap[$name] } else { $null }
    foreach ($field in $fields) {
        $beforeValue = if ($beforeProcess) { $beforeProcess[$field.name] } else { $null }
        $afterValue = if ($afterProcess) { $afterProcess[$field.name] } else { $null }
        $metrics += [pscustomobject]@{
            scope         = "process"
            name          = $name
            metric        = $field.name
            before        = $beforeValue
            after         = $afterValue
            deltaPercent  = Get-DeltaPercent $beforeValue $afterValue
            lowerIsBetter = $field.lower
        }
    }
}

$beforeOk = Get-FunctionalOk $beforeSummary
$afterOk = Get-FunctionalOk $afterSummary
$beforeChecks = Get-FunctionalChecks $beforeSummary
$afterChecks = Get-FunctionalChecks $afterSummary
$functional = [pscustomobject]@{
    beforeChecks = if ($null -ne $beforeChecks) { $beforeChecks.Count } else { $null }
    afterChecks  = if ($null -ne $afterChecks) { $afterChecks.Count } else { $null }
    beforeOk     = $beforeOk
    afterOk      = $afterOk
    parityKnown  = ($null -ne $beforeOk -and $null -ne $afterOk)
    parity       = if ($null -ne $beforeOk -and $null -ne $afterOk) { $beforeOk -eq $afterOk } else { $null }
}

$result = [pscustomobject]@{
    schemaVersion = 1
    comparedAtUtc = [DateTime]::UtcNow.ToString("o")
    before = [pscustomobject]@{
        label          = $beforeSummary.label
        collectedAtUtc = $beforeSummary.collectedAtUtc
        durationSeconds = $beforeSummary.durationSeconds
        dataRoot       = $beforeSummary.dataRoot
    }
    after = [pscustomobject]@{
        label          = $afterSummary.label
        collectedAtUtc = $afterSummary.collectedAtUtc
        durationSeconds = $afterSummary.durationSeconds
        dataRoot       = $afterSummary.dataRoot
    }
    metrics    = $metrics
    functional = $functional
    notes      = @(
        "Resource deltas are informational; decide only after reviewing the same AE build, project, dictionary and package.",
        "Negative resource deltas mean the after run used less; functional parity is reported separately."
    )
}
if ([string]::IsNullOrWhiteSpace($OutFile)) {
    $OutFile = Join-Path (Split-Path -Parent ([IO.Path]::GetFullPath($After))) "comparison.json"
}
$outFull = [IO.Path]::GetFullPath($OutFile)
$json = $result | ConvertTo-Json -Depth 12
[IO.File]::WriteAllText($outFull, $json, (New-Object Text.UTF8Encoding($false)))
$hash = (Get-FileHash -LiteralPath $outFull -Algorithm SHA256).Hash.ToLowerInvariant()
Write-Output "comparison: $outFull"
Write-Output "sha256: $hash"
