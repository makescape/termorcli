<#
.SYNOPSIS
  Installs or updates prebuilt orcli and its harness on Windows x64, without Rust.
.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
.EXAMPLE
  .\install.cmd -Version v0.2.0 -OrcliHome C:\orcli -NoPath
#>
param(
    [string]$Version,
    [string]$OrcliHome = $env:ORCLI_HOME,
    [switch]$NoPath,
    [Alias("h")] [switch]$Help
)

$ErrorActionPreference = 'Stop'

function Localized([string]$English, [string]$French) {
    if ($env:ORCLI_LANG -eq 'fr') { return $French }
    return $English
}

if ($Help) {
    $english = @'
Install orcli and its harness on Windows x64 without Rust.
  install.cmd [-Version <tag>] [-OrcliHome <folder>] [-NoPath]
  -Version <tag>       Release to install (defaults to the latest stable release).
  -OrcliHome <folder>  Installation folder (also ORCLI_HOME).
  -NoPath              Keep the user and terminal PATH.
'@
    $french = @'
Installe orcli et son harness sous Windows x64 sans Rust.
  install.cmd [-Version <tag>] [-OrcliHome <dossier>] [-NoPath]
  -Version <tag>        Version publiée à installer (par défaut, la dernière stable).
  -OrcliHome <dossier>  Dossier d’installation (aussi ORCLI_HOME).
  -NoPath               Conserve le PATH de l’utilisateur et du terminal.
'@
    Write-Output (Localized $english $french)
    return
}

if ((Get-CimInstance -ClassName Win32_Processor | Select-Object -First 1).Architecture -ne 9) {
    throw (Localized 'This installer requires Windows x64.' 'Cet installateur nécessite Windows x64.')
}
if (-not $OrcliHome) { $OrcliHome = Join-Path $env:LOCALAPPDATA 'orcli' }
$OrcliHome = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OrcliHome)
$binDir = Join-Path $OrcliHome 'bin'
$repo = 'https://github.com/makescape/orcli/releases'
$base = if ($env:ORCLI_RELEASE_URL) { $env:ORCLI_RELEASE_URL.TrimEnd('/') }
    elseif ($Version) { "$repo/download/$Version" }
    else { "$repo/latest/download" }

foreach ($tool in @('curl.exe', 'tar.exe')) {
    if (-not (Get-Command $tool -CommandType Application -ErrorAction SilentlyContinue)) {
        throw (Localized "$tool not found." "$tool est introuvable.")
    }
}

$archive = 'orcli-x86_64-pc-windows-msvc.tar.gz'
$work = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $work | Out-Null
$previousHome = $env:ORCLI_HOME
try {
    Write-Host (Localized "Downloading from $base" "Téléchargement depuis $base")
    foreach ($file in @('SHA256SUMS', $archive)) {
        & curl.exe -fsSL --retry 2 -o (Join-Path $work $file) "$base/$file"
        if ($LASTEXITCODE -ne 0) {
            throw (Localized "Cannot download $base/$file" "Impossible de télécharger $base/$file")
        }
    }
    $archivePath = Join-Path $work $archive
    $digest = (Get-FileHash -Algorithm SHA256 -LiteralPath $archivePath).Hash
    $pattern = '^([a-f0-9]{64}) +\*?' + [regex]::Escape($archive) + '$'
    $expected = @(Get-Content -LiteralPath (Join-Path $work 'SHA256SUMS') |
        ForEach-Object { if ($_ -match $pattern) { $Matches[1] } })
    if ($expected.Count -ne 1 -or $expected[0] -ne $digest) {
        throw (Localized "$archive does not match SHA256SUMS." "$archive ne correspond pas à SHA256SUMS.")
    }

    $app = Join-Path $work 'app'
    New-Item -ItemType Directory -Path $app | Out-Null
    & tar.exe -xzf $archivePath -C $app
    if ($LASTEXITCODE -ne 0) {
        throw (Localized "Cannot unpack $archive." "Impossible de décompresser $archive.")
    }
    $cli = @(Get-ChildItem -LiteralPath $app -Directory | ForEach-Object {
        $program = Join-Path $_.FullName 'orcli.exe'
        if (Test-Path -LiteralPath $program -PathType Leaf) { $program }
    })
    if ($cli.Count -ne 1) {
        throw (Localized 'Unexpected archive layout.' "Contenu d’archive inattendu.")
    }
    $program = $cli[0]
    $installed = & $program --version
    if ($LASTEXITCODE -ne 0) {
        throw (Localized 'Cannot run the downloaded orcli.' 'Impossible de lancer le binaire orcli téléchargé.')
    }
    Write-Host (Localized 'Installing orcli and its harness' "Installation d’orcli et de son harness")
    $env:ORCLI_HOME = $OrcliHome
    & $program __install-release
    if ($LASTEXITCODE -ne 0) {
        throw (Localized 'Could not install the orcli and harness pair.' "Impossible d’installer la paire orcli et harness.")
    }
} finally {
    $env:ORCLI_HOME = $previousHome
    Remove-Item -LiteralPath $work -Recurse -Force
}

if (-not $NoPath) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @($userPath -split ';' | Where-Object { $_ })
    if ($entries -notcontains $binDir) {
        [Environment]::SetEnvironmentVariable('Path', (($entries + $binDir) -join ';'), 'User')
    }
    if (($env:Path -split ';') -notcontains $binDir) { $env:Path = "$env:Path;$binDir" }
}
Write-Host (Localized "$installed installed in $binDir" "$installed installé dans $binDir") -ForegroundColor Green
