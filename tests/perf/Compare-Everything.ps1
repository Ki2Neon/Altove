#requires -Version 7.4
[CmdletBinding()]
param(
    [ValidateRange(110, 1000000)]
    [int] $Rows = 10000,
    [ValidateRange(1, 1000)]
    [int] $Repetitions = 30,
    [ValidateRange(1, 100)]
    [int] $Warmups = 3,
    [ValidateRange(1, 600)]
    [int] $IndexWaitSeconds = 120,
    [ValidateRange(0, 120)]
    [int] $IndexSettleSeconds = 0,
    [string] $ArtifactDirectory,
    [string] $EverythingExe,
    [switch] $InstalledIndex,
    [switch] $LiveCDrive,
    [switch] $MetadataUpdates,
    [switch] $MembershipUpdates,
    [switch] $RestartCache,
    [switch] $PrimeRestartCache,
    [ValidateRange(1, 20)]
    [int] $RestartPairs = 5,
    [ValidateRange(1, 32)]
    [int] $RestartCacheGiB = 4,
    [ValidateSet('name-exact', 'path-suffix', IgnoreCase = $false)]
    [string] $RestartFirstCase = 'name-exact',
    [switch] $EverythingOnly,
    [switch] $UseDefaultIndexMemoryLimit,
    [string] $AltoveTestExe
)

$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::Is64BitProcess) {
    throw 'Run the benchmark in 64-bit PowerShell on Windows.'
}
$withUpdates = $MetadataUpdates -or $MembershipUpdates
if ($withUpdates -and (-not $LiveCDrive -or ($MetadataUpdates -and $MembershipUpdates))) {
    throw 'Choose one controlled update mode with -LiveCDrive.'
}
$restartMode = $RestartCache -or $PrimeRestartCache
if ($restartMode -and (-not $LiveCDrive -or $withUpdates -or $EverythingOnly -or $UseDefaultIndexMemoryLimit -or
    ($RestartCache -and $PrimeRestartCache))) {
    throw 'Choose one restart cache mode with -LiveCDrive, both engines, unlimited test memory, and no controlled updates.'
}
if ($LiveCDrive) { $InstalledIndex = $true }
$repository = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
if (!$EverythingOnly -and !(Select-String -LiteralPath (Join-Path $repository 'src/search/benchmark.rs') -SimpleMatch 'fn everything_comparison(' -Quiet)) {
    throw 'Run this historical folder-enumeration comparison from the v1.0.16 checkout. Use Compare-ParallelSearch.ps1 -CompareMftPostings to measure the current search engine.'
}
if (-not $ArtifactDirectory) {
    $ArtifactDirectory = Join-Path $repository 'target/everything-bench'
}
$ArtifactDirectory = [IO.Path]::GetFullPath($ArtifactDirectory)
$runDirectory = Join-Path $ArtifactDirectory ([DateTime]::UtcNow.ToString('yyyyMMdd-HHmmss-fffffff'))
$profileDirectory = Join-Path $runDirectory 'local-app-data'
$null = [IO.Directory]::CreateDirectory($profileDirectory)

function Get-AltoveTestExecutable {
    $previousBuildDir = $env:CARGO_BUILD_BUILD_DIR
    Push-Location $repository
    try {
        if (-not $previousBuildDir) {
            $env:CARGO_BUILD_BUILD_DIR = Join-Path $repository 'target'
        }
        $cargoTarget = Join-Path $repository 'target/ui-test-build'
        $messages = cargo test --locked --release --target-dir $cargoTarget --no-run --bin altove --message-format=json
        if ($LASTEXITCODE -ne 0) {
            $messages | ForEach-Object {
                $event = $_ | ConvertFrom-Json
                if ($event.reason -eq 'compiler-message') { Write-Host $event.message.rendered }
            }
            throw 'Building the Altove search benchmark failed.'
        }
        $test = $messages | ForEach-Object { $_ | ConvertFrom-Json } | Where-Object {
            $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'altove' -and $_.profile.test -and $_.executable
        } | Select-Object -Last 1
        if (-not $test) { throw 'Cargo did not report the Altove test executable.' }
        $test.executable
    } finally {
        $env:CARGO_BUILD_BUILD_DIR = $previousBuildDir
        Pop-Location
    }
}

