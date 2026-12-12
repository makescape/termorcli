<#
.SYNOPSIS
  Builds orcli and the orcharness-kernel daemon from local checkouts and installs both, so that
  `orcli` starts the app from any terminal.

.DESCRIPTION
  Installs, under the orcli folder (%LOCALAPPDATA%\orcli unless ORCLI_HOME or -OrcliHome):
    bin\orcli.exe                         the app
    harness\<version>+<commit>-local\       a harness package: harness.json and bin\orcharness-kerneld.exe
    harness\current                         the name of that package
  and adds bin\ to the user's PATH. Run it again after a change to rebuild and replace.

.PARAMETER Harness
  The orcharness checkout to build the daemon from. Default: ..\orcharness beside this repository.
.PARAMETER DebugBuild
  Build both in the dev profile: faster to compile, slower to run.
.PARAMETER SkipHarness
  Only rebuild and install orcli; keep the installed harness (refused if its RPC protocol differs).
.PARAMETER NoPath
  Do not touch the user's PATH.
#>
param(
    [string]$Harness,
    [string]$OrcliHome,
    [switch]$DebugBuild,
    [switch]$SkipHarness,
    [switch]$NoPath,
    [Alias("h")] [switch]$Help
)

$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding $false

function T([string]$english, [string]$french) {
    if ($env:ORCLI_LANG -ceq 'fr') { return $french }
    return $english
}

if ($Help) {
    $english = @'
Install orcli and its harness from local checkouts on Windows.
  install.cmd [-Harness <folder>] [-OrcliHome <folder>] [-DebugBuild] [-SkipHarness] [-NoPath]
  -Harness <folder>     Checkout of orcharness (default: ../orcharness).
  -OrcliHome <folder>   Installation folder (also ORCLI_HOME).
  -DebugBuild           Use debug binaries.
  -SkipHarness          Keep the active harness and check its RPC protocol.
  -NoPath               Keep the user and terminal PATH.
'@
    $french = @'
Installe orcli et son harness à partir de dépôts locaux sous Windows.
  install.cmd [-Harness <dossier>] [-OrcliHome <dossier>] [-DebugBuild] [-SkipHarness] [-NoPath]
  -Harness <dossier>    Dépôt orcharness (par défaut : ../orcharness).
  -OrcliHome <dossier>  Dossier d’installation (aussi ORCLI_HOME).
  -DebugBuild           Utilise les binaires de débogage.
  -SkipHarness          Garde le harness actif et vérifie son protocole RPC.
  -NoPath               Conserve le PATH de l’utilisateur et du terminal.
'@
    Write-Output (T $english $french)
    return
}

function Add-PathEntry([string]$path, [string]$entry) {
    $entries = @($path.Split(';') | Where-Object { $_ })
    if ($entries -contains $entry) { return $path }
    return ($entries + $entry) -join ';'
}

function Write-Step([string]$text) {
    Write-Host "==> $text" -ForegroundColor Yellow
}

# cargo in `dir`; its failure stops the script.
function Invoke-Cargo([string]$dir, [string[]]$arguments) {
    Push-Location $dir
    try {
        & cargo @arguments
        if ($LASTEXITCODE -ne 0) { throw (T "cargo $($arguments -join ' ') failed in $dir" "cargo $($arguments -join ' ') a échoué dans $dir") }
    } finally {
        Pop-Location
    }
}

# A file copied over an installed one. A running program holds its file on Windows: it
# cannot be overwritten, but it can be renamed. The old one is put aside, the session that
# runs it keeps it, and a later run of this script removes it once nothing holds it.
function Copy-Program([string]$from, [string]$to) {
    $dir = Split-Path -Parent $to
    $name = Split-Path -Leaf $to
    Get-ChildItem -LiteralPath $dir -Filter "$name.old-*" -ErrorAction SilentlyContinue |
        ForEach-Object { try { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction Stop } catch {} }
    try {
        Copy-Item -LiteralPath $from -Destination $to -Force -ErrorAction Stop
        return
    } catch {}
    try {
        $aside = "$to.old-$([DateTime]::Now.Ticks)"
        Rename-Item -LiteralPath $to -NewName (Split-Path -Leaf $aside) -ErrorAction Stop
        Copy-Item -LiteralPath $from -Destination $to -Force -ErrorAction Stop
        Write-Host (T "    $name is in use: replaced. Open sessions keep the previous one until they end." "    $name en cours d’utilisation : remplacé. Les sessions ouvertes gardent l’ancien jusqu’à leur fin.") -ForegroundColor DarkGray
    } catch {
        throw (T "Could not replace ${to}: close any open orcli sessions, then rerun the installer ($($_.Exception.Message))" "Impossible de remplacer $to : ferme les sessions orcli ouvertes, puis relance ce script ($($_.Exception.Message))")
    }
}

