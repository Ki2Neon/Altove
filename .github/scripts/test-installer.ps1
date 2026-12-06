#requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$MsiPath,

    [string]$UpgradeMsiPath,

    [Parameter(Mandatory)]
    [string]$ExpectedExecutable
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows -or $env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'The installer smoke test requires an isolated GitHub-hosted Windows runner.'
}

$installer = New-Object -ComObject WindowsInstaller.Installer
function Read-Package([string]$PackagePath) {
    $file = Get-Item -LiteralPath $PackagePath
    if ($file.PSIsContainer -or $file.Extension -ne '.msi') {
        throw "Expected an MSI file: $PackagePath"
    }

    $database = $installer.OpenDatabase($file.FullName, 0)
    $metadata = @{}
    foreach ($property in @('ProductName', 'ProductVersion', 'ProductCode', 'UpgradeCode')) {
        $view = $database.OpenView("SELECT Value FROM Property WHERE Property = '$property'")
        try {
            $view.Execute()
            $record = $view.Fetch()
            if (!$record) { throw "Missing $property in $PackagePath" }
            $metadata[$property] = $record.StringData(1)
        } finally {
            $view.Close()
        }
    }
    if ($metadata.ProductName -ne 'Altove') { throw "Wrong product in $PackagePath" }
    [pscustomobject]@{
        Path = $file.FullName
        Version = [version]$metadata.ProductVersion
        ProductCode = ([guid]$metadata.ProductCode).ToString('B').ToUpperInvariant()
        UpgradeCode = ([guid]$metadata.UpgradeCode).ToString('B').ToUpperInvariant()
    }
}