function Invoke-AltoveBenchmark([string] $Executable, [string] $InputPath, [string] $OutputPath,
    [string] $Profile = $profileDirectory, [string] $LogPrefix = (Join-Path $runDirectory 'altove')) {
    $process = [Diagnostics.ProcessStartInfo]::new([IO.Path]::GetFullPath($Executable))
    $process.CreateNoWindow = $true
    $process.UseShellExecute = $false
    $process.WorkingDirectory = $repository
    $process.RedirectStandardOutput = $true
    $process.RedirectStandardError = $true
    $process.StandardOutputEncoding = [Text.Encoding]::UTF8
    $process.StandardErrorEncoding = [Text.Encoding]::UTF8
    foreach ($argument in @('search::benchmark::everything_comparison', '--exact', '--ignored', '--nocapture', '--test-threads=1')) {
        $process.ArgumentList.Add($argument)
    }
    $process.Environment['ALTOVE_SEARCH_BENCH_INPUT'] = $InputPath
    $process.Environment['ALTOVE_SEARCH_BENCH_OUTPUT'] = $OutputPath
    $process.Environment['LOCALAPPDATA'] = $Profile
    if ($UseDefaultIndexMemoryLimit) {
        $null = $process.Environment.Remove('ALTOVE_TEST_UNLIMITED_SEARCH_MEMORY')
    } else {
        $process.Environment['ALTOVE_TEST_UNLIMITED_SEARCH_MEMORY'] = '1'
    }
    $child = [Diagnostics.Process]::Start($process)
    try {
        # Write diagnostics after the process exits, so the drive watcher
        # does not see our own benchmark output during the timed requests.
        $stdout = $child.StandardOutput.ReadToEndAsync()
        $stderr = $child.StandardError.ReadToEndAsync()
        $child.WaitForExit()
        [IO.File]::WriteAllText("$LogPrefix.stdout.log", $stdout.GetAwaiter().GetResult())
        [IO.File]::WriteAllText("$LogPrefix.stderr.log", $stderr.GetAwaiter().GetResult())
        if ($child.ExitCode -ne 0 -or -not [IO.File]::Exists($OutputPath)) {
            throw "Altove benchmark failed with exit code $($child.ExitCode). See $LogPrefix.stderr.log."
        }
    } finally {
        $child.Dispose()
    }
}

function Get-Percentiles([double[]] $Samples) {
    [Array]::Sort($Samples)
    [ordered] @{
        p50 = $Samples[[int][Math]::Ceiling(0.50 * $Samples.Length) - 1]
        p95 = $Samples[[int][Math]::Ceiling(0.95 * $Samples.Length) - 1]
    }
}

function Invoke-EverythingCase($Sdk, [string] $Scope, $Case) {
    $modifier = if ($Case.path) { 'path' } else { 'nopath' }
    if ($Case.directory) { $Scope = $Scope -replace '^file:', 'folder:' }
    $expression = if ($Case.everything_term) {
        "$Scope $($Case.everything_term)"
    } else {
        '{0} {1}:"{2}"' -f $Scope, $modifier, $Case.query
    }
    $sample = $Sdk.Search($expression, 100, $true)
    $actual = @($sample.Paths | ForEach-Object { [IO.Path]::GetRelativePath($corpus, $_) } | Sort-Object)
    $expected = @($Case.expected | Sort-Object)
    $actualPaths = $actual -join "`n"
    $expectedPaths = $expected -join "`n"
    $samePaths = if ($LiveCDrive) { $actualPaths -ieq $expectedPaths } else { $actualPaths -ceq $expectedPaths }
    if ($sample.Total -ne $expected.Count -or -not $samePaths) {
        throw "Everything returned $($sample.Total) matches for '$expression'; expected $($expected.Count) exact paths."
    }
    [ordered] @{ ipc_ms = $sample.IpcMs; finished_ms = $sample.FinishedMs }
}

