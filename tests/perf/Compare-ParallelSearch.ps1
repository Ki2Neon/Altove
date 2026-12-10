#requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $Binary,
    [string] $BaselineBinary,
    [string] $Fixture,
    [string] $SeedDatabase,
    [string] $OutputRoot = 'target/parallel-search',
    [ValidateRange(1, 99)][int] $Pairs = 11,
    [ValidateRange(1, 999)][int] $StartPair = 1,
    [ValidateSet('baseline', 'catalogue', 'vectors', 'both', 'mft')][string[]] $Modes = @('baseline','catalogue','vectors'),
    [ValidateSet('exact', 'partial', 'common', 'miss')][string[]] $Cases = @('exact','partial','common','miss'),
    [ValidateSet('clean', 'restart', 'warm')][string[]] $Phases = @('clean','restart','warm'),
    [ValidatePattern('^[a-zA-Z]$')][string] $CommonCharacter = 'q',
    [switch] $GroupedRestart,
    [switch] $CompareMft,
    [switch] $CompareMftFinal,
    [switch] $CompareMftPrepared,
    [switch] $CompareMftPostings,
    [switch] $MftHardLink,
    [switch] $MftMultiple,
    [switch] $MftReplay,
    [switch] $DirectoryIoProfile,
    [Alias('UseDefaultIndexMemoryLimit')][switch] $Use180MiBIndexMemoryLimit
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'The private desktop benchmark needs Windows.' }
if ($BaselineBinary -and !$CompareMftPostings) {
    throw 'Use -BaselineBinary with -CompareMftPostings.'
}
if ($CompareMftPostings) {
    if ($CompareMftPrepared -or $MftReplay) { throw 'Choose either the production postings or the experimental prepared MFT path.' }
    $CompareMft = $true
    $CompareMftFinal = $true
}
if ($CompareMftPrepared -and (!$CompareMft -or !$CompareMftFinal)) {
    throw 'Use -CompareMftPrepared together with -CompareMft and -CompareMftFinal.'
}
if ($MftReplay -and (!$CompareMftPrepared -or $MftHardLink -or $MftMultiple)) {
    throw 'Use -MftReplay with -CompareMftPrepared and without -MftHardLink or -MftMultiple.'
}
if ($MftMultiple -and !$CompareMftFinal) { throw 'Use -MftMultiple together with -CompareMftFinal.' }
if ($MftHardLink -and !$CompareMft) { throw 'Use -MftHardLink together with -CompareMft.' }
if ($CompareMftFinal -and !$CompareMft) { throw 'Use -CompareMftFinal together with -CompareMft.' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    $elevated = [Security.Principal.WindowsPrincipal]::new($identity).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
} finally { $identity.Dispose() }
if ($CompareMft) {
    if (!$elevated) { throw 'Use -CompareMft from an already elevated PowerShell. The benchmark does not request elevation.' }
    if ($Fixture -or $SeedDatabase -or $GroupedRestart -or $PSBoundParameters.ContainsKey('Modes') -or
        $PSBoundParameters.ContainsKey('Cases') -or $PSBoundParameters.ContainsKey('Phases')) {
        throw 'MFT comparisons create their own exact and miss cases, phases, and isolated profiles.'
    }
    $Modes = @('baseline', 'mft')
    $Cases = @('exact', 'miss')
    $Phases = if ($CompareMftPostings) { @('restart', 'warm') } else { @('clean') }
    if (!$PSBoundParameters.ContainsKey('Pairs')) { $Pairs = 2 }
    if (!$PSBoundParameters.ContainsKey('OutputRoot')) {
        $OutputRoot = if ($CompareMftPostings) { 'target/mft-postings-search' }
        elseif ($MftReplay) { 'target/mft-replay-search' }
        elseif ($CompareMftPrepared) { 'target/mft-prepared-search' }
        elseif ($CompareMftFinal) { 'target/mft-final-search' }
        else { 'target/mft-layout-search' }
    }
} elseif ($elevated) {
    throw 'Run from a standard, non-elevated Windows process.'
} elseif ($Modes -contains 'mft') {
    throw 'Use -CompareMft for the MFT comparison.'
}
if ($Modes -notcontains 'baseline' -or ($Modes | Select-Object -Unique).Count -ne $Modes.Count -or
    ($Cases | Select-Object -Unique).Count -ne $Cases.Count -or ($Phases | Select-Object -Unique).Count -ne $Phases.Count) {
    throw 'Include baseline and use unique modes, cases, and phases.'
}
if ($SeedDatabase -and $Phases -contains 'clean') { throw 'Use a seed with restart/warm only. Clean trials need an empty profile.' }
if ($GroupedRestart -and ($Phases -contains 'clean' -or $Phases -notcontains 'restart')) {
    throw 'Use -GroupedRestart with -Phases restart or -Phases restart,warm.'
}
$Modes = @('baseline','catalogue','vectors','both','mft' | Where-Object { $Modes -contains $_ })
$Cases = @('exact','partial','common','miss' | Where-Object { $Cases -contains $_ })
$Phases = @('clean','restart','warm' | Where-Object { $Phases -contains $_ })
$diskIndexGiB = if ($Phases.Count -eq 1 -and $Phases[0] -eq 'clean') { 0 } else { 4 }
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$caseRunner = Join-Path $repo 'tests/ui/Run-Case.ps1'
$scope = 'C:\'
$manifest = $null
if (!$CompareMft) {
    if (!$Fixture) { $Fixture = Join-Path $repo 'target/random-engine/fixture.json' }
    $manifest = Get-FileHash -LiteralPath $Fixture
    $data = Get-Content -LiteralPath $manifest.Path -Raw | ConvertFrom-Json -AsHashtable
    $exact = @($data.cases | Where-Object id -eq 'exact-a')
    $partial = @($data.cases | Where-Object id -eq 'partial-8')
    if ($data.root -cne $scope -or $exact.Count -ne 1 -or $partial.Count -ne 1 -or
        !$exact[0].regex -or !$partial[0].regex -or $exact[0].path -or $partial[0].path -or
        $exact[0].expected.Count -ne 1 -or $partial[0].expected.Count -ne 8) {
        throw 'Use the C:\ random-name fixture with exact-a and partial-8 cases.'
    }
    foreach ($path in ($exact[0].expected + $partial[0].expected)) {
        if (!(Test-Path -LiteralPath (Join-Path $scope $path) -PathType Leaf)) { throw "Missing fixture file: $path" }
    }
    $queries = [ordered]@{
        exact = @{ query = '(?:' + $exact[0].query + ')'; regex = $true; rows = 1 }
        partial = @{ query = '(?:' + $partial[0].query + ')'; regex = $true; rows = 8 }
        common = @{ query = '(?:' + $CommonCharacter + ')'; regex = $true; rows = 100 }
        miss = @{ query = '(?:^51fa5e2e538e4013ba5de212117209cb\.altove$)'; regex = $true; rows = 0 }
    }
}
$original = Get-FileHash -LiteralPath $Binary
$baseline = if ($BaselineBinary) { Get-FileHash -LiteralPath $BaselineBinary } else { $original }
$seed = if ($SeedDatabase) { Get-FileHash -LiteralPath $SeedDatabase }
$outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputRoot)
if ($CompareMft -and [IO.Path]::GetPathRoot($outputPath) -ne $scope) {
    throw 'Use an output directory on C:\ for the MFT fixture.'
}
$output = [IO.Directory]::CreateDirectory($outputPath)
$run = $output.CreateSubdirectory((Get-Date -Format yyyyMMdd-HHmmss) + '-' + [guid]::NewGuid().ToString('N').Substring(0, 7))
if ($CompareMft) {
    $fixtureDirectory = $run.CreateSubdirectory('fixture')
    $hitName = [guid]::NewGuid().ToString('N') + '.txt'
    $missName = [guid]::NewGuid().ToString('N') + '.txt'
    $sourceName = if ($MftReplay) { 'replay-source' } else { 'nested' }
    $sourceDirectory = $fixtureDirectory.CreateSubdirectory($sourceName).FullName
    $hitPath = Join-Path $sourceDirectory $hitName
    $manifest = [ordered]@{ exact_path = $hitPath; exact_name = $hitName; missing_name = $missName }
    $hitRows = 1
    if ($MftReplay) {
        $destination = $fixtureDirectory.CreateSubdirectory('replay-destination').FullName
        $creation = $fixtureDirectory.CreateSubdirectory('replay-creation').FullName
        $missReplacement = [guid]::NewGuid().ToString('N') + '.txt'
        $manifest.replay = [ordered]@{
            moved_hit = Join-Path $destination "prefix-$hitName"
            new_hit = Join-Path $creation $hitName
            old_miss = Join-Path $sourceDirectory $missName
            moved_miss = Join-Path $destination $missReplacement
        }
        $hitRows = 2
    } elseif ($MftHardLink) {
        $sourcePath = Join-Path $fixtureDirectory.CreateSubdirectory('source').FullName 'opaque.bin'
        [IO.File]::Open($sourcePath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
        $null = New-Item -ItemType HardLink -Path $hitPath -Target $sourcePath
        $manifest.hardlink_source_path = $sourcePath
        $manifest.hardlink_alias_path = $hitPath
    } else {
        [IO.File]::Open($hitPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
    }
    if ($MftMultiple) {
        # The second exact name is created after the first but sorts before it
        # in the NTFS directory walk. Both substring hits sort ahead of these
        # directories, which also tests that exact matches rank first.
        $secondExactPath = Join-Path $fixtureDirectory.CreateSubdirectory('before-nested').FullName $hitName
        if ($MftHardLink) {
            $null = New-Item -ItemType HardLink -Path $secondExactPath -Target $sourcePath
            $manifest.hardlink_alias_paths = @($hitPath, $secondExactPath)
        } else {
            [IO.File]::Open($secondExactPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
        }
        $tokenDirectory = $fixtureDirectory.CreateSubdirectory('00-token').FullName
        $tokenPath = Join-Path $tokenDirectory "$hitName token.bin"
        $embeddedPath = Join-Path $tokenDirectory "prefix${hitName}suffix.bin"
        $nearName = $hitName.Substring(0, $hitName.Length - 1)
        $nonmatchPath = Join-Path $tokenDirectory "prefix${nearName}different.bin"
        [IO.File]::Open($tokenPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
        [IO.File]::Open($embeddedPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
        [IO.File]::Open($nonmatchPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
        $manifest.exact_paths = @($hitPath, $secondExactPath, $tokenPath, $embeddedPath)
        $manifest.nonmatch_path = $nonmatchPath
        $hitRows = $manifest.exact_paths.Count
    }
    if ($CompareMftFinal) {
        $queries = [ordered]@{
            exact = @{ query = $hitName; regex = $false; rows = $hitRows }
            miss = @{ query = $missName; regex = $false; rows = 0 }
        }
    } else {
        # No proper prefix of these expressions is a valid query.
        $queries = [ordered]@{
            exact = @{ query = '(?:^' + [regex]::Escape($hitName) + '$)'; regex = $true; rows = 1 }
            miss = @{ query = '(?:^' + [regex]::Escape($missName) + '$)'; regex = $true; rows = 0 }
        }
    }
}
$pinned = Join-Path $run.FullName 'altove-benchmark.exe'
Copy-Item -LiteralPath $original.Path -Destination $pinned
if ((Get-FileHash -LiteralPath $pinned).Hash -cne $original.Hash) { throw 'The pinned benchmark copy differs.' }
$pinnedBaseline = $pinned
if ($BaselineBinary) {
    $pinnedBaseline = Join-Path $run.FullName 'altove-baseline.exe'
    Copy-Item -LiteralPath $baseline.Path -Destination $pinnedBaseline
    if ((Get-FileHash -LiteralPath $pinnedBaseline).Hash -cne $baseline.Hash) {
        throw 'The pinned baseline copy differs.'
    }
}

function Measure-Trial([int] $Pair, [string] $Mode, [string[]] $CaseOrder) {
    $trialBinary = if ($Mode -eq 'baseline') { $pinnedBaseline } else { $pinned }
    $trialHash = if ($Mode -eq 'baseline') { $baseline.Hash } else { $original.Hash }
    $case = if ($GroupedRestart) { 'grouped' } else { $CaseOrder[0] }
    $trial = $run.CreateSubdirectory(('{0:d2}-{1}-{2}' -f $Pair, $case, $Mode))
    $profile = $trial.CreateSubdirectory('local')
    $cache = $profile.CreateSubdirectory('Altove/search-cache')
    $artifacts = $cache.CreateSubdirectory('ui')
    if ($seed) {
        $database = Join-Path $cache.FullName 'names-v2.redb'
        Copy-Item -LiteralPath $seed.Path -Destination $database
        if ((Get-FileHash -LiteralPath $database).Hash -cne $seed.Hash) { throw 'The trial seed copy differs.' }
    }
    $workload = Join-Path $artifacts.FullName 'workload.json'
    $caseSpecifications = @(foreach ($caseId in $CaseOrder) {
        $query = $queries[$caseId]
        [ordered]@{ Id = $caseId; Query = $query.query; Regex = $query.regex; Rows = $query.rows }
    })
    $settings = [ordered]@{
        Id = $caseSpecifications[0].Id; Mode = $Mode; Query = $caseSpecifications[0].Query
        Regex = $caseSpecifications[0].Regex; Rows = $caseSpecifications[0].Rows
        Phases = $Phases; Seeded = [bool]$seed
        MemoryMiB = if ($Use180MiBIndexMemoryLimit) { 180 } else { 0 }
        MftPostings = [bool]$CompareMftPostings
    }
    if ($GroupedRestart) { $settings.Queries = $caseSpecifications }
    if ($CompareMft) {
        $settings.Mode = 'baseline'
        $settings.SearchBackend = if ($Mode -eq 'mft') { 'mft' } else { 'directory' }
    }
    if ($MftReplay) {
        foreach ($path in @($manifest.exact_path, $manifest.replay.moved_hit, $manifest.replay.new_hit,
            $manifest.replay.old_miss, $manifest.replay.moved_miss)) {
            [IO.File]::Delete($path)
        }
        $source = if ($case -eq 'exact') { $manifest.exact_path } else { $manifest.replay.old_miss }
        [IO.File]::Open($source, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
        $settings.Replay = @{ MissReplacement = $missReplacement }
    }
    $settings | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $workload -Encoding utf8NoBOM

    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path $PSHOME 'pwsh.exe'))
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.WorkingDirectory = $repo
    $start.Environment['ALTOVE_PARALLEL_RENDER_FIXTURE'] = $workload
    if ($Use180MiBIndexMemoryLimit) { $null = $start.Environment.Remove('ALTOVE_TEST_UNLIMITED_SEARCH_MEMORY') }
    else { $start.Environment['ALTOVE_TEST_UNLIMITED_SEARCH_MEMORY'] = '1' }
    if ($DirectoryIoProfile) { $start.Environment['ALTOVE_TEST_DIRECTORY_IO_PROFILE'] = '1' }
    else { $null = $start.Environment.Remove('ALTOVE_TEST_DIRECTORY_IO_PROFILE') }
    $null = $start.Environment.Remove('ALTOVE_CHECKPOINT_PROFILE_BRANCHES')
    $null = $start.Environment.Remove('ALTOVE_TEST_MFT_FINAL')
    $null = $start.Environment.Remove('ALTOVE_TEST_RENDER_EXPECT_QUERY')
    if ($CompareMftFinal) {
        $start.Environment['ALTOVE_TEST_RENDER_EXPECT_QUERY'] = $settings.Query
        if ($Mode -eq 'mft' -and !$CompareMftPostings) {
            $start.Environment['ALTOVE_TEST_MFT_FINAL'] = if ($CompareMftPrepared) { 'prepared' } else { '1' }
        }
    }
    if ($settings.Mode -eq 'baseline') { $null = $start.Environment.Remove('ALTOVE_TEST_PARALLEL_SEARCH') }
    else { $start.Environment['ALTOVE_TEST_PARALLEL_SEARCH'] = $Mode }
    foreach ($argument in @(
        '-NoLogo', '-NoProfile', '-NonInteractive', '-File', $caseRunner,
        '-Scenario', 'ParallelSearchRender', '-Binary', $trialBinary, '-Directory', $artifacts.FullName,
        '-SearchProfile', $profile.FullName, '-SearchDiskIndexGiB', [string]$diskIndexGiB
    )) { $start.ArgumentList.Add($argument) }

    $problems = [Collections.Generic.List[string]]::new()
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $timeout = if ($GroupedRestart) { 180000 + 160000 * $CaseOrder.Count } else { 360000 }
        $finished = $process.WaitForExit($timeout)
        if (!$finished) { $process.Kill($true); $process.WaitForExit() }
        Set-Content -LiteralPath (Join-Path $artifacts.FullName 'runner.out') $stdout.GetAwaiter().GetResult()
        Set-Content -LiteralPath (Join-Path $artifacts.FullName 'runner.err') $stderr.GetAwaiter().GetResult()
        if (!$finished -or $process.ExitCode -ne 0) {
            $problems.Add("Private desktop failed; see $($artifacts.FullName).")
        }
    } finally { $process.Dispose() }

    $seenGuiPids = [Collections.Generic.HashSet[long]]::new()
    $watcherPid = $null
    foreach ($query in $caseSpecifications) {
        $directory = if ($GroupedRestart) { Join-Path $artifacts.FullName $query.Id } else { $artifacts.FullName }
        $timingPath = Join-Path $directory 'parallel-search-timing.json'
        if (!(Test-Path -LiteralPath $timingPath -PathType Leaf)) {
            $problems.Add("Missing $($query.Id) timing at $timingPath")
            continue
        }
        $timing = Get-Content -LiteralPath $timingPath -Raw | ConvertFrom-Json -AsHashtable
        if ($timing.binary_sha256 -cne $trialHash -or $timing.scope -cne $scope -or
            $timing.Id -cne $query.Id -or $timing.Mode -cne $settings.Mode -or $timing.Seeded -ne [bool]$seed -or
            [bool]$timing.grouped_restart -ne [bool]$GroupedRestart -or
            ($Phases -contains 'restart' -and !$timing.watcher_pids.Count)) {
            $problems.Add("Unexpected benchmark setup; see $timingPath.")
            continue
        }
        $mftFinal = $false
        $mftFinalRoute = 'directory_fallback'
        $finalSignal = $null
        $prepareSignal = $null
        $replayParents = $null
        if ($CompareMft) {
            $stored = Get-Content -LiteralPath (Join-Path $profile.FullName 'Altove/settings.json') -Raw |
                ConvertFrom-Json -AsHashtable
            $requiresLegacyBackendSetting = !$CompareMftPostings -or !$BaselineBinary -or $Mode -eq 'baseline'
            if (($requiresLegacyBackendSetting -and $stored.search_backend -cne $settings.SearchBackend) -or
                $stored.search_index_disk_gib -ne $diskIndexGiB -or
                ($diskIndexGiB -eq 0 -and (Test-Path -LiteralPath (Join-Path $cache.FullName 'names-v2.redb')))) {
                $problems.Add("The configured backend or disk index setting was not verified; see $timingPath.")
                continue
            }
            $trace = Get-Content -LiteralPath (Join-Path $directory 'stderr.log') -Raw
            $layouts = @(foreach ($match in [regex]::Matches($trace,
                '(?m)^altove_perf search_mft_layout (eof|stopped|error) ([0-9]+(?:\.[0-9]+)?) ([0-9]+) (journal_same|journal_changed|journal_unavailable)\r?$')) {
                [ordered]@{
                    status = $match.Groups[1].Value
                    elapsed_ms = [double]::Parse($match.Groups[2].Value, [Globalization.CultureInfo]::InvariantCulture)
                    names_delivered = [long]$match.Groups[3].Value
                    journal = $match.Groups[4].Value
                }
            })
            $layoutVerified = @($layouts.Where({ $_.status -in 'eof', 'stopped' -and $_.names_delivered -gt 0 })).Count -gt 0
            $directoryEnumerated = $trace -cmatch '(?m)^altove_perf search_catalogue_enumeration '
            if ($CompareMftFinal -and !$CompareMftPostings) {
                $signals = [regex]::Matches($trace,
                    '(?m)^altove_perf search_mft_final (?:(complete|prepared) ([0-9]+)|fallback(?: [^\r\n]+)?)\r?$')
                $prepares = [regex]::Matches($trace,
                    '(?m)^altove_perf search_mft_prepare (ready|unavailable) ([0-9]+(?:\.[0-9]+)?)\r?$')
                $frame = [regex]::Match($trace, '(?m)^altove_perf search_final_frame [0-9.]+ ' + $query.Rows + '\r?$')
                if (!$frame.Success) {
                    $problems.Add("Missing the full query's final frame marker; see $directory\stderr.log.")
                } else {
                    foreach ($signal in $signals) {
                        if ($signal.Index -ge $frame.Index) { break }
                        $finalSignal = $signal
                    }
                    foreach ($prepare in $prepares) {
                        if ($prepare.Index -ge $frame.Index) { break }
                        $prepareSignal = $prepare
                    }
                }
                if ($Mode -eq 'baseline' -and ($signals.Count -or $prepares.Count)) {
                    $problems.Add("The directory baseline emitted MFT final evidence; see $directory\stderr.log.")
                } elseif ($Mode -eq 'mft') {
                    if ($CompareMftPrepared -and $null -eq $prepareSignal) {
                        $problems.Add("Missing a preparation outcome before the final frame; see $directory\stderr.log.")
                    }
                    if ($null -ne $finalSignal -and $finalSignal.Groups[1].Success) {
                        if ($finalSignal.Groups[2].Value -cne [string]$query.Rows) {
                            $problems.Add("MFT completion disagrees with the expected row count; see $directory\stderr.log.")
                        } elseif ($finalSignal.Groups[1].Value -ceq 'prepared') {
                            if (!$CompareMftPrepared -or $null -eq $prepareSignal -or
                                $prepareSignal.Groups[1].Value -cne 'ready' -or $prepareSignal.Index -ge $finalSignal.Index) {
                                $problems.Add("Prepared MFT completion lacks prior ready evidence for this mode; see $directory\stderr.log.")
                            } else {
                                $mftFinal = $true
                                $mftFinalRoute = 'mft_prepared'
                            }
                        } else {
                            $mftFinal = $true
                            $mftFinalRoute = if ($CompareMftPrepared) { 'mft_live_fallback' } else { 'mft' }
                        }
                    } elseif ($null -eq $finalSignal -and !$directoryEnumerated) {
                        $problems.Add("Neither MFT completion nor directory fallback was verified; see $directory\stderr.log.")
                    }
                    if ($MftReplay) {
                        $minimumParents = if ($query.Id -eq 'exact') { 3 } else { 2 }
                        if ($mftFinalRoute -eq 'mft_prepared') {
                            foreach ($replay in [regex]::Matches($trace,
                                '(?m)^altove_perf search_mft_replay_parents ([0-9]+)\r?$')) {
                                if ($prepareSignal.Index -lt $replay.Index -and $replay.Index -lt $finalSignal.Index) {
                                    $replayParents = [int]$replay.Groups[1].Value
                                }
                            }
                        }
                        if ($null -eq $replayParents -or $replayParents -lt $minimumParents) {
                            $problems.Add("Prepared MFT did not replay all changed fixture parents; see $directory\stderr.log.")
                        }
                    }
                }
            }
            if ($Mode -eq 'mft' -and !$CompareMftFinal -and !$layoutVerified) {
                $problems.Add("MFT did not enumerate valid layout names; see $directory\stderr.log.")
            } elseif ($Mode -eq 'baseline' -and ($layouts.Count -gt 0 -or (!$CompareMftPostings -and !$directoryEnumerated))) {
                $problems.Add("Directory enumeration was not isolated from MFT; see $directory\stderr.log.")
            }
        }
        if ($GroupedRestart) {
            $guiPids = @($timing.samples | ForEach-Object gui_pid | Select-Object -Unique)
            if (!$watcherPid) { $watcherPid = $timing.watcher_pids[0] }
            if ($timing.watcher_pids.Count -ne 1 -or $timing.watcher_pids_after.Count -ne 1 -or
                $watcherPid -ne $timing.watcher_pids[0] -or $watcherPid -ne $timing.watcher_pids_after[0] -or
                ($guiPids.Count -gt 0 -and ($guiPids.Count -ne 1 -or !$guiPids[0] -or
                    $guiPids[0] -eq $timing.prime_gui_pid -or !$seenGuiPids.Add($guiPids[0])))) {
                $problems.Add("Unexpected watcher or GUI process reuse; see $timingPath.")
                continue
            }
        }
        $seenPhases = [Collections.Generic.HashSet[string]]::new()
        foreach ($sample in $timing.samples) {
            if ($Phases -cnotcontains $sample.phase -or !$seenPhases.Add($sample.phase) -or
                $sample.rows -ne $query.Rows -or $sample.ordered_digest -cnotmatch '^[0-9a-f]{16}$' -or
                (!$sample.pipeline_ms -and !$mftFinal) -or ($sample.rows -gt 0 -and !$sample.viewport_rows) -or
                !(Test-Path -LiteralPath (Join-Path $directory "$($sample.phase)-final.png") -PathType Leaf)) {
                $problems.Add("Unverified benchmark result; see $timingPath.")
                continue
            }
            $sample.pair = $Pair
            $sample.mode = $Mode
            $sample.case = $query.Id
            $sample.artifacts = $directory
            $sample.watcher_working_set_bytes = $timing.watcher_working_set_bytes
            $sample.watcher_pids = $timing.watcher_pids
            $sample.prime_gui_pid = $timing.prime_gui_pid
            if ($CompareMft) {
                $sample.search_backend = $settings.SearchBackend
                $sample.mft_layout_verified = $layoutVerified
                $sample.mft_layout_scans = $layouts
            }
            if ($CompareMftFinal -and $Mode -eq 'mft') {
                $sample.mft_final_route = if ($CompareMftPostings) {
                    if ($null -eq $sample.posting_ms) {
                        if ($BaselineBinary) { 'posting_unavailable' } else { 'directory_fallback' }
                    }
                    elseif ($sample.phase -eq 'restart' -and !$sample.posting_reopened) { 'mft_rebuilt' }
                    else { 'mft_postings' }
                } else { $mftFinalRoute }
                $sample.mft_final_signal = if ($null -ne $finalSignal) { $finalSignal.Value.TrimEnd("`r") }
                if ($MftReplay) { $sample.mft_replay_parents = $replayParents }
                if ($CompareMftPrepared -and $null -ne $prepareSignal) {
                    $sample.mft_prepare_status = $prepareSignal.Groups[1].Value
                    $sample.mft_prepare_ms = [double]::Parse($prepareSignal.Groups[2].Value, [Globalization.CultureInfo]::InvariantCulture)
                }
            }
            if ($MftHardLink -and !$CompareMftFinal -and $Mode -eq 'mft' -and $query.Id -eq 'exact') {
                $verifiedDigests = @([regex]::Matches($trace,
                    '(?m)^altove_perf search_mft_verified_path ([0-9a-f]{16})\r?$') |
                    ForEach-Object { $_.Groups[1].Value } | Select-Object -Unique)
                $sample.mft_verified_path_digests = $verifiedDigests
                $sample.mft_hardlink_verified = $verifiedDigests.Count -eq 1 -and
                    $verifiedDigests[0] -ceq $sample.ordered_digest
                if (!$sample.mft_hardlink_verified) {
                    $problems.Add("MFT did not verify the same hard-link alias as the final result; see $directory\stderr.log.")
                }
            }
            $sample
        }
        if ($seenPhases.Count -ne $Phases.Count) { $problems.Add("Incomplete timing at $timingPath") }
    }
    if ($problems.Count) { throw ($problems -join ' ') }
}

function Percentile([double[]] $Values, [double] $Quantile) {
    $sorted = @($Values | Sort-Object)
    if ($sorted.Count) { $sorted[[int][math]::Ceiling($Quantile * $sorted.Count) - 1] }
}

$samples = [Collections.Generic.List[object]]::new()
$failures = [Collections.Generic.List[object]]::new()
for ($pair = $StartPair; $pair -lt ($StartPair + $Pairs); $pair++) {
    $offset = ($pair - 1) % $Modes.Count
    $order = @(for ($position = 0; $position -lt $Modes.Count; $position++) {
        $Modes[($offset + $position) % $Modes.Count]
    })
    if ([math]::Floor(($pair - 1) / $Modes.Count) % 2) { [array]::Reverse($order) }
    $caseOrder = @(for ($index = 0; $index -lt $Cases.Count; $index++) {
        $Cases[($index + $pair - 1) % $Cases.Count]
    })
    $groups = @(if ($GroupedRestart) { ,$caseOrder } else { $caseOrder })
    foreach ($group in $groups) {
        foreach ($mode in $order) {
            try {
                Measure-Trial $pair $mode $group | ForEach-Object {
                    $samples.Add($_)
                    $route = if ($CompareMftFinal -and $mode -eq 'mft') { ", route $($_.mft_final_route)" } else { '' }
                    Write-Host ('{0:d2}/{1}/{2}/{3}: first {4} ms, final {5:N2} ms, rows {6}{7}' -f
                        $pair,$_.case,$mode,$_.phase,$_.first_ms,$_.final_ms,$_.rows,$route)
                }
            } catch {
                $failures.Add([ordered]@{ pair = $pair; cases = @($group); mode = $mode; reason = $_.Exception.Message })
                Write-Warning $_.Exception.Message
            }
        }
    }
}

$summary = @(
    foreach ($case in $Cases) {
        foreach ($phase in $Phases) {
            $before = @($samples.Where({ $_.case -eq $case -and $_.phase -eq $phase -and $_.mode -eq 'baseline' }))
            foreach ($mode in $Modes) {
                $rows = @($samples.Where({ $_.case -eq $case -and $_.phase -eq $phase -and $_.mode -eq $mode }))
                $mismatches = @(foreach ($row in $rows) {
                    $reference = $before.Where({ $_.pair -eq $row.pair }, 'First')
                    if ($reference.Count -and $row.ordered_digest -cne $reference[0].ordered_digest) { $row.pair }
                })
                $compareFinal = $CompareMftFinal -and $mode -eq 'mft'
                $selectedRoute = if ($CompareMftPostings) { 'mft_postings' }
                elseif ($CompareMftPrepared) { 'mft_prepared' } else { 'mft' }
                $timed = if ($compareFinal) { $rows.Where({ $_.mft_final_route -ceq $selectedRoute }) } else { $rows }
                $final = @(foreach ($row in $timed) { $row.final_ms })
                $final50 = Percentile $final 0.5
                $final95 = Percentile $final 0.95
                $first = @(foreach ($row in $timed) { if ($null -ne $row.first_ms) { $row.first_ms } })
                $first50 = Percentile $first 0.5
                $first95 = Percentile $first 0.95
                $ordered = $rows.Count -eq $Pairs -and $before.Count -eq $Pairs -and !$mismatches.Count
                $comparable = $ordered -and (!$compareFinal -or $final.Count -eq $Pairs)
                $renderBudgetMet = if ($mode -ne 'baseline' -and $comparable) {
                    $beforeFirst = @(foreach ($row in $before) { if ($null -ne $row.first_ms) { $row.first_ms } })
                    $beforeFinal = @($before.final_ms)
                    $firstWithinBudget = if ($queries[$case].rows -eq 0) {
                        $true
                    } else {
                        $first.Count -eq $Pairs -and $beforeFirst.Count -eq $Pairs -and
                            $first50 -le (Percentile $beforeFirst 0.5) * 1.05 -and
                            $first95 -le (Percentile $beforeFirst 0.95) * 1.05
                    }
                    $firstWithinBudget -and
                        $final50 -le (Percentile $beforeFinal 0.5) * 1.05 -and
                        $final95 -le (Percentile $beforeFinal 0.95) * 1.05
                }
                $result = [ordered]@{
                    case = $case; phase = $phase; mode = $mode; samples = $rows.Count; baseline_samples = $before.Count
                    first_p50_ms = $first50; first_p95_ms = $first95
                    final_p50_ms = $final50; final_p95_ms = $final95
                    restored_samples = @($rows.Where({ $null -ne $_.checkpoint_restore_ms })).Count
                    ordered_results_verified = $ordered; digest_mismatch_pairs = $mismatches
                    render_budget_met = $renderBudgetMet
                    final_p95_faster = if ($mode -ne 'baseline' -and $comparable) { $final95 -lt (Percentile @($before.final_ms) 0.95) }
                }
                if ($CompareMft) {
                    $result.verified_mft_layout_samples = @($rows.Where({ $_.mft_layout_verified })).Count
                    if ($mode -eq 'mft' -and !$ordered) {
                        $failures.Add([ordered]@{ case = $case; mode = $mode
                            reason = 'Missing paired samples or different final ordered result digests.' })
                    }
                }
                if ($compareFinal) {
                    $fallback = @($rows.Where({ $_.mft_final_route -ceq 'directory_fallback' }))
                    $result.verified_mft_final_samples = $final.Count
                    $result.mft_final_max_ms = if ($final.Count) { ($final | Measure-Object -Maximum).Maximum }
                    $result.mft_final_at_most_1s = $comparable -and $result.mft_final_max_ms -le 1000
                    $result.directory_fallback_samples = $fallback.Count
                    $result.directory_fallback_final_p50_ms = Percentile @($fallback | ForEach-Object final_ms) 0.5
                    $result.directory_fallback_final_p95_ms = Percentile @($fallback | ForEach-Object final_ms) 0.95
                    if ($CompareMftPrepared) {
                        $prepareTimes = @($rows | ForEach-Object mft_prepare_ms)
                        $liveFallback = @($rows.Where({ $_.mft_final_route -ceq 'mft_live_fallback' }))
                        $result.mft_prepare_ready_samples = @($rows.Where({ $_.mft_prepare_status -ceq 'ready' })).Count
                        $result.mft_prepare_unavailable_samples = @($rows.Where({ $_.mft_prepare_status -ceq 'unavailable' })).Count
                        $result.mft_prepare_p50_ms = Percentile $prepareTimes 0.5
                        $result.mft_prepare_p95_ms = Percentile $prepareTimes 0.95
                        $result.mft_live_fallback_samples = $liveFallback.Count
                        $result.mft_live_fallback_final_p50_ms = Percentile @($liveFallback | ForEach-Object final_ms) 0.5
                        $result.mft_live_fallback_final_p95_ms = Percentile @($liveFallback | ForEach-Object final_ms) 0.95
                        if ($liveFallback.Count) {
                            $failures.Add([ordered]@{ case = $case; mode = $mode; fallback_pairs = @($liveFallback.pair)
                                reason = 'The search used live MFT instead of the prepared MFT inventory.' })
                        }
                    }
                    if ($fallback.Count) {
                        $failures.Add([ordered]@{ case = $case; mode = $mode; fallback_pairs = @($fallback.pair)
                            reason = 'The search fell back to directory enumeration without verified MFT completion.' })
                    } elseif ($CompareMftPostings -and !$comparable) {
                        $failures.Add([ordered]@{ case = $case; phase = $phase; mode = $mode
                            reason = 'The measured result did not come from the required reopened or resident posting index.' })
                    } elseif ($comparable -and !$result.mft_final_at_most_1s) {
                        $failures.Add([ordered]@{ case = $case; mode = $mode; final_max_ms = $result.mft_final_max_ms
                            reason = 'At least one verified MFT result took more than one second to render.' })
                    }
                }
                if ($MftHardLink -and $mode -eq 'mft' -and $case -eq 'exact') {
                    $result.verified_mft_hardlink_samples = if ($compareFinal) {
                        @($timed | Where-Object { $_.pair -notin $mismatches -and $_.pair -in $before.pair }).Count
                    } else { @($rows.Where({ $_.mft_hardlink_verified })).Count }
                }
                $result
            }
        }
    }
)
$report = Join-Path $run.FullName 'report.json'
$result = [ordered]@{
    scope = $scope; standard_user_token = !$elevated; unlimited_search_memory = !$Use180MiBIndexMemoryLimit; search_disk_index_gib = $diskIndexGiB
    binary = $original; pinned_binary = $pinned; fixture = $manifest; seed = $seed; pairs = $Pairs; start_pair = $StartPair
    modes = $Modes; cases = $Cases; phases = $Phases; grouped_restart = [bool]$GroupedRestart; queries = $queries
    summary = $summary; failures = $failures; samples = $samples
}
if ($CompareMft) { $result.compare_mft = $true }
if ($CompareMftFinal) { $result.compare_mft_final = $true }
if ($CompareMftPrepared) { $result.compare_mft_prepared = $true }
if ($CompareMftPostings) { $result.compare_mft_postings = $true }
if ($BaselineBinary) { $result.baseline_binary = $baseline; $result.pinned_baseline_binary = $pinnedBaseline }
if ($MftHardLink) { $result.mft_hardlink = $true }
if ($MftMultiple) { $result.mft_multiple = $true }
if ($MftReplay) { $result.mft_replay = $true }
if ($DirectoryIoProfile) { $result.directory_io_profile = $true }
$result | ConvertTo-Json -Depth 16 | Set-Content -LiteralPath $report -Encoding utf8NoBOM
Write-Output $report
if ($failures.Count) { throw "$($failures.Count) benchmark trial(s) failed. Partial timing and artifacts are in $report." }
