#requires -Version 7.2
[CmdletBinding(DefaultParameterSetName = 'Run')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Run')]
    [ValidateSet('ContextMenu', 'ContextMenuLayout', 'ThemeGroups', 'NativeMenu', 'ThemedWindowsMenu',
        'WorkspaceLayout', 'ColumnInsertion', 'QuickAccess', 'WindowAndAddress', 'StartupSelection', 'TitleBar',
        'QuickAccessMenu', 'QuickAccessPins', 'MenuCascade', 'MenuTiming', 'WindowDrag', 'FolderSizes',
        'ItemDisplayModes', 'JapaneseInput', 'ExplorerMouse', 'MenuKeyboard', 'MenuEditing',
        'MarqueeSelection', 'OutboundFileDrag', 'DescendantAddress', 'PaneToolbar', 'IconLabels',
        'BlankClick', 'SettingsFolderPicker', 'KeyboardShortcuts', 'ActionHighlight', 'NestedSearch',
        'SearchHistory', 'SearchOptions', 'DetailsColumns', 'DetailsGrid', 'ExplorerMigration', 'ToolbarDropdown',
        'AddressClickMode', 'LoadingProgress', 'AppIcon', 'SearchTargets', 'SearchIndexMemory', 'SearchBackend',
        'CDriveSearchRender', IgnoreCase = $false)]
    [string[]]$Scenario,

    [Parameter(Mandatory, ParameterSetName = 'List')]
    [switch]$List,

    [Parameter(ParameterSetName = 'Run')]
    [string]$Binary,

    [Parameter(ParameterSetName = 'Run')]
    [ValidateRange(1, 8)]
    [int]$Parallel = 2,

    [Parameter(ParameterSetName = 'Run')]
    [ValidateRange(5, 180)]
    [int]$TimeoutSeconds = 45,

    [Parameter(ParameterSetName = 'Run')]
    [string]$OutputRoot,

    [Parameter(ParameterSetName = 'Run')]
    [string]$SearchProfile,

    [Parameter(ParameterSetName = 'Run')]
    [ValidateRange(0, 32)]
    [int]$SearchDiskIndexGiB = 0
)

$ErrorActionPreference = 'Stop'
if ($List) {
    'ContextMenu   Dracula で右クリックメニュー・アイコン・閉じた後の描画を検証'
    'ContextMenuLayout   右クリック項目の並べ替え・非表示・ウィンドウ外からの操作を検証'
    'ThemeGroups   テーマのライト・ダーク分類と配色変更後の描画を検証'
    'NativeMenu    Windows クラシックメニューを非表示デスクトップで描画して検証'
    'ThemedWindowsMenu   Altove＋Windows の取得とテーマ描画を検証'
    'MenuCascade        親を残すサブメニューのホバー操作とキー操作を検証'
    'MenuKeyboard       メニューキー・V と Alt+V・F5・親子メニューの四辺を検証'
    'MenuEditing        右クリック設定の挿入線・ドラッグ順・項目表示の保存を検証'
    'MenuTiming         Windows メニューの表示と Shell 項目の取得を繰り返し計測'
    'WorkspaceLayout     ペイン境界のドラッグと幅の保存を検証'
    'ColumnInsertion     詳細列の挿入線と並べ替えの保存を検証'
    'QuickAccess         グループ展開と入れ子のショートカットを検証'
    'WindowAndAddress    パス補完、マウス履歴、追加起動とタブ統合を検証'
    'StartupSelection   --select による未起動時・起動済みの項目選択とスクロールを検証'
    'TitleBar            タブとウィンドウ操作が同じ行にあり、両方操作できることを検証'
    'QuickAccessMenu     左ペインの右クリックメニューとクイックアクセスからの削除を検証'
    'QuickAccessPins     タブとフォルダーをクイックアクセスに追加し、ファイルの拒否と再起動後の保持を検証'
    'WindowDrag          右ドラッグの既定値・ウィンドウの移動・通常の右クリックを検証'
    'FolderSizes         フォルダーのサイズ表示と配下変更時の自動更新を検証'
    'ItemDisplayModes    項目の表示のドラッグ適用・Shift 範囲適用を検証'
    'JapaneseInput       IME キャンセル境界と日本語・サロゲートペアの入力を検証'
    'ExplorerMouse      Ctrl ホイール、中クリック、フォルダーのシングルクリックを検証'
    'MarqueeSelection   矩形選択の逆方向ドラッグと Esc 復元を検証'
    'OutboundFileDrag   選択したファイル・フォルダーを外部 OLE ウィンドウへドロップし、その後の一覧操作を検証'
    'DescendantAddress  配下の候補とファイル候補からの親フォルダー移動を検証'
    'PaneToolbar        狭幅でのナビゲーション・詳細・プレビュー切替と区切り線を検証'
    'IconLabels         日本語・長い名前を含む4サイズのアイコン表示を検証'
    'BlankClick         空白クリックによる選択と入力の解除、検索の維持を検証'
    'SettingsFolderPicker  設定内でのフォルダー選択、追加、入力エラー、キャンセルを検証'
    'KeyboardShortcuts      キーの重複拒否、再割り当て、再起動後の保持、既定値への復帰を検証'
    'ActionHighlight    ライト・ダークでの赤い強調と無効・通常ボタンの描画を検証'
    'NestedSearch       階層アイコンの表示とネスト検索の切替を検証'
    'SearchHistory      検索結果からの階層移動と検索状態の復元を検証'
    'SearchOptions      名前の完全一致・語順・拡張子と従来の検索オプションを検証'
    'DetailsColumns     列の右クリック切替、幅の調整、自動幅と保存を検証'
    'DetailsGrid        詳細一覧の横線・縦線の濃さ、列との整列、行の選択を検証'
    'ExplorerMigration  模擬 Explorer 設定と固定フォルダーの移行、自動案内を検証'
    'ToolbarDropdown    ツールバーのプルダウンがボタンの下に固定されることを検証'
    'AddressClickMode   クリック時の末尾入力とショートカットの全選択を検証'
    'LoadingProgress    フォルダー、検索、画像の進捗バーと完了後の消去を検証'
    'AppIcon            Altove 本体の二色アイコン、設定の反映と保存を検証'
    'SearchTargets      名前・パス・本文切替、文書と孫階層の自動更新を検証'
    'SearchIndexMemory  検索索引のメモリ上限を設定検索から変更し、再起動後の保持を検証'
    'SearchBackend      MFT の権限確認を拒否した場合の自動切替、保存、標準権限時の検索を検証'
    'CDriveSearchRender C:\ の検索で文字入力から確定結果の描画までを計測'
    return
}
if (!$IsWindows) { throw 'UI テストには Windows が必要' }

