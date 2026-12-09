#requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $Binary,
    [ValidateRange(10, 600)][int] $TimeoutSeconds = 180,
    [switch] $CompareResident,
    [switch] $CompareNamespace,
    [switch] $CompareParallel,
    [switch] $CompareRanges
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'The MFT inventory audit requires Windows.' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    if (![Security.Principal.WindowsPrincipal]::new($identity).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Use PowerShell that is already running as administrator. This script does not request elevation.'
    }
} finally { $identity.Dispose() }

$scope = 'C:\'
$drive = [IO.DriveInfo]::new($scope)
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
if ([IO.Path]::GetPathRoot($repo) -ne $scope -or $drive.DriveType -ne [IO.DriveType]::Fixed -or
    $drive.DriveFormat -ne 'NTFS') {
    throw 'Use a checkout on the fixed C:\ NTFS volume.'
}
$target = [IO.Directory]::CreateDirectory((Join-Path $repo 'target'))
if ($target.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'The target directory is a reparse point.' }
$output = $target.CreateSubdirectory('mft-inventory')
if ($output.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'The audit output directory is a reparse point.' }
$run = $output.CreateSubdirectory([guid]::NewGuid().ToString('N'))
$original = Get-FileHash -LiteralPath $Binary
$pinned = Join-Path $run.FullName 'altove-audit.exe'
Copy-Item -LiteralPath $original.Path -Destination $pinned
if ((Get-FileHash -LiteralPath $pinned).Hash -cne $original.Hash) { throw 'The pinned benchmark binary differs.' }

$fixture = $run.CreateSubdirectory('fixture')
$source = Join-Path $fixture.CreateSubdirectory('source').FullName 'opaque.bin'
$aliasName = [guid]::NewGuid().ToString('N') + '.txt'
$missingName = [guid]::NewGuid().ToString('N') + '.txt'
$aliasPath = Join-Path $fixture.CreateSubdirectory('alias').FullName $aliasName
[IO.File]::Open($source, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write).Dispose()
$null = New-Item -ItemType HardLink -Path $aliasPath -Target $source
$cases = @(
    @{ id = 'hardlink'; query = $aliasName; rows = 1 }
    @{ id = 'miss'; query = $missingName; rows = 0 }
)
$modes = @('stream')
if ($CompareResident) { $modes += 'resident' }
if ($CompareNamespace) { $modes += 'namespace' }
if ($CompareParallel) { $modes += 'parallel' }
if ($CompareRanges) { $modes += 'ranges' }

function Get-RangeEvidenceProblem($Ranges) {
    if ($Ranges.inventory_match -isnot [bool] -or !$Ranges.inventory_match) {
        return 'The file-reference ranges did not have a verified inventory match against the unfiltered scan.'
    }
    if ($Ranges.workers -isnot [long] -or $Ranges.workers -lt 2 -or
        $Ranges.record_slots -isnot [long] -or $Ranges.record_slots -lt 1) {
        return 'The range audit did not report multiple workers and a positive MFT record-slot count.'
    }
    foreach ($field in 'scan_ms', 'reference_ms') {
        $value = $Ranges[$field]
        if (($value -isnot [long] -and $value -isnot [double]) -or
            ![double]::IsFinite($value) -or $value -le 0) {
            return "The range audit did not report a finite positive $field."
        }
    }
}

