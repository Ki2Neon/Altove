#requires -Version 7.2
[CmdletBinding()]
param(
    [ValidatePattern('^[a-zA-Z0-9][a-zA-Z0-9.-]*$')]
    [string]$Label = 'local'
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'The Windows x64 build requires Windows and the MSVC toolchain.' }

$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$target = 'x86_64-pc-windows-msvc'
$targetDir = Join-Path $repo 'target/ci-windows'
$dist = Join-Path $repo 'target/ci-dist'

$previousFxc = $env:GPUI_FXC_PATH
$previousFlags = $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS
Push-Location -LiteralPath $repo
try {
    if (!$env:GPUI_FXC_PATH) {
        $sdkBin = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits/10/bin'
        if (Test-Path -LiteralPath $sdkBin -PathType Container) {
            $env:GPUI_FXC_PATH = Get-ChildItem -LiteralPath $sdkBin -Directory |
                Where-Object Name -Match '^\d+\.\d+\.\d+\.\d+$' |
                Sort-Object { [version]$_.Name } -Descending |
                ForEach-Object { Join-Path $_.FullName 'x64/fxc.exe' } |
                Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
                Select-Object -First 1
        }
    }
    if (!$env:GPUI_FXC_PATH -or !(Test-Path -LiteralPath $env:GPUI_FXC_PATH -PathType Leaf)) {
        throw 'GPUI requires x64 fxc.exe. Install a Windows SDK or set GPUI_FXC_PATH.'
    }

    Write-Host "Windows shader compiler: $env:GPUI_FXC_PATH"
    rustup target add $target
    if ($LASTEXITCODE -ne 0) { throw "rustup failed ($LASTEXITCODE)" }

    # The portable download should run without a separate VC++ runtime installation.
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
    cargo build --locked --release --bin altove --target $target --target-dir $targetDir
    if ($LASTEXITCODE -ne 0) { throw "Cargo build failed ($LASTEXITCODE)" }
} finally {
    $env:GPUI_FXC_PATH = $previousFxc
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = $previousFlags
    Pop-Location
}

$exe = Join-Path $targetDir "$target/release/altove.exe"
$notice = Join-Path $repo 'docs/material-symbols-LICENSE.txt'
[void][IO.Directory]::CreateDirectory($dist)
$filename = "Altove-$Label-windows-x64.zip"
$archive = Join-Path $dist $filename
Compress-Archive -LiteralPath @($exe, $notice) -DestinationPath $archive -Force
$hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
[IO.File]::WriteAllText("$archive.sha256", "$hash  $filename`n", [Text.Encoding]::ASCII)
Write-Host "Windows release archive: $archive"