function Stop-Worker($Worker) {
    if (!$Worker.HasExited) {
        try { $Worker.Kill($true) }
        catch [System.InvalidOperationException] {
            if (!$Worker.HasExited) { throw }
        }
        if (!$Worker.WaitForExit(5000)) {
            throw "UI テストワーカー PID $($Worker.Id) が終了しない"
        }
    }
}

$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
if ($SearchProfile -or $SearchDiskIndexGiB) {
    if ($Scenario.Count -ne 1 -or $Scenario[0] -cne 'CDriveSearchRender') {
        throw 'The search render profile is only available for the focused CDriveSearchRender scenario.'
    }
    if ($SearchProfile) {
        $SearchProfile = (Resolve-Path -LiteralPath $SearchProfile).Path
        $targetRoot = (Join-Path $repo 'target') + '\'
        if (-not $SearchProfile.StartsWith($targetRoot, [StringComparison]::OrdinalIgnoreCase) -or
            -not (Test-Path -LiteralPath (Join-Path $SearchProfile 'Altove/search-cache') -PathType Container)) {
            throw 'Supply a primed benchmark profile under the project target directory.'
        }
    }
}
if (!$OutputRoot) { $OutputRoot = Join-Path $repo 'target/ui-test-runs' }
$outputBase = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputRoot)
$stamp = [DateTime]::UtcNow.ToString('yyyyMMdd-HHmmss')
$runDirectory = Join-Path $outputBase "$stamp-$([Guid]::NewGuid().ToString('N'))"
[void][IO.Directory]::CreateDirectory($runDirectory)
Write-Host "Artifacts  $runDirectory"

if ($Binary) {
    $exe = (Resolve-Path -LiteralPath $Binary).Path
    if (!(Test-Path -LiteralPath $exe -PathType Leaf)) {
        throw "Altove の exe が見つからない: $exe"
    }
} else {
    $visualFixtures = ($Scenario -contains 'NativeMenu') -or ($Scenario -contains 'ExplorerMigration') -or
        ($Scenario -contains 'LoadingProgress') -or ($Scenario -contains 'SearchBackend')
    $targetName = if ($visualFixtures) { 'ui-test-build-native' } else { 'ui-test-build' }
    $buildDirectory = Join-Path $repo "target/$targetName"
    $buildLog = Join-Path $runDirectory 'build.log'
    $previousBuildDir = $env:CARGO_BUILD_BUILD_DIR
    Push-Location -LiteralPath $repo
    try {
        if (!$previousBuildDir) {
            $env:CARGO_BUILD_BUILD_DIR = Join-Path $repo 'target'
        }
        $cargoArguments = @('build', '--locked', '--release', '--target-dir', $buildDirectory)
        if ($visualFixtures) { $cargoArguments += '--features', 'ui-test-visuals' }
        & cargo @cargoArguments *> $buildLog
        if ($LASTEXITCODE -ne 0) {
            throw "Release ビルド失敗 ($LASTEXITCODE): $buildLog"
        }
    } finally {
        $env:CARGO_BUILD_BUILD_DIR = $previousBuildDir
        Pop-Location
    }
    $exe = Join-Path $buildDirectory 'release/altove.exe'
}

