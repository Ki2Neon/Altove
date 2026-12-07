#requires -Version 7.2
[CmdletBinding()]
param(
    [ValidatePattern('\A[a-zA-Z0-9][a-zA-Z0-9.-]*\z')]
    [string]$Label = 'local',
    [ValidatePattern('\A[0-9]+\.[0-9]+\.[0-9]+\z')]
    [string]$ProductVersion,
    [string]$OutputDirectory
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'The x64 MSI build requires Windows and WiX 6.' }

$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$exe = Join-Path $repo 'target/ci-windows/x86_64-pc-windows-msvc/release/altove.exe'
if (!(Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw 'Build the Windows x64 executable with build-windows.ps1 before building the MSI.'
}
$notice = Join-Path $repo 'docs/material-symbols-LICENSE.txt'
$icon = Join-Path $repo 'assets/altove.ico'
$source = Join-Path $repo 'installer/Altove.wxs'
$wix = (Get-Command wix -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source

if ($ProductVersion) {
    $displayVersion = $ProductVersion
} elseif ($Label -cmatch '^v(?<version>[0-9]+\.[0-9]+\.[0-9]+)(?:-[0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*)?$') {
    $ProductVersion = $Matches.version
    $displayVersion = $Label.Substring(1)
} else {
    Push-Location -LiteralPath $repo
    try {
        $metadata = cargo metadata --locked --no-deps --format-version 1
        if ($LASTEXITCODE -ne 0) { throw "Cargo metadata failed ($LASTEXITCODE)" }
        $package = ($metadata | ConvertFrom-Json).packages | Where-Object name -EQ 'altove'
    } finally {
        Pop-Location
    }
    $displayVersion = $package.version
    $ProductVersion = ($displayVersion -split '[-+]', 2)[0]
}

$version = [version]$ProductVersion
if ($version.Major -gt 255 -or $version.Minor -gt 255 -or $version.Build -gt 65535) {
    throw "MSI version $ProductVersion exceeds the Windows Installer version limits."
}

if (!$OutputDirectory) { $OutputDirectory = Join-Path $repo 'target/ci-dist' }
$destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
[void][IO.Directory]::CreateDirectory($destination)
$name = "Altove-$Label-windows-x64.msi"
$installer = Join-Path $destination $name

& $wix build $source -arch x64 -pdbtype none -o $installer `
    -d "AppExe=$exe" -d "NoticeFile=$notice" -d "AppIcon=$icon" `
    -d "ProductVersion=$ProductVersion" -d "DisplayVersion=$displayVersion"
if ($LASTEXITCODE -ne 0) { throw "WiX build failed ($LASTEXITCODE)" }

$hash = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash.ToLowerInvariant()
[IO.File]::WriteAllText("$installer.sha256", "$hash  $name`n", [Text.Encoding]::ASCII)
Write-Host "Windows installer: $installer"
