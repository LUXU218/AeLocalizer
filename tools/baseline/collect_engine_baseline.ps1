<#
.SYNOPSIS
Collects a read-only AeLocalizer engine baseline.

.DESCRIPTION
Samples existing After Effects, workbench, Python guard and updater processes.
It never starts, stops or controls AE, Frida or the guard, and it never writes
to the guard control directory. Outputs summary.json, samples.csv and
samples.jsonl for the before/after comparison.

PackagePaths accepts files (typically the packaged ZIP and EXE); each file is
hashed. FunctionalResultsPath optionally embeds a JSON result produced by the
manual AE acceptance pass. Expected shape:
  { "checks": [ { "id": "checkbox-text", "ok": true, "detail": "..." } ] }

The collector is intended for an already-running, user-approved test session.
Use the same AE build, project, dictionary and package for before/after runs.

.EXAMPLE
powershell -File tools/baseline/collect_engine_baseline.ps1 `
  -Label before-python-frida -OutDir E:\baseline\before `
  -DataRoot E:\baseline\profile -DurationSeconds 600 `
  -PackagePaths E:\packages\AeLocalizer-before.zip
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Label,
    [Parameter(Mandatory = $true)][string]$OutDir,
    [string]$DataRoot = "",
    [string[]]$PackagePaths = @(),
    [int[]]$ProcessIds = @(),
    [string[]]$ProcessNames = @("AfterFX", "AeLocalizer", "python", "pythonw", "AeLocalizerUpdate"),
    [ValidateRange(1, 86400)][int]$DurationSeconds = 60,
    [ValidateRange(1, 3600)][int]$IntervalSeconds = 2,
    [string]$FunctionalResultsPath = "",
    [switch]$Force
)

$ErrorActionPreference = "Stop"
# PowerShell -File can deliver an array parameter as one comma-separated
# string; normalize so both invocation styles behave the same.
$PackagePaths = @($PackagePaths | ForEach-Object { ([string]$_ -split ',') } | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
$ProcessNames = @($ProcessNames | ForEach-Object { ([string]$_ -split ',') } | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
$invariant = [Globalization.CultureInfo]::InvariantCulture
$logicalCpus = [Environment]::ProcessorCount
if ($logicalCpus -lt 1) { $logicalCpus = 1 }

function Get-IsoNow {
    [DateTime]::UtcNow.ToString("o", $invariant)
}

function Get-Sha256 {
    param([string]$Path)
    try {
        return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    } catch {
        return $null
    }
}

function Read-SharedJson {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    try {
        $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
        try {
            $reader = New-Object IO.StreamReader($stream, [Text.Encoding]::UTF8, $true)
            $text = $reader.ReadToEnd()
        } finally {
            $reader.Dispose()
            $stream.Dispose()
        }
        return ($text | ConvertFrom-Json)
    } catch {
        return [pscustomobject]@{ __parseError = $_.Exception.Message }
    }
}

function Write-JsonLine {
    param([string]$Path, $Value)
    $json = $Value | ConvertTo-Json -Depth 12 -Compress
    [IO.File]::AppendAllText($Path, $json + [Environment]::NewLine, (New-Object Text.UTF8Encoding($false)))
}

function Get-Percentile {
    param([double[]]$Values, [double]$Percentile)
    $items = @($Values | Where-Object { $_ -ne $null } | Sort-Object)
    if ($items.Count -eq 0) { return $null }
    $index = [Math]::Ceiling($Percentile * $items.Count) - 1
    if ($index -lt 0) { $index = 0 }
    return [Math]::Round([double]$items[$index], 4)
}

function Get-Round {
    param($Value, [int]$Digits = 2)
    if ($null -eq $Value) { return $null }
    return [Math]::Round([double]$Value, $Digits)
}

function Get-ProcessPath {
    param($Process)
    try { return $Process.Path } catch { return $null }
}

function Get-ProcessVersion {
    param($Process)
    $path = Get-ProcessPath $Process
    if (-not $path) { return $null }
    try { return [Diagnostics.FileVersionInfo]::GetVersionInfo($path).FileVersion } catch { return $null }
}

function Get-ProductVersion {
    param($Process)
    $path = Get-ProcessPath $Process
    if (-not $path) { return $null }
    try { return [Diagnostics.FileVersionInfo]::GetVersionInfo($path).ProductVersion } catch { return $null }
}

function Get-StartTime {
    param($Process)
    try { return $Process.StartTime.ToUniversalTime().ToString("o", $invariant) } catch { return $null }
}

function Get-ThreadCount {
    param($Process)
    try { return @($Process.Threads).Count } catch { return $null }
}

function Test-ProcessAlive {
    param($ProcessId)
    if (-not $ProcessId) { return $null }
    try {
        $null = Get-Process -Id ([int]$ProcessId) -ErrorAction Stop
        return $true
    } catch {
        return $false
    }
}

function Get-StatusRecord {
    param($Status)
    if ($null -eq $Status) { return $null }
    if ($Status.PSObject.Properties.Name -contains "__parseError") {
        return [pscustomobject]@{ parseError = $Status.__parseError }
    }
    return [pscustomobject]@{
        protocol        = $Status.protocol
        control_ready   = $Status.control_ready
        language_ready  = $Status.language_ready
        phase           = $Status.phase
        ready           = $Status.ready
        mode            = $Status.mode
        state           = $Status.state
        gen             = $Status.gen
        ack_gen         = $Status.ack_gen
        applied_gen     = $Status.applied_gen
        request_id      = $Status.request_id
        runtime_pid     = $Status.runtime_pid
        runtime_ctime   = $Status.runtime_ctime
        runtime_alive   = Test-ProcessAlive $Status.runtime_pid
        host            = $Status.host
        session         = $Status.session
        pending         = $Status.pending
        rows_pending    = $Status.rows_pending
        background_discovery_pending = $Status.background_discovery_pending
        error           = $Status.error
        map_error       = $Status.map_error
        draw_error      = $Status.draw_error
        popup_error     = $Status.popup_error
        draw_stats      = if ($null -ne $Status.draw_stats) {
            [pscustomobject]@{
                map_count    = $Status.draw_stats.map_count
                map_seq      = $Status.draw_stats.map_seq
                replaced     = $Status.draw_stats.replaced
                pre_hooked   = $Status.draw_stats.pre_hooked
                post_hooked  = $Status.draw_stats.post_hooked
                call_intact  = $Status.draw_stats.call_intact
                popup_enabled = $Status.draw_stats.popup_enabled
                seen_rev     = $Status.draw_stats.seen_rev
                profile_version = $Status.draw_stats.profile.known_version
            }
        } else { $null }
        session_lost    = $Status.session_lost
        updated         = $Status.updated
    }
}

function Resolve-TargetProcesses {
    param($Status)
    $all = @(Get-Process -ErrorAction SilentlyContinue)
    $selected = @()
    if ($ProcessIds.Count -gt 0) {
        $wanted = @($ProcessIds)
        $selected += @($all | Where-Object { $wanted -contains $_.Id })
    } else {
        $wanted = @($ProcessNames | ForEach-Object { $_.ToLowerInvariant() -replace '\.exe$', '' })
        $selected += @($all | Where-Object { $wanted -contains $_.ProcessName.ToLowerInvariant() })
    }
    if ($Status -and $Status.runtime_pid) {
        $runtimePid = [int]$Status.runtime_pid
        if ($runtimePid -gt 0) {
            $selected += @($all | Where-Object { $_.Id -eq $runtimePid })
        }
    }
    return @($selected | Sort-Object Id -Unique)
}

if ($DurationSeconds -lt $IntervalSeconds) {
    throw "DurationSeconds must be at least IntervalSeconds"
}

$outFull = [IO.Path]::GetFullPath($OutDir)
if (Test-Path -LiteralPath $outFull) {
    $existing = @(Get-ChildItem -LiteralPath $outFull -Force -ErrorAction SilentlyContinue)
    if ($existing.Count -gt 0 -and -not $Force) {
        throw "Output directory is not empty: $outFull (use -Force to append/overwrite)"
    }
} else {
    New-Item -ItemType Directory -Path $outFull -Force | Out-Null
}

if ([string]::IsNullOrWhiteSpace($DataRoot)) {
    if (-not [string]::IsNullOrWhiteSpace($env:AELOC_DATA_ROOT)) {
        $DataRoot = $env:AELOC_DATA_ROOT
    } else {
        $DataRoot = Join-Path $env:LOCALAPPDATA "AeLocalizer"
    }
}
$dataFull = [IO.Path]::GetFullPath($DataRoot)
$statusPath = Join-Path $dataFull "guard_runtime\control\status.json"
$summaryPath = Join-Path $outFull "summary.json"
$samplesCsvPath = Join-Path $outFull "samples.csv"
$samplesJsonlPath = Join-Path $outFull "samples.jsonl"
$statusJsonlPath = Join-Path $outFull "guard-status.jsonl"

$notes = New-Object System.Collections.Generic.List[string]
$packages = @()
foreach ($path in $PackagePaths) {
    $full = [IO.Path]::GetFullPath($path)
    if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
        $notes.Add("Package path not found: $full") | Out-Null
        continue
    }
    $item = Get-Item -LiteralPath $full
    $packages += [pscustomobject]@{
        path   = $full
        bytes  = [int64]$item.Length
        sha256 = Get-Sha256 $full
    }
}

$afterEffects = @(Get-Process -Name AfterFX -ErrorAction SilentlyContinue | ForEach-Object {
    $aePath = Get-ProcessPath $_
    $aeSize = $null
    if ($aePath) {
        try { $aeSize = [int64](Get-Item -LiteralPath $aePath -ErrorAction Stop).Length } catch { $aeSize = $null }
    }
    [pscustomobject]@{
        pid            = $_.Id
        path           = $aePath
        version        = Get-ProcessVersion $_
        productVersion = Get-ProductVersion $_
        fileSha256     = if ($aePath) { Get-Sha256 $aePath } else { $null }
        sizeBytes      = $aeSize
        startTime      = Get-StartTime $_
    }
})

$environment = [pscustomobject]@{
    collectedAtUtc = Get-IsoNow
    computerName   = $env:COMPUTERNAME
    osVersion      = [Environment]::OSVersion.VersionString
    powershell     = $PSVersionTable.PSVersion.ToString()
    architecture   = $env:PROCESSOR_ARCHITECTURE
    logicalCpus    = $logicalCpus
    dataRoot       = $dataFull
}
try {
    $computer = Get-CimInstance Win32_ComputerSystem -ErrorAction Stop
    $environment | Add-Member -NotePropertyName totalMemoryBytes -NotePropertyValue ([int64]$computer.TotalPhysicalMemory)
} catch {
    $notes.Add("Total memory unavailable: $($_.Exception.Message)") | Out-Null
}

$functional = $null
if (-not [string]::IsNullOrWhiteSpace($FunctionalResultsPath)) {
    $functionalPath = [IO.Path]::GetFullPath($FunctionalResultsPath)
    $functional = Read-SharedJson $functionalPath
    if ($null -eq $functional) {
        $notes.Add("Functional results not found: $functionalPath") | Out-Null
    }
}

$samples = New-Object System.Collections.Generic.List[object]
$statusSamples = New-Object System.Collections.Generic.List[object]
$previousCpu = @{}
$started = [DateTime]::UtcNow
$stopwatch = [Diagnostics.Stopwatch]::StartNew()
$iteration = 0

while ($true) {
    $iteration++
    $now = [DateTime]::UtcNow
    $elapsedSeconds = $stopwatch.Elapsed.TotalSeconds
    $status = Read-SharedJson $statusPath
    $statusRecord = Get-StatusRecord $status
    $statusSamples.Add([pscustomobject]@{
        atUtc      = $now.ToString("o", $invariant)
        statusPath = $statusPath
        present    = ($null -ne $status)
        status     = $statusRecord
    }) | Out-Null
    Write-JsonLine $statusJsonlPath $statusSamples[$statusSamples.Count - 1]

    $targets = Resolve-TargetProcesses $statusRecord
    foreach ($process in $targets) {
        $cpuSeconds = $null
        try { $cpuSeconds = [double]$process.TotalProcessorTime.TotalSeconds } catch { }
        $key = "$($process.Id)|$(Get-StartTime $process)"
        $cpuPercent = $null
        if ($null -ne $cpuSeconds -and $previousCpu.ContainsKey($key)) {
            $previous = $previousCpu[$key]
            $deltaWall = $elapsedSeconds - [double]$previous.wall
            $deltaCpu = $cpuSeconds - [double]$previous.cpu
            if ($deltaWall -gt 0 -and $deltaCpu -ge 0) {
                $cpuPercent = [Math]::Round(($deltaCpu / $deltaWall / $logicalCpus) * 100.0, 3)
            }
        }
        if ($null -ne $cpuSeconds) {
            $previousCpu[$key] = [pscustomobject]@{ wall = $elapsedSeconds; cpu = $cpuSeconds }
        }
        $responding = $null
        try { $responding = $process.Responding } catch { }
        $threads = Get-ThreadCount $process
        $sample = [pscustomobject]@{
            atUtc             = $now.ToString("o", $invariant)
            elapsedSeconds    = [Math]::Round($elapsedSeconds, 3)
            pid               = $process.Id
            processName       = $process.ProcessName
            path              = Get-ProcessPath $process
            startTime         = Get-StartTime $process
            workingSetBytes   = $process.WorkingSet64
            privateBytes      = $process.PrivateMemorySize64
            pagedBytes        = $process.PagedMemorySize64
            virtualBytes      = $process.VirtualMemorySize64
            handleCount       = $process.HandleCount
            threadCount       = $threads
            totalCpuSeconds   = $cpuSeconds
            cpuPercent        = $cpuPercent
            responding        = $responding
        }
        $samples.Add($sample) | Out-Null
        Write-JsonLine $samplesJsonlPath $sample
    }

    if ($stopwatch.Elapsed.TotalSeconds -ge $DurationSeconds) { break }
    $remaining = $DurationSeconds - $stopwatch.Elapsed.TotalSeconds
    $sleep = [Math]::Min([double]$IntervalSeconds, [Math]::Max(0.1, $remaining))
    Start-Sleep -Milliseconds ([int]([Math]::Max(1, $sleep * 1000)))
}

if ($samples.Count -gt 0) {
    $samples | Export-Csv -LiteralPath $samplesCsvPath -NoTypeInformation -Encoding UTF8
} else {
    $notes.Add("No matching processes were sampled") | Out-Null
    [IO.File]::WriteAllText($samplesCsvPath, "", (New-Object Text.UTF8Encoding($false)))
}

$processSummaries = @()
$groups = @($samples | Group-Object { "$($_.processName)#$($_.pid)" })
foreach ($group in $groups) {
    $items = @($group.Group)
    $first = $items[0]
    $last = $items[$items.Count - 1]
    $working = @($items | ForEach-Object { [double]$_.workingSetBytes })
    $private = @($items | ForEach-Object { [double]$_.privateBytes })
    $cpu = @($items | Where-Object { $null -ne $_.cpuPercent } | ForEach-Object { [double]$_.cpuPercent })
    $processSummaries += [pscustomobject]@{
        processName        = $first.processName
        pid                = $first.pid
        path               = $first.path
        version            = Get-ProcessVersion (Get-Process -Id $first.pid -ErrorAction SilentlyContinue)
        samples            = $items.Count
        firstAtUtc         = $first.atUtc
        lastAtUtc          = $last.atUtc
        workingSetStartMB  = Get-Round ($working[0] / 1MB)
        workingSetEndMB    = Get-Round ($working[$working.Count - 1] / 1MB)
        workingSetGrowthMB = Get-Round ((($working[$working.Count - 1] - $working[0]) / 1MB))
        workingSetAvgMB    = Get-Round ((($working | Measure-Object -Average).Average) / 1MB)
        workingSetP95MB    = Get-Round ((Get-Percentile $working 0.95) / 1MB)
        workingSetMaxMB    = Get-Round (((($working | Measure-Object -Maximum).Maximum)) / 1MB)
        privateAvgMB       = Get-Round ((($private | Measure-Object -Average).Average) / 1MB)
        privateMaxMB       = Get-Round (((($private | Measure-Object -Maximum).Maximum)) / 1MB)
        cpuAvgPercent      = Get-Round (($cpu | Measure-Object -Average).Average)
        cpuP95Percent      = Get-Round (Get-Percentile $cpu 0.95)
        cpuMaxPercent      = Get-Round (($cpu | Measure-Object -Maximum).Maximum)
        handlesMax         = ($items | Measure-Object -Property handleCount -Maximum).Maximum
        threadsMax         = ($items | Measure-Object -Property threadCount -Maximum).Maximum
    }
}

$statusPresent = @($statusSamples | Where-Object { $_.present }).Count
$statusAlive = @($statusSamples | Where-Object { $_.status -and $_.status.runtime_alive -eq $true }).Count
$guardErrors = @($statusSamples | Where-Object { $_.status -and $_.status.error }).Count
$guardParseErrors = @($statusSamples | Where-Object { $_.status -and $_.status.parseError }).Count
$guard = [pscustomobject]@{
    statusPath    = $statusPath
    samples       = $statusSamples.Count
    present       = $statusPresent
    runtimeAlive  = $statusAlive
    errorSamples  = $guardErrors
    parseErrors   = $guardParseErrors
    last          = if ($statusSamples.Count -gt 0) { $statusSamples[$statusSamples.Count - 1].status } else { $null }
}

$summary = [pscustomobject]@{
    schemaVersion   = 1
    label           = $Label
    collectedAtUtc  = Get-IsoNow
    startedAtUtc    = $started.ToString("o", $invariant)
    durationSeconds = $DurationSeconds
    intervalSeconds = $IntervalSeconds
    sampleIterations = $iteration
    dataRoot        = $dataFull
    outDir          = $outFull
    environment     = $environment
    afterEffects    = $afterEffects
    packages        = $packages
    processNames    = $ProcessNames
    processes       = $processSummaries
    guard           = $guard
    functional      = $functional
    notes           = @($notes)
}
$json = $summary | ConvertTo-Json -Depth 12
[IO.File]::WriteAllText($summaryPath, $json, (New-Object Text.UTF8Encoding($false)))
$hash = Get-Sha256 $summaryPath
Write-Output "summary: $summaryPath"
Write-Output "sha256: $hash"
Write-Output "samples: $($samples.Count) rows, guard status: $statusPresent/$($statusSamples.Count) present"
