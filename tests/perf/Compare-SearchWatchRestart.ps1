#requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $Baseline,
    [Parameter(Mandatory)][string] $Candidate,
    [string] $Fixture,
    [string] $OutputRoot = 'target/search-watch-restart',
    [ValidateRange(1, 12)][int] $Pairs = 5,
    [string] $SeedDatabase,
    [switch] $SkipExpiry
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'The search restart benchmark needs Windows.' }
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$caseRunner = Join-Path $repo 'tests/ui/Run-Case.ps1'
function New-RandomNameFixture {
    $drive = [IO.Path]::GetPathRoot($repo)
    if ($drive -cne 'C:\') { throw 'Generate the C: fixture from a checkout on C: or supply -Fixture.' }
    $folder = [IO.Directory]::CreateDirectory((Join-Path $repo ('target/search-watch-fixture/' + [Guid]::NewGuid().ToString('N'))))
    $marker = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(12)).ToLowerInvariant()
    $partialPaths = [Collections.Generic.List[string]]::new()
    $exactPath = $null
    for ($branch = 0; $branch -lt 64; $branch++) {
        $parent = $folder.CreateSubdirectory(('branch-{0:d2}' -f $branch))
        for ($row = 0; $row -lt 64; $row++) {
            $name = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(16)).ToLowerInvariant()
            $partialMatch = $branch % 8 -eq 3 -and $row -eq 21
            if ($partialMatch) { $name = $name.Insert(14, $marker) }
            $path = Join-Path $parent.FullName "$name.txt"
            [IO.File]::Open($path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
            if ($partialMatch) { $partialPaths.Add([IO.Path]::GetRelativePath($drive, $path)) }
            if ($branch -eq 11 -and $row -eq 45) { $exactPath = [IO.Path]::GetRelativePath($drive, $path) }
        }
    }
    $manifest = Join-Path $folder.FullName 'fixture.json'
    [ordered]@{
        root = $drive
        data_path = $folder.FullName
        total_files = 4096
        cases = @(
            @{ id = 'exact-a'; query = '^' + [regex]::Escape([IO.Path]::GetFileName($exactPath)) + '$'; regex = $true; path = $false; expected = @($exactPath) }
            @{ id = 'partial-8'; query = $marker; regex = $true; path = $false; expected = $partialPaths.ToArray() }
        )
    } | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $manifest -Encoding utf8NoBOM
    $manifest
}

if (!$Fixture) {
    $prior = Join-Path $repo 'target/random-engine/fixture.json'
    $Fixture = if (Test-Path -LiteralPath $prior -PathType Leaf) { $prior } else { New-RandomNameFixture }
}
$data = Get-Content -LiteralPath $Fixture -Raw | ConvertFrom-Json -AsHashtable
$exact = $data.cases | Where-Object id -eq 'exact-a'
$partial = $data.cases | Where-Object id -eq 'partial-8'
if ($data.root -cne 'C:\' -or $data.total_files -ne 4096 -or $exact.expected.Count -ne 1 -or
    $partial.expected.Count -ne 8 -or !$exact.regex -or !$partial.regex) {
    throw 'Use the C:\ benchmark fixture with the 4,096 names and exact-a / partial-8 cases.'
}
foreach ($path in ($exact.expected + $partial.expected)) {
    if (!(Test-Path -LiteralPath (Join-Path $data.root $path) -PathType Leaf)) {
        throw "The fixture file is missing: $path"
    }
}
$binaries = [ordered]@{
    baseline = Get-FileHash -LiteralPath $Baseline
    continuous = Get-FileHash -LiteralPath $Candidate
}
if ($binaries.baseline.Hash -ceq $binaries.continuous.Hash) { throw 'Use distinct builds.' }
$seed = if ($SeedDatabase) { Get-FileHash -LiteralPath $SeedDatabase }
$base = [IO.Directory]::CreateDirectory($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputRoot))
$run = $base.CreateSubdirectory((Get-Date -Format yyyyMMdd-HHmmss) + '-' + [Guid]::NewGuid().ToString('N').Substring(0, 7))

