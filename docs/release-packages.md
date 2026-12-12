# Preparing the orcli release packages

Build the same orcli revision on each native target. Use Bash on Linux and macOS and Git Bash with an MSVC Rust toolchain on Windows. The installer only requires the tools already available on supported operating systems (`curl` and `tar`).

```bash
target=$(rustc -vV | sed -n 's/^host: //p')
bash scripts/package-release.sh --out "dist/matrix/$target"
```

| Native target | CLI archive | Installer |
| --- | --- | --- |
| Linux x86_64 | `orcli-x86_64-unknown-linux-gnu.tar.gz` | `install.sh` |
| macOS arm64 | `orcli-aarch64-apple-darwin.tar.gz` | `install.sh` |
| Windows x64 | `orcli-x86_64-pc-windows-msvc.tar.gz` | `install.ps1`, optionally launched by `install.cmd` |

Collect the three target directories and their `SHA256SUMS` files under `dist/matrix`, then assemble the release from the same orcli revision.

```bash
bash scripts/package-release.sh --assemble dist/matrix --out dist/release
```

The assembled `SHA256SUMS` lists all three archives. Each archive must contain the version and target named by the checkout and the platform's executable. Use the installer supplied with the selected release when testing an older release.

Prepare the harness separately using the native package builders and release dry run in [Orcharness's release guide](https://github.com/makescape/orcharness/blob/425146590a1c6ebd940094f4b9183502e3cc4192/docs/agents/release.md). Each target needs its `orcharness-kernel-<target>.tar.gz`, `orcharness-kernel-<target>.json` and both entries in the harness release's `SHA256SUMS`. The manifest must match the target and the RPC protocol of the candidate orcli. Only the Linux package includes the Bash harness.

## Release channels and integrity

The owner's 10 December 2026 distribution decision uses the existing GitHub Releases
for orcli and Orcharness. GitHub's release records replace the former Ed25519 catalogs.
The updater uses HTTPS, checks each archive against the release's `SHA256SUMS`, and
checks the harness manifest against the same file before reading its target, version
and RPC protocol. It checks the files in the harness archive against that manifest and
probes the packaged daemon's RPC protocol before activating it. SHA-256 checksums
verify integrity against the files published on the release.

Publish a regular release for the `stable` channel. The opt-in `latest` channel also
considers published prereleases, ordered by semantic version. Drafts are excluded from
both. Publish the archive, checksum file and, for the harness, the target manifest
together. Automatic upgrades preserve a newer installed version. An explicitly
requested orcli version can be used to return to a previous release.

## Native acceptance before publication

Stage the assembled orcli assets and the harness release list on a test mirror. Set `ORCLI_RELEASE_URL` to the orcli assets directory and `ORCLI_HARNESS_RELEASES` to the JSON release list. The harness list must reference the candidate's three assets for the target as a stable release, using URLs readable by `curl`. A `file://` mirror is sufficient. Keep the two variables set for all commands in the same terminal.

Run the following on native macOS arm64 and Linux x86_64 from the assembled assets directory. Use a configured local Codex engine and a fresh working directory for the turn.

```bash
export ORCLI_HOME="$(mktemp -d)"
bash ./install.sh --no-link
cli="$ORCLI_HOME/bin/orcli"
"$cli" --version
"$cli" status
"$cli" --engine codex --json -p 'Reply with exactly ORCLI_RELEASE_SMOKE.'
"$cli" call server_shutdown
```

On a clean Windows x64 machine without Rust or the MSVC build tools, run the equivalent from PowerShell in the assembled assets directory.

```powershell
$env:ORCLI_HOME = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid().ToString())
.\install.cmd -NoPath
if ($LASTEXITCODE -ne 0) { throw 'Install failed' }
$cli = Join-Path $env:ORCLI_HOME 'bin\orcli.exe'
& $cli --version
& $cli status
& $cli --engine codex --json -p 'Reply with exactly ORCLI_RELEASE_SMOKE.'
```

Confirm the CLI version, effective harness build and RPC protocol from `status`, and `ORCLI_RELEASE_SMOKE` in the turn's JSON `result`. Repeat installation on the same home with the target harness missing or incompatible and confirm that the previous executable and `harness/current` retain their exact contents. Publish and advertise the added targets only after the native acceptance checks pass.
