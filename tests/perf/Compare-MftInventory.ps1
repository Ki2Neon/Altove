#requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $Binary,
    [ValidateRange(10, 600)][int] $TimeoutSeconds = 180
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

function Invoke-Audit($Case, [IO.DirectoryInfo] $Trial) {
    $start = [Diagnostics.ProcessStartInfo]::new($pinned)
    $start.ArgumentList.Add('--audit-mft-names')
    $start.ArgumentList.Add($scope)
    $start.ArgumentList.Add($Case.query)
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
            id = $Case.id; query = $Case.query; expected_rows = $Case.rows; artifacts = $Trial.FullName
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
    } elseif ($audit.status -ceq 'parity') {
        if ($audit.eof -ne $true -or $audit.sets_equal -ne $true -or $audit.scope_stable -ne $true -or
            $audit.journal_stability -cne 'stable' -or $audit.unresolved -ne 0 -or $audit.layout_rows -le 0 -or
            $audit.mft_digest -cnotmatch '^[0-9a-f]{16}$' -or $audit.mft_digest -cne $audit.ordinary_digest) {
            $result.status = 'error'
            $result.reason = 'The reported parity lacks complete, stable enumeration and equal path sets.'
        } elseif ($audit.mft_rows -ne $Case.rows -or $audit.ordinary_rows -ne $Case.rows) {
            $result.status = 'mismatch'
            $result.reason = 'The matching path count differs from the fixture.'
        }
    }
    $result
}

$trials = @(foreach ($case in $cases) {
    $trial = $run.CreateSubdirectory($case.id)
    try { Invoke-Audit $case $trial }
    catch {
        [ordered]@{ id = $case.id; query = $case.query; expected_rows = $case.rows
            status = 'error'; reason = $_.Exception.Message; artifacts = $trial.FullName }
    }
})
$status = if ($trials.status -contains 'error') { 'error' }
elseif ($trials.status -contains 'mismatch') { 'mismatch' }
elseif ($trials.status -contains 'inconclusive') { 'inconclusive' }
else { 'parity' }
$report = Join-Path $run.FullName 'report.json'
[ordered]@{
    status = $status; scope = $scope; started_from_elevated_shell = $true; timeout_seconds = $TimeoutSeconds
    binary = $original; pinned_binary = $pinned
    fixture = [ordered]@{ source_path = $source; alias_path = $aliasPath; missing_name = $missingName }
    trials = $trials
} | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath $report -Encoding utf8NoBOM
Write-Output $report
if ($status -ne 'parity') { throw "MFT inventory audit result: $status. See $report." }