function New-Trial([string] $Arm, [int] $Pair) {
    $directory = $run.CreateSubdirectory("$Pair-$Arm")
    $profile = $directory.CreateSubdirectory('local')
    $cache = $profile.CreateSubdirectory('Altove/search-cache')
    $artifacts = $cache.CreateSubdirectory('ui')
    if ($seed) {
        $copy = Join-Path $cache.FullName 'names-v2.redb'
        Copy-Item -LiteralPath $seed.Path -Destination $copy
        if ((Get-FileHash -LiteralPath $copy).Hash -cne $seed.Hash) { throw 'The seed copy differs.' }
    }
    $workload = Join-Path $artifacts.FullName 'workload.json'
    [ordered]@{
        ExactPattern = '(?:' + $exact.query + ')'
        PartialPattern = '(?:' + $partial.query + ')'
        PartialRows = $partial.expected.Count
        KeepWatcher = $Arm -ne 'baseline'
        ExpireWatcher = $Arm -eq 'expiry'
    } | ConvertTo-Json | Set-Content -LiteralPath $workload -Encoding utf8NoBOM
    [pscustomobject]@{
        arm = $Arm; pair = $Pair; profile = $profile.FullName; artifacts = $artifacts.FullName; workload = $workload
        binary = if ($Arm -eq 'baseline') { $binaries.baseline } else { $binaries.continuous }
    }
}

function Read-Query([string] $Log, $Result) {
    $trace = Get-Content -LiteralPath $Log -Raw
    $restores = [regex]::Matches($trace, '(?m)^altove_perf search_checkpoint_restored ([0-9.]+) ([0-9]+)\r?$')
    $fallbacks = [regex]::Matches($trace, '(?m)^altove_perf search_checkpoint_fallback [0-9.]+ ([0-9]+)\r?$')
    $relisted = @($restores | ForEach-Object { [int] $_.Groups[2].Value })
    $restoreTimes = @($restores | ForEach-Object {
        [double]::Parse($_.Groups[1].Value, [Globalization.CultureInfo]::InvariantCulture)
    })
    [ordered]@{
        rows = $Result.rows
        first_ms = $Result.last_input_to_first_visible_capture_ms + $Result.typing_to_all_results_rendered_ms -
            $Result.last_input_to_all_results_rendered_ms
        confirmed_ms = $Result.typing_to_all_results_rendered_ms
        restored = $restores.Count -gt 0
        fallback = $fallbacks.Count -gt 0
        relisted_directories = $relisted
        fallback_relists = @($fallbacks | ForEach-Object { [int] $_.Groups[1].Value })
        restore_ms = $restoreTimes
    }
}

function Measure-Trial($Trial) {
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path $PSHOME 'pwsh.exe'))
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.WorkingDirectory = $repo
    $start.Environment['ALTOVE_SEARCH_RESTART_RENDER_FIXTURE'] = $Trial.workload
    foreach ($argument in @(
        '-NoLogo', '-NoProfile', '-NonInteractive', '-File', $caseRunner,
        '-Scenario', 'CDriveSearchRender', '-Binary', $Trial.binary.Path, '-Directory', $Trial.artifacts,
        '-SearchProfile', $Trial.profile, '-SearchDiskIndexGiB', '4'
    )) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $completed = $process.WaitForExit(260000)
        if (!$completed) { $process.Kill($true); $process.WaitForExit() }
        Set-Content -LiteralPath (Join-Path $Trial.artifacts 'runner.out') $stdout.GetAwaiter().GetResult()
        Set-Content -LiteralPath (Join-Path $Trial.artifacts 'runner.err') $stderr.GetAwaiter().GetResult()
        if (!$completed -or $process.ExitCode -ne 0) {
            throw "Private desktop trial $($Trial.pair)/$($Trial.arm) did not pass. See $($Trial.artifacts)."
        }
    } finally { $process.Dispose() }

    $timing = Get-Content -LiteralPath (Join-Path $Trial.artifacts 'search-render-timing.json') -Raw |
        ConvertFrom-Json -AsHashtable
    if (!$timing.restart -or !$timing.seeded_profile -or $timing.binary_sha256 -cne $Trial.binary.Hash -or
        $timing.scope -cne $data.root -or $timing.search_index_disk_gib -ne 4 -or
        $timing.search_index_memory_mib -ne 32768 -or $timing.first_query.rows -ne $partial.expected.Count -or
        $timing.second_query.rows -ne $exact.expected.Count -or !$timing.name_index_bytes -or
        $timing.watch_requested -ne ($Trial.arm -ne 'baseline') -or $timing.watch_expired -ne ($Trial.arm -eq 'expiry')) {
        throw "Unexpected benchmark condition. See $($Trial.artifacts)."
    }
    foreach ($file in 'prime-all-results.png', 'first-query-all-results.png', 'second-query-all-results.png') {
        if (!(Test-Path -LiteralPath (Join-Path $Trial.artifacts $file) -PathType Leaf)) {
            throw "Missing captured frame $file. See $($Trial.artifacts)."
        }
    }
    $primeLog = Get-Content -LiteralPath (Join-Path $Trial.artifacts 'prime-stderr.log') -Raw
    $saved = [regex]::Matches($primeLog, '(?m)^altove_perf search_checkpoint_saved ([0-9.]+) ([0-9]+)\r?$')
    [ordered]@{
        arm = $Trial.arm; pair = $Trial.pair; artifacts = $Trial.artifacts; profile = $Trial.profile
        watcher_pids = $timing.watch_pids; watcher_bytes = $timing.watch_working_set_bytes
        name_index_bytes = $timing.name_index_bytes
        close_ms = $timing.close_ms
        prime_checkpoints = @($saved | ForEach-Object {
            [ordered]@{
                elapsed_ms = [double]::Parse($_.Groups[1].Value, [Globalization.CultureInfo]::InvariantCulture)
                directories = [int] $_.Groups[2].Value
            }
        })
        partial = Read-Query (Join-Path $Trial.artifacts 'partial-stderr.log') $timing.first_query
        exact = Read-Query (Join-Path $Trial.artifacts 'stderr.log') $timing.second_query
    }
}