function Add-LiveExpectedPaths($Sdk, [string] $Scope, $Case) {
    $sample = $Sdk.Search("$Scope $($Case.everything_term)", 100, $true)
    if ($sample.Total -gt 100 -or ($sample.Total -eq 0) -ne ($Case.id -eq 'name-miss')) {
        throw "The live comparison fixture returned $($sample.Total) paths for $($Case.id)."
    }
    $Case.expected = @(
        foreach ($path in $sample.Paths) {
            if (-not $path.StartsWith('C:\Windows\', [StringComparison]::OrdinalIgnoreCase)) {
                throw "The live comparison returned a path outside the Windows directory for $($Case.id)."
            }
            [IO.Path]::GetRelativePath('C:\', $path)
        }
    )
    $Case
}

function Get-LiveDriveCases($Sdk, [string] $Scope) {
    $cases = @(
        @{ id = 'name-exact'; query = '^taskmgr\.exe$'; path = $false; regex = $true; everything_term = 'nopath:regex:"^taskmgr\.exe$"' },
        @{ id = 'name-substring'; query = 'dismhost'; path = $false; regex = $true; everything_term = 'nopath:"dismhost"' },
        @{ id = 'path-exact'; query = '^Windows\\System32\\taskmgr\.exe$'; path = $true; regex = $true; everything_term = 'path:regex:"^C:\\Windows\\System32\\taskmgr\.exe$"' },
        @{ id = 'path-family'; query = '^Windows\\System32\\WindowsPowerShell\\v1\.0\\[^\\]*\.exe$'; path = $true; regex = $true; everything_term = 'path:regex:"^C:\\Windows\\System32\\WindowsPowerShell\\v1\.0\\[^\\]*\.exe$"' },
        @{ id = 'path-suffix'; query = 'Windows\\System32\\drivers\\etc\\hosts$'; path = $true; regex = $true; everything_term = 'path:regex:"Windows\\System32\\drivers\\etc\\hosts$"' },
        @{ id = 'name-miss'; query = 'altove-c-root-probe-miss-349785231'; path = $false; regex = $true; everything_term = 'nopath:"altove-c-root-probe-miss-349785231"' }
    )
    foreach ($case in $cases) {
        Add-LiveExpectedPaths $Sdk $Scope $case
    }
}

function Invoke-RestartComparison($Sdk, [string] $Scope, $Case) {
    $primeCase = Add-LiveExpectedPaths $Sdk $Scope @{
        id = 'prime-different-name'; query = '^fsutil\.exe$'; path = $false; regex = $true
        everything_term = 'nopath:regex:"^fsutil\.exe$"'
    }
    $pairs = if ($PrimeRestartCache) { 1 } else { $RestartPairs }
    $runs = for ($pair = 0; $pair -lt $pairs; $pair++) {
        $order = if ($PrimeRestartCache) { @($RestartCacheGiB) }
        elseif ($pair % 2 -eq 0) { @(0, $RestartCacheGiB) } else { @($RestartCacheGiB, 0) }
        foreach ($diskGiB in $order) {
            $mode = if ($diskGiB -eq 0) { 'disabled' } else { 'enabled' }
            $trial = Join-Path $runDirectory ('pair-{0:D2}-{1}' -f ($pair + 1), $mode)
            $profile = Join-Path $trial 'local-app-data'
            $null = [IO.Directory]::CreateDirectory($profile)
            $phases = [ordered]@{ prime = $primeCase }
            if (-not $PrimeRestartCache) { $phases.measure = $Case }
            foreach ($phase in $phases.Keys) {
                @{
                    root = $corpus; repetitions = 0; warmups = 0; live = $true
                    cases = @($phases[$phase]); restart = @{ phase = $phase; disk_index_gib = $diskGiB }
                } | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $trial "$phase.input.json") -Encoding utf8NoBOM
            }
            $phaseResults = @{}
            foreach ($phase in $phases.Keys) {
                $output = Join-Path $trial "$phase.json"
                Invoke-AltoveBenchmark $testSnapshot (Join-Path $trial "$phase.input.json") $output $profile (Join-Path $trial $phase)
                $value = Get-Content -Raw -LiteralPath $output | ConvertFrom-Json -AsHashtable
                if ($value.restart.phase -cne $phase -or $value.restart.disk_index_gib -ne $diskGiB -or
                    -not $value.unlimited_index_memory -or $null -eq $value.cold.first_nonempty) {
                    throw "The Altove test executable did not run the requested $phase phase for disk index $mode."
                }
                if ($phase -eq 'prime' -and $diskGiB -gt 0 -and $null -eq $value.restart.disk_flush_ms) {
                    throw 'The enabled prime phase did not confirm the disk index flush.'
                }
                if ($phase -eq 'measure' -and @($value.cold.ordered_relative_paths).Count -ne $Case.expected.Count) {
                    throw 'Use a benchmark build that records the final result order for restart comparisons.'
                }
                $phaseResults[$phase] = $value
            }
            if ($PrimeRestartCache) {
                return [ordered]@{
                    scope = $corpus
                    prepared_profile = $profile
                    prime_query = $primeCase.query
                    prime_matches = $primeCase.expected.Count
                    prime = $phaseResults.prime.cold
                    disk_index_gib = $diskGiB
                    disk_flush_ms = $phaseResults.prime.restart.disk_flush_ms
                    altove_test_sha256 = (Get-FileHash -LiteralPath $testSnapshot).Hash
                    everything_version = $everythingVersion
                    altove_unlimited_index_memory = $true
                }
            }
            [ordered]@{
                pair = $pair + 1
                mode = $mode
                disk_index_gib = $diskGiB
                prime = $phaseResults.prime.cold
                disk_flush_ms = $phaseResults.prime.restart.disk_flush_ms
                measure = $phaseResults.measure.cold
                everything = Invoke-EverythingCase $Sdk $Scope $Case
            }
            Write-Host "Restart pair $($pair + 1)/$RestartPairs, disk index $mode complete"
        }
    }
    $summaries = foreach ($mode in 'disabled', 'enabled') {
        $samples = @($runs | Where-Object { $_.mode -eq $mode })
        $diskResults = @($samples | Where-Object { $null -ne $_.measure.first_disk })
        [ordered]@{
            mode = $mode
            repetitions = $samples.Count
            nonempty_disk_previews = $diskResults.Count
            disk_previews_first = @($samples | Where-Object { $_.measure.first_nonempty.source -ceq 'disk_batch' }).Count
            disk_previews_match_everything = @($diskResults | Where-Object { $_.measure.first_disk.matches_everything -eq $true }).Count
            altove_first_nonempty_ms = Get-Percentiles @($samples.measure.first_nonempty.ms)
            altove_first_disk_ms = if ($diskResults.Count -gt 0) { Get-Percentiles @($diskResults.measure.first_disk.ms) }
            altove_finished_ms = Get-Percentiles @($samples.measure.finished_ms)
            prime_disk_flush_ms = if ($mode -eq 'enabled') { Get-Percentiles @($samples.disk_flush_ms) }
        }
    }
    $rankChecks = for ($pair = 1; $pair -le $RestartPairs; $pair++) {
        $samples = @($runs | Where-Object { $_.pair -eq $pair })
        [ordered]@{
            pair = $pair
            final_order_matches = ($samples[0].measure.ordered_relative_paths -join "`n") -ceq
                ($samples[1].measure.ordered_relative_paths -join "`n")
        }
    }
    [ordered]@{
        scope = $corpus
        workload = 'first request after restarting with the profile from a different prime request'
        prime_query = $primeCase.query
        prime_matches = $primeCase.expected.Count
        measured_case = $Case.id
        measured_query = $Case.query
        matches = $Case.expected.Count
        top_limit = 100
        pairs = $RestartPairs
        altove_unlimited_index_memory = $true
        altove_test_sha256 = (Get-FileHash -LiteralPath $testSnapshot).Hash
        everything_version = $everythingVersion
        everything_index_mode = 'installed'
        everything_ipc_ms = Get-Percentiles @($runs.everything.ipc_ms)
        everything_finished_ms = Get-Percentiles @($runs.everything.finished_ms)
        rank_checks = @($rankChecks)
        modes = @($summaries)
        samples = @($runs)
    }
}

function New-EverythingStartInfo([string] $Executable, [string] $Name, [string] $CorpusPath) {
    $sandbox = Join-Path $runDirectory 'everything'
    $null = [IO.Directory]::CreateDirectory($sandbox)
    $exe = Join-Path $sandbox 'Everything.exe'
    $ini = Join-Path $sandbox 'Everything.ini'
    Copy-Item -LiteralPath $Executable -Destination $exe
    @"
[Everything]
app_data=0
run_as_admin=0
stop_service_on_exit=0
allow_http_server=0
allow_etp_server=0
show_tray_icon=0
check_for_updates_on_startup=0
auto_include_fixed_volumes=0
auto_include_removable_volumes=0
auto_include_fixed_refs_volumes=0
auto_include_removable_refs_volumes=0
auto_include_fixed_fat_volumes=0
auto_include_removable_fat_volumes=0
auto_include_remote_volumes=0
folders=$CorpusPath
folder_monitor_changes=0
"@ | Set-Content -LiteralPath $ini -Encoding utf8BOM
    $process = [Diagnostics.ProcessStartInfo]::new($exe)
    $process.CreateNoWindow = $true
    $process.UseShellExecute = $false
    $process.WorkingDirectory = $sandbox
    foreach ($argument in @('-instance', $Name, '-config', $ini, '-startup')) {
        $process.ArgumentList.Add($argument)
    }
    $process.Environment['APPDATA'] = $sandbox
    $process.Environment['LOCALAPPDATA'] = $sandbox
    $process
}

if (-not ('EverythingInstance' -as [type])) {
    Add-Type -Path (Join-Path $PSScriptRoot 'EverythingInstance.cs')
}
if (-not $EverythingExe) {
    $EverythingExe = Join-Path $env:ProgramFiles 'Everything/Everything.exe'
    if (-not (Test-Path -LiteralPath $EverythingExe -PathType Leaf)) {
        throw 'Specify the local x64 Everything.exe with -EverythingExe.'
    }
}
$testSnapshot = if (-not $EverythingOnly) {
    if (-not $AltoveTestExe) { $AltoveTestExe = Get-AltoveTestExecutable }
    $snapshot = Join-Path $runDirectory 'altove-test.exe'
    Copy-Item -LiteralPath $AltoveTestExe -Destination $snapshot
    $snapshot
}
$everythingVersion = [Diagnostics.FileVersionInfo]::GetVersionInfo([IO.Path]::GetFullPath($EverythingExe)).FileVersion

$updateFixture = if ($withUpdates) {
    if (-not ('BenchmarkUpdates' -as [type])) {
        Add-Type -Path (Join-Path $PSScriptRoot 'BenchmarkUpdates.cs')
    }
    $fixtureTarget = [IO.Directory]::CreateDirectory((Join-Path $repository 'target'))
    if ([IO.Path]::GetPathRoot($fixtureTarget.FullName) -ine 'C:\' -or
        ($fixtureTarget.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'The controlled update fixture needs a local project target directory on C:.'
    }
    $fixtureDirectory = $fixtureTarget.CreateSubdirectory('everything-updates-' + [Guid]::NewGuid().ToString('N'))
    $fixture = Join-Path $fixtureDirectory.FullName 'fixture.dat'
    if ($MetadataUpdates) { [IO.File]::Open($fixture, [IO.FileMode]::CreateNew).Dispose() }
    $fixture
}

# Reuse completed data while keeping both isolated indexes cold for each run.
$corpus = if ($LiveCDrive) { 'C:\' } else { Join-Path $ArtifactDirectory "corpus-v2-$Rows" }
$marker = "$corpus.ready"
$corpusCreated = -not $LiveCDrive -and -not [IO.File]::Exists($marker)
if ($corpusCreated) {
    [EverythingInstance]::CreateCorpus($corpus, $Rows)
    [IO.File]::WriteAllText($marker, [string] $Rows)
}
$scope = if ($InstalledIndex) { 'file: "{0}\"' -f $corpus.TrimEnd('\') } else { 'file:' }
$instanceName = if (-not $InstalledIndex) { 'AltoveBench' + [Guid]::NewGuid().ToString('N') }
$isolatedStart = if (-not $InstalledIndex) { New-EverythingStartInfo $EverythingExe $instanceName $corpus }
$sdk = [EverythingInstance]::new($instanceName)
$isolated = $null
try {
    $catchup = [Diagnostics.Stopwatch]::StartNew()
    if ($isolatedStart) { $isolated = [Diagnostics.Process]::Start($isolatedStart) }
    $indexed = 0
    do {
        if ($isolated -and $isolated.HasExited) {
            throw "Isolated Everything exited with code $($isolated.ExitCode)."
        }
        if ($sdk.IsReady()) { $indexed = $sdk.Search($scope, 0, $false).Total }
        if (($LiveCDrive -and $indexed -gt 0) -or (-not $LiveCDrive -and $indexed -eq $Rows)) { break }
        if ((-not $LiveCDrive -and $indexed -gt $Rows) -or $catchup.Elapsed.TotalSeconds -ge $IndexWaitSeconds) {
            throw "Everything indexed $indexed of $Rows files in '$corpus'. Check the instance and its indexing scope."
        }
        Start-Sleep -Milliseconds 20
    } while ($true)
    $catchup.Stop()
    if (-not $InstalledIndex -and $sdk.Search(('file: "{0}\"' -f $corpus.TrimEnd('\')), 0, $false).Total -ne $Rows) {
        throw 'The isolated Everything index contains files outside of the benchmark scope.'
    }

    $cases = if ($PrimeRestartCache) {
        @()
    } elseif ($LiveCDrive) {
        @(Get-LiveDriveCases $sdk $scope)
    } else { @(
        @{ id = 'name-1'; query = 'ZVPKX'; path = $false; regex = $true; expected = @([EverythingInstance]::RelativePath(0)) },
        @{ id = 'name-100'; query = 'vzyqm'; path = $false; regex = $true; expected = @(10..109 | ForEach-Object { [EverythingInstance]::RelativePath($_) }) },
        @{ id = 'name-0'; query = 'zqxbj'; path = $false; regex = $true; expected = @() },
        @{ id = 'path-10'; query = 'jqtwr-box\\data'; path = $true; regex = $true; everything_term = 'path:"jqtwr-box\data"'; expected = @(0..9 | ForEach-Object { [EverythingInstance]::RelativePath($_) }) },
        @{ id = 'name-1-char'; query = 'P'; path = $false; regex = $true; expected = @([EverythingInstance]::RelativePath(0)) },
        @{ id = 'name-2-char'; query = 'PK'; path = $false; regex = $true; expected = @([EverythingInstance]::RelativePath(0)) },
        @{ id = 'name-japanese'; query = '設計doc'; path = $false; regex = $true; expected = @([EverythingInstance]::RelativePath(1)) },
        @{ id = 'name-exact'; query = 'DATA-ZVPKX.TXT'; path = $false; expected = @([EverythingInstance]::RelativePath(0)) },
        @{ id = 'name-1-char-100'; query = 'Q'; path = $false; regex = $true; expected = @(10..109 | ForEach-Object { [EverythingInstance]::RelativePath($_) }) },
        @{ id = 'folder-exact'; query = 'JQTWR-BOX'; path = $false; directory = $true; expected = @('jqtwr-box') }
    ) }
    if ($restartMode) {
        $report = Invoke-RestartComparison $sdk $scope ($cases | Where-Object { $_.id -ceq $RestartFirstCase })
        $report.corpus_files = $indexed
        $report.everything_indexed_files_at_end = $sdk.Search($scope, 0, $false).Total
        $reportPath = Join-Path $runDirectory 'report.json'
        $report | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $reportPath -Encoding utf8NoBOM
        $report | ConvertTo-Json -Depth 10
        Write-Host "Report: $reportPath"
        if ($RestartCache -and @($report.rank_checks | Where-Object { -not $_.final_order_matches }).Count -gt 0) {
            throw "The disk-enabled and disabled runs produced different final ranks. See $reportPath."
        }
        return
    }
    $altoveUpdates = $null
    $altove = if (-not $EverythingOnly) {
        $input = Join-Path $runDirectory 'input.json'
        $altoveOutput = Join-Path $runDirectory 'altove.json'
        $manifest = @{
            root = $corpus; repetitions = $Repetitions; warmups = $Warmups
            cases = $cases; live = [bool]$LiveCDrive
            index_settle_seconds = $IndexSettleSeconds
        }
        $writer = if ($withUpdates) { [BenchmarkUpdates]::new($updateFixture, [bool]$MembershipUpdates) }
        try {
            if ($writer) {
                $manifest.controlled_updates = @{
                    start_event = $writer.StartName
                    first_update_event = $writer.FirstUpdateName
                    stop_event = $writer.StopName
                    round_interval_ms = [BenchmarkUpdates]::RoundIntervalMs
                }
            }
            $manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $input -Encoding utf8NoBOM
            Invoke-AltoveBenchmark $testSnapshot $input $altoveOutput
            if ($writer) { $altoveUpdates = $writer.Finish() }
            Get-Content -Raw -LiteralPath $altoveOutput | ConvertFrom-Json -AsHashtable
        } finally {
            if ($writer) { $writer.Dispose() }
        }
    }

    $everythingSamples = @{}
    foreach ($case in $cases) { $everythingSamples[$case.id] = [Collections.Generic.List[object]]::new() }
    for ($i = 0; $i -lt $Warmups; $i++) {
        foreach ($case in $cases) { $null = Invoke-EverythingCase $sdk $scope $case }
    }
    $everythingUpdates = $null
    $writer = if ($withUpdates) { [BenchmarkUpdates]::new($updateFixture, [bool]$MembershipUpdates) }
    try {
        if ($writer) { $writer.Begin() }
        for ($i = 0; $i -lt $Repetitions; $i++) {
            if ($writer) { $round = [Diagnostics.Stopwatch]::StartNew() }
            foreach ($case in $cases) { $everythingSamples[$case.id].Add((Invoke-EverythingCase $sdk $scope $case)) }
            if ($writer) {
                $pauseMs = [BenchmarkUpdates]::RoundIntervalMs - $round.Elapsed.TotalMilliseconds
                if ($pauseMs -gt 0) { Start-Sleep -Milliseconds $pauseMs }
            }
        }
        if ($writer) { $everythingUpdates = $writer.Finish() }
    } finally {
        if ($writer) { $writer.Dispose() }
    }
    $indexedAfter = if ($LiveCDrive) { $sdk.Search($scope, 0, $false).Total } else { $indexed }

    $comparisons = for ($i = 0; $i -lt $cases.Count; $i++) {
        $case = $cases[$i]
        $altoveSamples = if ($altove) { $altove.warm[$i].timings }
        $samples = $everythingSamples[$case.id]
        [ordered] @{
            id = $case.id
            query = $case.query
            kind = if ($case.directory) { 'directory' } else { 'file' }
            matches = $case.expected.Count
            altove_first_ms = if ($altove) { Get-Percentiles @($altoveSamples.first_ms) }
            altove_finished_ms = if ($altove) { Get-Percentiles @($altoveSamples.finished_ms) }
            everything_ipc_ms = Get-Percentiles @($samples.ipc_ms)
            everything_finished_ms = Get-Percentiles @($samples.finished_ms)
            everything_samples = $samples
        }
    }
    $report = [ordered] @{
        corpus_files = $indexed
        scope = if ($LiveCDrive) { 'C:\' } else { 'synthetic' }
        everything_indexed_files_at_end = $indexedAfter
        logical_processors = [Environment]::ProcessorCount
        os = [Runtime.InteropServices.RuntimeInformation]::OSDescription
        repetitions = $Repetitions
        warmups = $Warmups
        top_limit = 100
        corpus_created = $corpusCreated
        altove_cold_request_ms = $altove.cold
        altove_cold_process_cpu_ms = $altove.cold_cpu_ms
        altove_preparation_ms = $altove.preparation_ms
        altove_name_index_ready = $altove.name_index_ready
        altove_unlimited_index_memory = $altove.unlimited_index_memory
        altove_cold_effective_cores = if ($altove) { $altove.cold_cpu_ms / $altove.cold.finished_ms }
        altove_catalogue_threads_override = $env:ALTOVE_TEST_CATALOGUE_THREADS
        altove_test_sha256 = if ($testSnapshot) { (Get-FileHash -LiteralPath $testSnapshot).Hash }
        everything_index_mode = if ($InstalledIndex) { 'installed' } else { 'isolated-folder' }
        everything_index_ready_ms = $catchup.Elapsed.TotalMilliseconds
        everything_version = $everythingVersion
        everything_exe_sha256 = (Get-FileHash -LiteralPath $EverythingExe).Hash
        controlled_updates = if ($withUpdates) {
            [ordered] @{
                mode = if ($MetadataUpdates) { 'metadata-only' } else { 'file-membership' }
                update_interval_ms = [BenchmarkUpdates]::UpdateIntervalMs
                round_interval_ms = [BenchmarkUpdates]::RoundIntervalMs
                altove_updates = $altoveUpdates
                everything_updates = $everythingUpdates
            }
        }
        queries = @($comparisons)
    }
    $reportPath = Join-Path $runDirectory 'report.json'
    $report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $reportPath -Encoding utf8NoBOM
    $report | ConvertTo-Json -Depth 8
    Write-Host "Report: $reportPath"
} finally {
    $sdk.Dispose()
    if ($isolated) {
        if (-not $isolated.HasExited) {
            # The process handle belongs to the private executable we just launched.
            $isolated.Kill()
            $isolated.WaitForExit()
        }
        $isolated.Dispose()
    }
}