function Invoke-Msi([string]$Operation, [string]$Package, [string]$LogName, [string]$InstallDirectory) {
    $log = Join-Path $logs $LogName
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path $env:SystemRoot 'System32/msiexec.exe'))
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.Arguments = "$Operation `"$Package`" /qn /norestart /l*v `"$log`""
    if ($InstallDirectory) {
        # msiexec requires NAME="value with spaces", rather than quoting the whole assignment.
        $start.Arguments += " INSTALLFOLDER=`"$InstallDirectory`""
    }

    Write-Host "Running MSI operation: $LogName"
    $process = [Diagnostics.Process]::Start($start)
    try {
        if (!$process.WaitForExit(90000)) {
            if (!$process.HasExited) { $process.Kill() }
            throw "msiexec timed out: $log"
        }
        if ($process.ExitCode -ne 0) {
            throw "msiexec failed ($($process.ExitCode)): $log"
        }
    } finally {
        $process.Dispose()
    }
}

function Assert-Installed($Package, [string]$Directory) {
    $related = @($installer.RelatedProducts($Package.UpgradeCode))
    $registered = @($installer.ProductsEx($Package.ProductCode, '', 7))
    if ($related.Count -ne 1 -or $related[0] -ne $Package.ProductCode -or
        $registered.Count -ne 1 -or $registered[0].Context() -ne 2 -or
        $installer.ProductState($Package.ProductCode) -ne 5) {
        throw "Expected only the per-user Altove $($Package.Version) registration."
    }
    $installedExe = Join-Path $Directory 'altove.exe'
    $installedNotice = Join-Path $Directory 'material-symbols-LICENSE.txt'
    foreach ($installedPath in @($installedExe, $installedNotice, $shortcut)) {
        if (!(Test-Path -LiteralPath $installedPath -PathType Leaf)) {
            throw "Installed file missing: $installedPath"
        }
    }
    $startMenu = New-Object -ComObject WScript.Shell
    if ([IO.Path]::GetFullPath($startMenu.CreateShortcut($shortcut).TargetPath) -ne $installedExe) {
        throw 'The Altove Start menu shortcut does not target the installed executable.'
    }
    if ([IO.File]::ReadAllText($settings) -cne $settingsFixture) {
        throw 'The installer changed the Altove settings.'
    }
}

function Assert-Uninstalled([string]$Directory) {
    if (@($installer.RelatedProducts($initial.UpgradeCode)).Count -ne 0) {
        throw 'An Altove product registration remained after uninstalling.'
    }
    foreach ($managedPath in @((Join-Path $Directory 'altove.exe'),
        (Join-Path $Directory 'material-symbols-LICENSE.txt'), $shortcut)) {
        if (Test-Path -LiteralPath $managedPath) { throw "Unexpected remaining path: $managedPath" }
    }
    if ([IO.File]::ReadAllText($settings) -cne $settingsFixture) {
        throw 'Uninstalling changed the Altove settings.'
    }
}

function Assert-ExecutableHash([string]$Directory) {
    $installedPath = Join-Path $Directory 'altove.exe'
    if ((Get-FileHash -LiteralPath $installedPath -Algorithm SHA256).Hash -ne $expectedHash) {
        throw 'The installed executable differs from the release build.'
    }
}

$initial = Read-Package $MsiPath
$upgrade = if ($UpgradeMsiPath) { Read-Package $UpgradeMsiPath } else { $null }
if ($upgrade -and ($upgrade.UpgradeCode -ne $initial.UpgradeCode -or
    $upgrade.ProductCode -eq $initial.ProductCode -or $upgrade.Version -lt $initial.Version)) {
    throw 'The upgrade MSI must have the same or a newer version, the same UpgradeCode, and a distinct ProductCode.'
}
if (@($installer.RelatedProducts($initial.UpgradeCode)).Count -ne 0) {
    throw 'An Altove installer registration already exists on this runner.'
}

$expectedHash = (Get-FileHash -LiteralPath $ExpectedExecutable -Algorithm SHA256).Hash
$repo = Join-Path $PSScriptRoot '../..'
$logs = [IO.Directory]::CreateDirectory((Join-Path $repo 'target/installer-test')).FullName
$fixture = [IO.Directory]::CreateDirectory(
    (Join-Path $env:RUNNER_TEMP ("Altove Installer Test " + [guid]::NewGuid().ToString('N')))
).FullName
$installFolder = Join-Path $fixture 'app'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Altove.lnk'
$dataFolder = Join-Path $env:LOCALAPPDATA 'Altove'
$defaultFolder = Join-Path $env:LOCALAPPDATA 'Programs/Altove'
$settings = Join-Path $dataFolder 'settings.json'
$settingsFixture = '{"version":1,"theme":"dracula"}'

foreach ($existing in @($dataFolder, $defaultFolder, $shortcut, 'HKCU:\Software\Altove\Installer')) {
    if (Test-Path -LiteralPath $existing) { throw "Altove path already exists: $existing" }
}
[void][IO.Directory]::CreateDirectory($dataFolder)
[IO.File]::WriteAllText($settings, $settingsFixture)

$shipping = if ($upgrade) { $upgrade } else { $initial }
try {
    Invoke-Msi '/i' $shipping.Path 'install-default.log'
    Assert-Installed $shipping $defaultFolder
    Assert-ExecutableHash $defaultFolder
} finally {
    if ($installer.ProductState($shipping.ProductCode) -eq 5) {
        Invoke-Msi '/x' $shipping.ProductCode 'uninstall-default.log'
    }
}
Assert-Uninstalled $defaultFolder

try {
    Invoke-Msi '/i' $initial.Path 'install.log' $installFolder
    Assert-Installed $initial $installFolder
    if ($upgrade) {
        # Exercise retention of the non-default directory during a major upgrade.
        Invoke-Msi '/i' $upgrade.Path 'upgrade.log'
        Assert-Installed $upgrade $installFolder
        if ($installer.ProductState($initial.ProductCode) -ne -1) {
            throw 'The previous Altove product remained registered after upgrading.'
        }
    }
    Assert-ExecutableHash $installFolder
} finally {
    $cleanupFailed = $false
    foreach ($package in @($upgrade, $initial)) {
        if ($package -and $installer.ProductState($package.ProductCode) -eq 5) {
            try {
                Invoke-Msi '/x' $package.ProductCode "uninstall-$($package.Version).log"
            } catch {
                $cleanupFailed = $true
                Write-Warning $_.Exception.Message
            }
        }
    }
    if ($cleanupFailed) { throw "Installer smoke-test cleanup failed. See $logs" }
}

Assert-Uninstalled $installFolder
Assert-Uninstalled $defaultFolder
Write-Host 'Altove MSI smoke test passed.'