function Median([double[]] $Values) {
    $sorted = @($Values | Sort-Object)
    $middle = [int][math]::Floor($sorted.Count / 2)
    if ($sorted.Count % 2) { return $sorted[$middle] }
    ($sorted[$middle - 1] + $sorted[$middle]) / 2
}

$trials = @(
    for ($pair = 1; $pair -le $Pairs; $pair++) {
        $order = if ($pair % 2) { 'baseline', 'continuous' } else { 'continuous', 'baseline' }
        foreach ($arm in $order) { New-Trial $arm $pair }
    }
    if (!$SkipExpiry) { New-Trial 'expiry' 1 }
)
$samples = @(
    foreach ($trial in $trials) {
        $result = Measure-Trial $trial
        Write-Host ('{0}/{1}: partial first {2:N1} ms / final {3:N1} ms, exact first {4:N1} ms / final {5:N1} ms' -f
            $trial.pair, $trial.arm, $result.partial.first_ms, $result.partial.confirmed_ms,
            $result.exact.first_ms, $result.exact.confirmed_ms)
        $result
    }
)
$summary = [ordered]@{}
foreach ($arm in @($trials.arm | Select-Object -Unique)) {
    $group = @($samples | Where-Object arm -eq $arm)
    $summary[$arm] = [ordered]@{
        watcher_median_bytes = Median @($group.watcher_bytes)
        index_median_bytes = Median @($group.name_index_bytes)
        primed_samples = @($group | Where-Object { $_.prime_checkpoints.Count -gt 0 }).Count
        prime_close_median_ms = Median @($group | ForEach-Object { $_.close_ms.prime })
    }
    foreach ($query in 'partial', 'exact') {
        $rows = @($group | ForEach-Object { $_[$query] })
        $relisted = @($rows | Where-Object restored | ForEach-Object { $_.relisted_directories[0] })
        $summary[$arm][$query] = [ordered]@{
            first_median_ms = Median @($rows.first_ms)
            confirmed_median_ms = Median @($rows.confirmed_ms)
            restored_samples = @($rows | Where-Object restored).Count
            fallback_samples = @($rows | Where-Object fallback).Count
            relisted_median_directories = if ($relisted.Count) { Median $relisted }
        }
    }
}
$acceptance = [ordered]@{}
foreach ($query in 'partial', 'exact') {
    $before = $summary.baseline[$query]
    $after = $summary.continuous[$query]
    $acceptance[$query] = [ordered]@{
        restores = $after.restored_samples -eq $Pairs
        first_no_slower = $after.first_median_ms -le $before.first_median_ms
        confirmed_faster = $after.confirmed_median_ms -lt $before.confirmed_median_ms
        expiry_falls_back = if (!$SkipExpiry) { $summary.expiry[$query].fallback_samples -eq 1 }
    }
}
[ordered]@{ dataset = $data; binaries = $binaries; seed = $seed; summary = $summary; acceptance = $acceptance; samples = $samples } |
    ConvertTo-Json -Depth 18 | Set-Content -LiteralPath (Join-Path $run.FullName 'report.json') -Encoding utf8NoBOM
Write-Output (Join-Path $run.FullName 'report.json')