$cases = [Collections.Generic.Queue[string]]::new()
foreach ($name in ($Scenario | Select-Object -Unique)) { $cases.Enqueue($name) }
$running = [Collections.Generic.List[object]]::new()
$results = [Collections.Generic.List[object]]::new()
$peakWorkers = 0
$workerScript = Join-Path $PSScriptRoot 'Run-Case.ps1'

try {
    while ($cases.Count -or $running.Count) {
        while ($cases.Count -and $running.Count -lt $Parallel) {
            $name = $cases.Dequeue()
            $directory = Join-Path $runDirectory $name
            [void][IO.Directory]::CreateDirectory($directory)

            $start = [Diagnostics.ProcessStartInfo]::new((Join-Path $PSHOME 'pwsh.exe'))
            $start.UseShellExecute = $false
            $start.CreateNoWindow = $true
            $start.RedirectStandardOutput = $true
            $start.RedirectStandardError = $true
            foreach ($argument in @(
                '-NoLogo', '-NoProfile', '-NonInteractive', '-File', $workerScript,
                '-Scenario', $name, '-Binary', $exe, '-Directory', $directory
            )) { [void]$start.ArgumentList.Add($argument) }
            if ($name -ceq 'CDriveSearchRender') {
                [void]$start.ArgumentList.Add('-SearchDiskIndexGiB')
                [void]$start.ArgumentList.Add([string]$SearchDiskIndexGiB)
                if ($SearchProfile) {
                    [void]$start.ArgumentList.Add('-SearchProfile')
                    [void]$start.ArgumentList.Add($SearchProfile)
                }
            }

            $process = [Diagnostics.Process]::Start($start)
            $running.Add([pscustomobject]@{
                Name = $name
                Directory = $directory
                Process = $process
                Stopwatch = [Diagnostics.Stopwatch]::StartNew()
                Output = $process.StandardOutput.ReadToEndAsync()
                Errors = $process.StandardError.ReadToEndAsync()
            })
            $peakWorkers = [Math]::Max($peakWorkers, $running.Count)
        }

        for ($index = $running.Count - 1; $index -ge 0; $index--) {
            $work = $running[$index]
            $timedOut = !$work.Process.HasExited -and $work.Stopwatch.Elapsed.TotalSeconds -ge $TimeoutSeconds
            if (!$work.Process.HasExited -and !$timedOut) { continue }
            if ($timedOut) { Stop-Worker $work.Process }
            $work.Stopwatch.Stop()
            [IO.File]::WriteAllText((Join-Path $work.Directory 'worker.stdout.log'), $work.Output.GetAwaiter().GetResult())
            [IO.File]::WriteAllText((Join-Path $work.Directory 'worker.stderr.log'), $work.Errors.GetAwaiter().GetResult())

            $resultPath = Join-Path $work.Directory 'result.json'
            if ($timedOut -or !(Test-Path -LiteralPath $resultPath)) {
                $status = if ($timedOut) { 'timed_out' } else { 'failed' }
                $reason = if ($timedOut) { "Exceeded ${TimeoutSeconds}s" } else { "Worker exited $($work.Process.ExitCode) before reporting" }
                $result = [ordered]@{
                    scenario = $work.Name
                    status = $status
                    reason = $reason
                    duration_ms = $work.Stopwatch.ElapsedMilliseconds
                }
                $result | ConvertTo-Json | Set-Content -LiteralPath $resultPath -Encoding utf8
            } else {
                $result = Get-Content -LiteralPath $resultPath -Raw | ConvertFrom-Json -AsHashtable
                if ($work.Process.ExitCode -ne 0 -and $result.status -eq 'passed') {
                    $result.status = 'failed'
                    $result.reason = "Worker exited $($work.Process.ExitCode)"
                    $result | ConvertTo-Json | Set-Content -LiteralPath $resultPath -Encoding utf8
                }
            }
            $results.Add($result)
            Write-Host "$($result.status.ToUpperInvariant())  $($work.Name)  $($result.duration_ms) ms"
            if ($result.reason) { Write-Host "  $($result.reason)" }
            $work.Process.Dispose()
            $running.RemoveAt($index)
        }
        if ($running.Count) { Start-Sleep -Milliseconds 100 }
    }
} finally {
    foreach ($work in $running) {
        try { Stop-Worker $work.Process }
        catch { Write-Warning $_.Exception.Message }
        finally { $work.Process.Dispose() }
    }
}

[ordered]@{
    binary = $exe
    parallel = $Parallel
    peak_workers = $peakWorkers
    timeout_seconds = $TimeoutSeconds
    scenarios = $results.ToArray()
} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $runDirectory 'summary.json') -Encoding utf8
if ($results.Where({ $_.status -ne 'passed' }).Count) { exit 1 }
exit 0
