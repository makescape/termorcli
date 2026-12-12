#!/usr/bin/env bash
# Installs or updates orcli and its harness from a published release, without Rust or the
# sources, on Linux x86_64 or macOS arm64. On Windows x64, use install.ps1 from the release.
#
#   curl -fsSL https://github.com/makescape/orcli/releases/latest/download/install.sh | bash
#   bash install.sh [--version <tag>] [--home <dir>] [--no-link]
#
# Downloads orcli-<target>.tar.gz and SHA256SUMS and checks the archive, then has the new
# orcli verify and stage its harness from the releases of makescape/orcharness before activating
# the pair. Any refusal keeps the previous installation. Run it again to update.
#
# Installs under ORCLI_HOME, ~/Library/Application Support/orcli on macOS, or on Linux
# $XDG_DATA_HOME/orcli or ~/.local/share/orcli, and links
# ~/.local/bin/orcli. ORCLI_RELEASE_URL replaces the download address (tests, mirrors);
# ORCLI_HARNESS_RELEASES, the harness release list `harness update` reads.
set -euo pipefail

t() { if [ "${ORCLI_LANG:-}" = fr ]; then printf '%s' "$2"; else printf '%s' "$1"; fi; }
step() { printf '\033[33m==> %s\033[0m\n' "$1"; }
fail() { printf '%s%s\n' "$(t 'error: ' 'erreur : ')" "$1" >&2; exit 1; }
usage() {
    if [ "${ORCLI_LANG:-}" = fr ]; then
        cat <<'EOF'
Installe orcli et son harness sur Linux x86_64 ou macOS Apple Silicon, sans Rust.
  bash install.sh [--version <tag>] [--home <dossier>] [--no-link]
  --version <tag>   Version publiée à installer (par défaut, la dernière stable).
  --home <dossier>  Dossier d’installation (aussi ORCLI_HOME).
  --no-link         Ne crée pas le lien ~/.local/bin/orcli.
Le script vérifie les empreintes des fichiers avant de remplacer la version installée.
Sous Windows x64, utilise install.ps1 fourni avec la version publiée.
EOF
    else
        cat <<'EOF'
Install orcli and its harness on Linux x86_64 or Apple Silicon macOS without Rust.
  bash install.sh [--version <tag>] [--home <dir>] [--no-link]
  --version <tag>   Release to install (defaults to the latest stable release).
  --home <dir>      Installation folder (also ORCLI_HOME).
  --no-link         Do not create the ~/.local/bin/orcli link.
The installer checks file digests before replacing the installed version.
On Windows x64, use install.ps1 from the release.
EOF
    fi
}

repo="https://github.com/makescape/orcli/releases"
tag="" home="${ORCLI_HOME:-}" link=1
while [ $# -gt 0 ]; do
    case "$1" in
        --version) [ $# -ge 2 ] || fail "$(t "--version expects a tag" "--version attend un tag")"; tag="$2"; shift 2 ;;
        --home) [ $# -ge 2 ] || fail "$(t "--home expects a folder" "--home attend un dossier")"; home="$2"; shift 2 ;;
        --no-link) link=0; shift ;;
        -h|--help) usage; exit 0 ;;
        *) fail "$(t "unknown option: $1 (see --help)" "option inconnue : $1 (voir --help)")" ;;
    esac
done
if [ -n "${ORCLI_RELEASE_URL:-}" ]; then
    base="$ORCLI_RELEASE_URL"
elif [ -n "$tag" ]; then
    base="$repo/download/$tag"
else
    base="$repo/latest/download"
fi

case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
    Darwin-arm64) target=aarch64-apple-darwin ;;
    *) fail "$(t "no published build for $(uname -s) $(uname -m) yet: build from the sources (scripts/install.sh of the orcli repository)" \
        "pas encore de version publiée pour $(uname -s) $(uname -m) : compile depuis les sources (scripts/install.sh du dépôt orcli)")" ;;
esac
[ -n "$home" ] || {
    [ -n "${HOME:-}" ] || fail "$(t "HOME is not set: give --home <folder>" "HOME n'est pas défini : donne --home <dossier>")"
    case "$target" in
        aarch64-apple-darwin) home="$HOME/Library/Application Support/orcli" ;;
        *)
            if [[ ${XDG_DATA_HOME:-} == /* ]]; then
                home="$XDG_DATA_HOME/orcli"
            else
                home="$HOME/.local/share/orcli"
            fi
            ;;
    esac
}
command -v curl >/dev/null 2>&1 || fail "$(t "curl not found" "curl est introuvable")"
command -v tar >/dev/null 2>&1 || fail "$(t "tar not found" "tar est introuvable")"
sum() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

step "$(t "Downloading from $base" "Téléchargement depuis $base")"
archive="orcli-$target.tar.gz"
for file in SHA256SUMS "$archive"; do
    curl -fsSL --retry 2 -o "$work/$file" "$base/$file" || fail "$(t "cannot download $base/$file" "impossible de télécharger $base/$file")"
done

step "$(t "Checking the downloads" "Vérification des téléchargements")"
expected="$(awk -v name="$archive" '{ sub(/\r$/, "") } $2 == name || $2 == "*" name { print $1 }' "$work/SHA256SUMS")"
[ -n "$expected" ] || fail "$(t "$archive is not in SHA256SUMS" "$archive n'est pas dans SHA256SUMS")"
[ "$(sum "$work/$archive")" = "$expected" ] || fail "$(t "$archive does not match its SHA-256: nothing was changed" "$archive ne correspond pas à son SHA-256 : rien n'a été changé")"
mkdir -p "$work/app"
tar -xzf "$work/$archive" -C "$work/app"
programs=("$work/app/"*/orcli)
if [ "${#programs[@]}" != 1 ] || [ ! -f "${programs[0]}" ] || [ ! -x "${programs[0]}" ]; then
    fail "$(t "unexpected archive layout" "contenu d'archive inattendu")"
fi
cli="${programs[0]}"

installed="$("$cli" --version)"
step "$(t "Installing orcli and its harness" "Installation d’orcli et de son harness")"
ORCLI_HOME="$home" "$cli" __install-release

if [ "$link" = 1 ]; then
    links="$HOME/.local/bin"
    mkdir -p "$links"
    ln -sf "$home/bin/orcli" "$links/orcli"
    case ":$PATH:" in
        *":$links:"*) ;;
        *) printf "    %s\n      export PATH=\"%s:\$PATH\"\n" \
            "$(t "$links is not in PATH: add to your shell profile" "$links n’est pas dans PATH : ajoute à ton profil de shell")" "$links" ;;
    esac
fi
printf '\n\033[32m%s\033[0m\n' "$(t "$installed installed in $home/bin" "$installed installé dans $home/bin")"
echo "$(t 'Run it with:' 'Lance-le avec :') orcli"
