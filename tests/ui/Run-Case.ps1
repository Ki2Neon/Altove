#requires -Version 7.2
param(
    [Parameter(Mandatory)][string]$Scenario,
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$Directory,
    [string]$SearchProfile,
    [int]$SearchDiskIndexGiB = 0
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$timer = [Diagnostics.Stopwatch]::StartNew()
$result = [ordered]@{ scenario = $Scenario; status = 'failed'; reason = $null }
try {
    $sources = @('PrivateDesktop.cs', 'VisualCapture.cs', 'NativeDropTarget.cs', 'Scenarios.cs',
        'Scenarios.CDriveRender.cs', 'Scenarios.ParallelSearch.cs') |
        ForEach-Object { Join-Path $PSScriptRoot $_ }
    Add-Type -LiteralPath $sources
    $result.input_desktop_before = [Altove.UiTests.PrivateDesktop]::ActiveInputDesktop()
    [Altove.UiTests.Scenarios]::Run($Scenario, $Binary, $Directory, $SearchProfile, $SearchDiskIndexGiB)
    $result.status = 'passed'
} catch {
    $result.reason = $_.Exception.GetBaseException().Message
    [Console]::Error.WriteLine($_.ToString())
} finally {
    if ($result.input_desktop_before) {
        try {
            $result.input_desktop_after = [Altove.UiTests.PrivateDesktop]::ActiveInputDesktop()
            if ($result.input_desktop_before -ne $result.input_desktop_after) {
                $result.status = 'failed'
                $result.reason = 'Input desktop changed during the test'
            }
        } catch {
            $result.status = 'failed'
            $result.reason = $_.Exception.GetBaseException().Message
        }
    }
    $result.duration_ms = $timer.ElapsedMilliseconds
    $result | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $Directory 'result.json') -Encoding utf8
}
if ($result.status -ne 'passed') { exit 1 }