function Invoke-Audit($Case, [IO.DirectoryInfo] $Trial, [string] $Mode) {
    $start = [Diagnostics.ProcessStartInfo]::new($pinned)
    $start.ArgumentList.Add('--audit-mft-names')
    $start.ArgumentList.Add($scope)
    $start.ArgumentList.Add($Case.query)
    if ($Mode -cne 'stream') { $start.ArgumentList.Add("--$Mode") }
    if ($Mode -cin 'resident', 'namespace') {
        $start.Environment['ALTOVE_TEST_UNLIMITED_SEARCH_MEMORY'] = '1'
    }
    $start.WorkingDirectory = $Trial.FullName
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.WindowStyle = [Diagnostics.ProcessWindowStyle]::Hidden
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = [Text.Encoding]::UTF8
    $start.StandardErrorEncoding = [Text.Encoding]::UTF8
    $start.Environment['LOCALAPPDATA'] = $Trial.CreateSubdirectory('local').FullName
    $start.Environment['TEMP'] = $Trial.CreateSubdirectory('tmp').FullName
    $start.Environment['TMP'] = $start.Environment['TEMP']

    $timer = [Diagnostics.Stopwatch]::StartNew()
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $timedOut = !$process.WaitForExit($TimeoutSeconds * 1000)
        if ($timedOut) {
            try { $process.Kill($true) }
            catch [InvalidOperationException] { if (!$process.HasExited) { throw } }
            if (!$process.WaitForExit(5000)) { throw 'The timed-out audit process did not exit.' }
        }
        $timer.Stop()
        $drainTimeout = [TimeSpan]::FromSeconds(5)
        $output = $stdout.WaitAsync($drainTimeout).GetAwaiter().GetResult()
        $errors = $stderr.WaitAsync($drainTimeout).GetAwaiter().GetResult()
        $output | Set-Content -LiteralPath (Join-Path $Trial.FullName 'stdout.jsonl') -Encoding utf8NoBOM -NoNewline
        $errors | Set-Content -LiteralPath (Join-Path $Trial.FullName 'stderr.log') -Encoding utf8NoBOM -NoNewline
        $result = [ordered]@{
            id = $Case.id; mode = $Mode; query = $Case.query; expected_rows = $Case.rows; artifacts = $Trial.FullName
            pid = $process.Id; exit_code = $process.ExitCode; process_wall_ms = $timer.Elapsed.TotalMilliseconds
        }
    } finally { $process.Dispose() }
    if ($timedOut) {
        $result.status = 'error'
        $result.reason = "The audit exceeded the $TimeoutSeconds second process timeout."
        return $result
    }
    try {
        $lines = @($output -split '\r?\n' | Where-Object { ![string]::IsNullOrWhiteSpace($_) })
        if ($lines.Count -ne 1) { throw 'The audit must emit one JSON line.' }
        $audit = $lines[0] | ConvertFrom-Json -AsHashtable
    } catch {
        $result.status = 'error'
        $result.reason = $_.Exception.Message
        return $result
    }
    $result.audit = $audit
    $result.status = $audit.status
    $result.reason = $audit.reason
    $expectedExit = switch -CaseSensitive ($audit.status) {
        'parity' { 0 }
        { $_ -cin 'mismatch', 'inconclusive' } { 1 }
        { $_ -cin 'invalid_arguments', 'not_elevated' } { 2 }
        default { -1 }
    }
    if ($result.exit_code -ne $expectedExit -or $expectedExit -eq 2) {
        $result.status = 'error'
        $result.reason = "Unexpected or unavailable audit result: $($audit.status) (exit $($result.exit_code))."
    } elseif ($audit.mode -cne $Mode) {
        $result.status = 'error'
        $result.reason = "Expected $Mode audit evidence, received '$($audit.mode)'."
    } elseif ($audit.status -ceq 'parity') {
        if ($audit.eof -ne $true -or $audit.sets_equal -ne $true -or $audit.scope_stable -ne $true -or
            $audit.watch_stable -isnot [bool] -or !$audit.watch_stable -or
            $audit.journal_stability -cne 'stable' -or $audit.unresolved -ne 0 -or $audit.layout_rows -le 0 -or
            $audit.mft_digest -cnotmatch '^[0-9a-f]{16}$' -or $audit.mft_digest -cne $audit.ordinary_digest) {
            $result.status = 'error'
            $result.reason = 'The reported parity lacks complete enumeration, a stable watch and journal, or equal path sets.'
        } elseif ($audit.mft_rows -ne $Case.rows -or $audit.ordinary_rows -ne $Case.rows) {
            $result.status = 'mismatch'
            $result.reason = 'The matching path count differs from the fixture.'
        } elseif ($CompareParallel -and $Mode -cin 'stream', 'parallel' -and
            ($audit.mft_all_ms -le 0 -or ![double]::IsFinite($audit.mft_all_ms))) {
            $result.status = 'error'
            $result.reason = 'The layout audit did not report its elapsed time.'
        } elseif ($Mode -ceq 'resident' -and
            ($audit.resident.bytes -le 0 -or $audit.resident.build_ms -le 0 -or $audit.resident.query_ms -le 0)) {
            $result.status = 'error'
            $result.reason = 'The resident audit did not report an inventory build and a candidate query.'
        } elseif ($Mode -ceq 'namespace') {
            $graph = $audit.namespace
            if ($graph.bytes -le 0 -or $graph.directories -le 0 -or $graph.build_ms -le 0 -or
                ![double]::IsFinite($graph.build_ms) -or $null -eq $graph.resolve_ms -or
                $graph.resolve_ms -lt 0 -or ![double]::IsFinite($graph.resolve_ms)) {
                $result.status = 'error'
                $result.reason = 'The namespace audit did not report a namespace build and candidate resolution.'
            }
        } elseif ($Mode -ceq 'ranges') {
            $problem = Get-RangeEvidenceProblem $audit.ranges
            if ($problem) {
                $result.status = 'inconclusive'
                $result.reason = $problem
            }
        }
    }
    $result
}

$trials = @(foreach ($case in $cases) {
    $firstParity = $null
    foreach ($mode in $modes) {
        $trial = $run.CreateSubdirectory("$($case.id)-$mode")
        $result = try { Invoke-Audit $case $trial $mode }
        catch {
            [ordered]@{ id = $case.id; mode = $mode; query = $case.query; expected_rows = $case.rows
                status = 'error'; reason = $_.Exception.Message; artifacts = $trial.FullName }
        }
        if ($result.status -ceq 'parity') {
            if ($null -eq $firstParity) { $firstParity = $result }
            elseif ($firstParity.audit.mft_digest -cne $result.audit.mft_digest) {
                $result.status = 'mismatch'
                $result.reason = "$($firstParity.mode) and $mode path sets differ."
            }
        }
        $result
    }
})
$status = if ($trials.status -contains 'error') { 'error' }
elseif ($trials.status -contains 'mismatch') { 'mismatch' }
elseif ($trials.status -contains 'inconclusive') { 'inconclusive' }
else { 'parity' }
$report = Join-Path $run.FullName 'report.json'
[ordered]@{
    status = $status; scope = $scope; started_from_elevated_shell = $true; timeout_seconds = $TimeoutSeconds
    compared_resident = $CompareResident.IsPresent
    compared_namespace = $CompareNamespace.IsPresent
    compared_parallel = $CompareParallel.IsPresent
    compared_ranges = $CompareRanges.IsPresent
    binary = $original; pinned_binary = $pinned
    fixture = [ordered]@{ source_path = $source; alias_path = $aliasPath; missing_name = $missingName }
    trials = $trials
} | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath $report -Encoding utf8NoBOM
Write-Output $report
if ($status -ne 'parity') { throw "MFT inventory audit result: $status. See $report." }