$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
if (-not $OrcliHome) {
    if ($env:ORCLI_HOME) { $OrcliHome = $env:ORCLI_HOME } else { $OrcliHome = Join-Path $env:LOCALAPPDATA 'orcli' }
}
$binDir = Join-Path $OrcliHome 'bin'
$flavor = 'release'
$buildArgs = @('build', '--locked', '--release')
if ($DebugBuild) {
    $flavor = 'debug'
    $buildArgs = @('build', '--locked')
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw (T 'cargo was not found. Install Rust (https://rustup.rs) and rerun the installer.' 'cargo est introuvable. Installe Rust (https://rustup.rs) puis relance ce script.')
}

Write-Step (T "Compiling orcli ($flavor)" "Compilation de orcli ($flavor)")
Invoke-Cargo $root $buildArgs
# Put in place last: the new orcli first checks the harness it will run, and a refusal
# keeps the installed pair as it was.
$cli = Join-Path $root "target\$flavor\orcli.exe"
if (-not (Test-Path $cli)) { throw (T "$cli was not found after compilation" "$cli introuvable après la compilation") }

if (-not $SkipHarness) {
    if (-not $Harness) { $Harness = Join-Path $root '..\orcharness' }
    if (-not (Test-Path (Join-Path $Harness 'Cargo.toml'))) {
        throw (T "Orcharness checkout not found in $Harness. Give -Harness <folder>." "Dépôt orcharness introuvable dans $Harness. Donne -Harness <dossier>.")
    }
    $Harness = (Resolve-Path $Harness).Path

    # The package says what it is: the workspace version, the commit, and the RPC protocol of the source.
    $manifestToml = Get-Content -Raw (Join-Path $Harness 'Cargo.toml')
    if ($manifestToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') { throw (T 'Could not read the Orcharness workspace version' 'Version du workspace orcharness illisible') }
    $version = $Matches[1]
    $rpcSource = Get-Content -Raw (Join-Path $Harness 'rpc\src\lib.rs')
    if ($rpcSource -notmatch 'PROTOCOL_VERSION:\s*u32\s*=\s*(\d+)') { throw (T 'Could not read the Orcharness RPC protocol' 'Protocole RPC de orcharness illisible') }
    $protocol = [int]$Matches[1]
    $commit = (& git -C $Harness rev-parse --short=7 HEAD)
    if ($LASTEXITCODE -ne 0 -or -not $commit) { $commit = 'inconnu' }
    $build = "$version+$commit"
    $name = "$build-local"
    # Baked into the daemon, so that it reports the build its manifest names.
    $env:ORCHARNESS_KERNEL_BUILD_ID = $build

    Write-Step (T "Compiling orcharness-kerneld ($flavor) from $Harness" "Compilation de orcharness-kerneld ($flavor) depuis $Harness")
    Invoke-Cargo $Harness ($buildArgs + @('-p', 'orcharness-kernel-host', '--bin', 'orcharness-kerneld'))

    # Staged beside the packages, checked by the new orcli, then put in place.
    $package = Join-Path $OrcliHome "harness\$name"
    $staging = Join-Path $OrcliHome "harness\.staging.$PID"
    if (Test-Path $staging) { Remove-Item -LiteralPath $staging -Recurse -Force }
    New-Item -ItemType Directory -Force (Join-Path $staging 'bin') | Out-Null
    Copy-Item -LiteralPath (Join-Path $Harness "target\$flavor\orcharness-kerneld.exe") -Destination (Join-Path $staging 'bin\orcharness-kerneld.exe')

    # The Claude engine needs its bridge beside the daemon; it is built apart, with Bun.
    $sdkManifest = Join-Path $Harness 'kernel\claude-sdk\dist\manifest.json'
    $sdk = if (Test-Path $sdkManifest) { Get-Content -Raw $sdkManifest | ConvertFrom-Json }
    $target = (& rustc -vV | Select-String '^host: (.+)$').Matches.Groups[1].Value
    if ($sdk -and $sdk.target -eq $target) {
        Copy-Item -LiteralPath (Join-Path $Harness "kernel\claude-sdk\dist\$($sdk.executable)") -Destination (Join-Path $staging 'bin\orcharness-kernel-claude-sdk.exe')
        # The daemon takes a bridge only with its bridge.json beside it, naming it and its sha256.
        Copy-Item -LiteralPath (Join-Path $Harness 'kernel\claude-sdk\dist\bridge.json') -Destination (Join-Path $staging 'bin\bridge.json')
        $bridge = Get-Content -Raw (Join-Path $staging 'bin\bridge.json') | ConvertFrom-Json
        $digest = (Get-FileHash -Algorithm SHA256 (Join-Path $staging 'bin\orcharness-kernel-claude-sdk.exe')).Hash.ToLowerInvariant()
        if ($bridge.executable -ne 'orcharness-kernel-claude-sdk.exe' -or $bridge.sha256 -ne $digest) {
            throw (T "bridge.json in $Harness\kernel\claude-sdk\dist does not match the bridge. Run bun run build in claude-sdk." "Le bridge.json de $Harness\kernel\claude-sdk\dist ne correspond pas au pont. Relance bun run build dans claude-sdk.")
        }
    } else {
        Write-Host (T "    Claude SDK bridge missing. Claude cannot start. In $Harness\kernel\claude-sdk, run bun install, then bun run build. Rerun this script." "    Pont Claude SDK absent. Claude ne pourra pas démarrer. Dans $Harness\kernel\claude-sdk, lance bun install, puis bun run build. Relance ce script.") -ForegroundColor DarkGray
    }

    $manifest = [ordered]@{
        format      = 1
        id          = 'orcharness'
        name        = 'Orcharness'
        version     = $build
        launch      = [ordered]@{ protocol = 1; program = 'bin/orcharness-kerneld.exe'; args = @('--stdio') }
        rpcProtocol = $protocol
    }
    # Without a byte order mark: orcli reads these two files as plain UTF-8.
    [System.IO.File]::WriteAllText((Join-Path $staging 'harness.json'), ($manifest | ConvertTo-Json -Depth 4) + "`n", $utf8)

    Write-Step (T "Checking the RPC protocol of harness $build" "Vérification du protocole RPC du harness $build")
    & $cli check-package $staging
    if ($LASTEXITCODE -ne 0) {
        Remove-Item -LiteralPath $staging -Recurse -Force
        throw (T "This orcli refused the candidate harness. The previous installation remains in place." "Le candidat harness est refusé par ce orcli. L’installation précédente reste en place.")
    }

    Write-Step (T "Installing harness $build" "Installation du harness $build")
    New-Item -ItemType Directory -Force (Join-Path $package 'bin') | Out-Null
    foreach ($file in @('bin\orcharness-kerneld.exe', 'bin\orcharness-kernel-claude-sdk.exe', 'bin\bridge.json')) {
        if (Test-Path (Join-Path $staging $file)) { Copy-Program (Join-Path $staging $file) (Join-Path $package $file) }
    }
    Copy-Item -LiteralPath (Join-Path $staging 'harness.json') -Destination (Join-Path $package 'harness.json') -Force
    # The new orcli goes in before the pointer moves and before the older packages go: if
    # it cannot be written (a locked file, a full disk), the pair installed before stays whole.
    New-Item -ItemType Directory -Force $binDir | Out-Null
    Copy-Program $cli (Join-Path $binDir 'orcli.exe')
    [System.IO.File]::WriteAllText((Join-Path $OrcliHome 'harness\current'), "$name`n", $utf8)
    Remove-Item -LiteralPath $staging -Recurse -Force
    # Only the package just installed stays: the others are no longer reachable from `current`.
    # A package whose daemon is still running is locked on Windows: it goes at the next install.
    Get-ChildItem -LiteralPath (Join-Path $OrcliHome 'harness') -Directory |
        Where-Object { $_.Name -ne $name -and -not $_.Name.StartsWith('.') -and (Test-Path (Join-Path $_.FullName 'harness.json')) } |
        ForEach-Object { try { Remove-Item -LiteralPath $_.FullName -Recurse -Force -ErrorAction Stop } catch {} }
} else {
    $current = Join-Path $OrcliHome 'harness\current'
    if (Test-Path $current) {
        # The harness stays: the new orcli must speak its protocol.
        Write-Step (T 'Checking the installed harness RPC protocol' 'Vérification du protocole RPC du harness installé')
        $active = Join-Path $OrcliHome "harness\$((Get-Content -LiteralPath $current -TotalCount 1).Trim())"
        & $cli check-package $active
        if ($LASTEXITCODE -ne 0) { throw (T "This orcli refused the installed harness. The previous installation remains in place." "Le harness installé est refusé par ce orcli. L’installation précédente reste en place.") }
    }
    New-Item -ItemType Directory -Force $binDir | Out-Null
    Copy-Program $cli (Join-Path $binDir 'orcli.exe')
}

if (-not $NoPath) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $updatedPath = Add-PathEntry $userPath $binDir
    if ($updatedPath -ne $userPath) {
        Write-Step (T "Adding $binDir to the user's PATH" "Ajout de $binDir au PATH de l’utilisateur")
        [Environment]::SetEnvironmentVariable('Path', $updatedPath, 'User')
    }
    # This terminal too, without waiting for a new one.
    $env:Path = Add-PathEntry $env:Path $binDir
}

$installed = & (Join-Path $binDir 'orcli.exe') --version
Write-Host ''
Write-Host (T "$installed installed in $binDir" "$installed installé dans $binDir") -ForegroundColor Green
if ($NoPath) {
    Write-Host (T "Run it with $(Join-Path $binDir 'orcli.exe')" "Lance-le avec $(Join-Path $binDir 'orcli.exe')")
} else {
    Write-Host (T 'Run orcli in a new terminal if this one cannot find it yet.' 'Lance orcli dans un nouveau terminal si la commande est encore inconnue ici.')
}
