param(
    [string]$CommitMessage = 'Save Codex changes'
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)

function Invoke-RepositoryGit {
    $ErrorActionPreference = 'Continue'
    $output = & git -C $repo @args 2>&1
    if ($LASTEXITCODE -ne 0) {
        $details = ($output | ForEach-Object { $_.ToString() }) -join [Environment]::NewLine
        throw "git $($args[0]) failed ($LASTEXITCODE). $details"
    }
    $output | ForEach-Object { $_.ToString() }
}

try {
    if ([Console]::IsInputRedirected) {
        [Console]::InputEncoding = [Text.Encoding]::UTF8
        $inputJson = [Console]::In.ReadToEnd()
        if ($inputJson -and (ConvertFrom-Json -InputObject $inputJson).permission_mode -eq 'plan') {
            Write-Output '{}'
            exit 0
        }
    }

    $gitRoot = Invoke-RepositoryGit rev-parse --show-toplevel
    if ([IO.Path]::GetFullPath($gitRoot) -ne $repo) {
        throw 'The hook must be inside the repository it commits.'
    }

    if (-not (Invoke-RepositoryGit status --porcelain=v1 --untracked-files=normal)) {
        Write-Output '{}'
        exit 0
    }

    $gitDir = Invoke-RepositoryGit rev-parse --absolute-git-dir
    $operations = @('MERGE_HEAD', 'CHERRY_PICK_HEAD', 'REVERT_HEAD', 'rebase-apply', 'rebase-merge', 'sequencer', 'BISECT_START')
    $running = $operations | Where-Object { Test-Path -LiteralPath (Join-Path $gitDir $_) }
    if ($running -or (Invoke-RepositoryGit ls-files --unmerged)) {
        @{ systemMessage = 'Auto-commit skipped while a Git operation or conflict is in progress.' } |
            ConvertTo-Json -Compress
        exit 0
    }

    Invoke-RepositoryGit add --all | Out-Null
    if (Invoke-RepositoryGit diff --cached --name-only) {
        Invoke-RepositoryGit commit --quiet --message $CommitMessage | Out-Null
    }
    Write-Output '{}'
}
catch {
    [Console]::Error.WriteLine("Altove auto-commit: $($_.Exception.Message)")
    exit 1
}
