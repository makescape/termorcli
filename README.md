# orcli

[![Release](https://img.shields.io/github/v/release/makescape/orcli?label=release)](https://github.com/makescape/orcli/releases/latest)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-2021-orange)
[![Platforms](https://img.shields.io/badge/v0.2.0-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey)](https://github.com/makescape/orcli/releases/tag/v0.2.0)
![Validation: local](https://img.shields.io/badge/validation-local-inactive)

A coding agent in your terminal. orcli drives Claude Code, Codex and other engines through
[Orcharness](https://github.com/makescape/orcharness). Kernel runs the model's code in a sandboxed
Python kernel. Bash runs one shell tool in Bubblewrap on Linux. Both support permission cards and
changing engines within the same task.

> [!NOTE]
> [orcli v0.2.0](https://github.com/makescape/orcli/releases/tag/v0.2.0) includes **Linux x86_64**,
> **macOS on Apple Silicon** and **Windows x64** packages. The Bash harness is Linux only.
> This README describes the current source tree. See [Install](#install) for the published packages.

## Contents

- [Features](#features)
- [Quick start](#quick-start)
- [Install](#install)
- [Layout on a machine](#layout-on-a-machine)
- [Commands](#commands)
- [Current limits](#current-limits)
- [Install from local checkouts](#install-from-local-checkouts)
- [Development](#development)
- [License](#license)

## Features

- **Interactive sessions** with a sidebar: session, context used, cost, the account's quotas, changed files.
- **Permission cards** before a command or a write: allow once, for the turn, or deny with a note.
- **Modes**: `plan`, `auto` (default), and `full` (`--yolo`, outside the sandbox, at your own risk).
- **One-shot mode** for scripts: `orcli -p "<prompt>"`, with `--json` or `--json-stream` output.
- **Sessions** to resume, in this folder (`-c`) or any (`resume --all`).
- **Engine handoff** with `/engine`, keeping the conversation and working directory within the same task.
- **MCP servers** from your own configuration (`orcli mcp list`, `mcp add`, `mcp auth`).
- English or French interface (`--lang fr`).

## Quick start

On Linux or macOS, run the installer below. On Windows, use the [Windows installer](#install)
and start with `cd your-project` in the same example.

```sh
curl -fsSL https://github.com/makescape/orcli/releases/latest/download/install.sh | bash
cd your-project
orcli doctor            # which engines can run, and why one cannot
orcli                   # open an interactive session in this folder
orcli -p "Explain this repository in five lines"
```

The Linux package installs both harnesses. Use `orcli --harness bash doctor` to check Bash and its
available engines. With Grok signed in, `orcli --harness bash --engine grok` opens a Bash session.
Kernel and Bash store their sessions in separate data folders.

orcli is a client of the orcharness-kernel daemon: it installs an orcharness-kernel package, starts its
`orcharness-kerneld` and drives it over the JSON-lines RPC. The CLI and the harness are updated separately as
long as both speak the same RPC protocol (`rpcProtocol` of the package manifest and of `harness_status`):
orcli refuses a package, or a daemon given with `--harness`, of another protocol, or one that does not say
which, and names both versions and the side to update. Protocol 2 (December 2026, the OpenCode RPC methods
removed), protocol 3 (the move to termorch-kernel), and protocol 4 (Orcharness) each needed
the client and harness updated together.

Upgrading from the former `termorcli` beta requires running the installer above once. Its
updater expects the old archive names. orcli installs in its own directory, so the former
config, sessions and logins remain in the former data directories. To keep global
harness rules, put them in `$XDG_CONFIG_HOME/orcharness` (defaults to
`~/.config/orcharness`). The previous global hooks remain active until there is an
Orcharness `hooks.json`. Move project declarations to `.orcharness/` when switching
that project. Re-register shell completions with `orcli completions <shell>`.

## Layout on a machine

```
<home>/
  harness/
    current                  text file: the name of the active package folder
    <build id>-<target>/     an orcharness-kernel package as published
      harness.json           version, rpcProtocol, launch program, SHA-256 of each file
      bin/orcharness-kerneld
  data/                      journal, tasks, accounts: orcli's own, never shared
  history.jsonl              the messages sent, for the arrows of the composer
  last.json                  the engine last used, and each engine's model and effort: the next session opens on them
```

`<home>` is `%LOCALAPPDATA%\orcli` on Windows, `~/Library/Application Support/orcli` on macOS,
`$XDG_DATA_HOME/orcli` for an absolute XDG path or `~/.local/share/orcli` otherwise on Linux.

What you edit by hand lives apart, in `~/.orcli` on every system (`%USERPROFILE%\.orcli` on
Windows), as Claude Code has `~/.claude`:

```
~/.orcli/
  config.json                your defaults, profiles and keys (optional)
  commands/*.md              your own slash commands
```

`ORCLI_HOME` replaces both folders with one.

## Commands

```
orcli                      Opens an interactive session in the current folder
orcli resume               Picks a past session
orcli -c                   Opens the latest session of this folder
orcli -s <id>              Opens a specific session
orcli -c -p <prompt>        Continues the latest session for one turn
orcli -s <id> -p <prompt>   Continues a specific session for one turn
orcli review --base main --json
orcli review --commit <ref>
orcli review --uncommitted
orcli review "inspect the CLI argument handling"
orcli status [--json]      Starts the harness and prints its version, sandbox and RPC protocol
orcli doctor [--json]      What the harness says of itself and of each engine, and why one cannot run
orcli call <method> [JSON] One raw RPC call, its answer on stdout
orcli sessions list [--all] [--archived] [--json]
orcli sessions export <id> [--json] [-o <file>]
orcli sessions archive <id>
orcli sessions unarchive <id>
orcli sessions delete <id> [--yes]
orcli mcp list [--json]    The MCP servers of your file and of this folder, with their status and source
orcli mcp add <name> --url <url> [--header name=value]...
orcli mcp add <name> [--env name=value]... -- <command>...
                               Adds a remote or a local MCP server to the harness's own mcp.json
orcli mcp auth <name>      Signs in to an MCP server with OAuth: its page in the browser, or the
                               address the browser landed on pasted back; Ctrl+C cancels the sign-in
orcli mcp logout <name>    Removes the OAuth credentials of an MCP server
                               auth, logout: --source claude|codex|opencode|user names the declaration
                               of a name Claude's and Codex's own files declare differently
orcli completions <shell>  Prints a completion script (bash, zsh, fish or powershell)
orcli check-package <dir>  Whether this orcli can run the harness package in that folder:
                               its manifest, then its daemon's `--rpc-protocol`, must say its RPC protocol
orcli upgrade harness [--channel stable|latest]
                           Updates the harness for this orcli's RPC protocol (alias: harness update)
orcli upgrade [<version>]  Updates orcli and its harness (alias: update). An orcli build from the
                               sources only updates its harness
orcli update --check       Checks release metadata online without modifying the installation
```

Pass a prompt without `-p` to open the interactive composer with an editable draft, for example
`orcli "summarize the changes"`. The same works with `-c` or `-s <id>`. Press Enter to send it.
Use `--` before a draft that starts with a command name, as in `orcli -- status of the tests`.

Use `orcli --cd ../project` to work from another folder. In print mode and when resuming the
latest session with `-c`, that folder plays the same role as the current working directory.

The first local command that needs a daemon installs a compatible stable harness package
when none is installed. It shows progress on standard error. An update leaves active
daemon turns running. The CLI asks a daemon using the previous build to stop only when
opening another connection. If the new harness fails to start and the last working package
speaks the same RPC protocol, the CLI restores that package. An explicit `orcli upgrade <version>` can
return an installer-managed CLI to an earlier published version and its compatible harness.

Use `orcli sessions list --json` for session IDs, folders, titles, status, archive flags, and
`updatedAtMs` (Unix milliseconds when available). Add `--all` for every folder and
`--archived` to include archived sessions. `sessions export` uses the same transcript as
`/export`. Kernel session deletion removes its transcript, its worktree and uncommitted changes
after confirmation. Pass `--yes` for a script that has already confirmed deletion.

Print mode's `--continue` and `--session` keep the past session's engine and account. A missing
session reports an error on stderr and exits nonzero. A `-p` run closes its session once the turn
ends, so its kernel stops and a following `-c` or `-s` reopens it. Ctrl+C (or SIGTERM, SIGHUP) stops
the turn, and the commands it runs, before orcli exits with code 130.

On Kernel, use `orcli -s <id> --fork` or `orcli -c --fork -p "try a continuation"` to continue
from a copy of the session's latest checkpoint. The original does not receive a new turn.
Print mode reports the copy's ID in the text summary and in JSON's `taskId`.

Use `orcli -p --ephemeral "summarize the changes"` for a fresh one-shot run on a local Kernel
harness that advertises `ephemeralSessionProtocol: 1`. The prompt and transcript stay in the
daemon's memory. The session is absent from session lists and cannot be resumed, including after
failure or cancellation. `--continue`, `--session`, and `--workers` are incompatible with this
option. Standard output, `--output`, and workspace writes follow their usual behavior.

Use `orcli -p --archived "summarize the changes"` on Kernel to retain the session in the
archives, even if the turn fails. It remains available by ID with `-s`. Use `--timeout <seconds>`
to change the turn's time limit from its default of 3600 seconds.

With a Kernel supporting turn limits, `--max-cost <dollars>` and `--max-steps <count>`
pass limits to the daemon on new or resumed print turns. Steps count tool calls.
The cost limit applies as usage arrives, so the last request may take the total over it.
Missing or unpriced usage ends the capped turn with an error.

On a new local Kernel session, repeat `--add-dir <folder>` or use `/add-dir <folder>`
before the first message. The daemon validates the requested folders. The sidebar and
`/status` show them. Writes to extra folders are direct and outside the task's checkpoints.
Older daemons report an error if they cannot apply the option.

Attach images to a Kernel print turn with `orcli -p "describe these images" -i one.png -i two.jpg`.
PNG, JPEG, GIF, and WebP files use the same limits as the interactive composer, up to 10 images
and 3.75 MB per image after scaling, with a longest side of 3000 pixels.

Engine and provider retention is separate from the Orcharness session store. Engine history,
provider logs, daemon diagnostics, and orcli RPC debug logs follow their own settings.

With `--placement worktree`, the turn works in a detached worktree of the data folder and nothing
brings its changes back: `-p` names that worktree and its base commit on stderr, and `--json` gives
them as `worktree` (`path`, `base`; null for a turn in the folder).

In print mode, use `--json` for one final object, or `--json-stream` for live JSON lines on
stdout. The stream emits `text` (with `text`), `tool` (with `id`, `name`, `target`,
and `status`), and `question` (with the request in `question` and `status: "skipped"`).
The last line has `type: "result"` and all the fields of `--json`. Besides `result`, `costUsd` (the
session's total) and `contextTokens`, the object gives `model`, the model that wrote most of the turn,
and `usage`, the turn's `inputTokens`, `outputTokens`, `cacheReadTokens` and `cacheWriteTokens`, as
the harness counted them for the cost (null when it has none).

Print mode refuses every permission card, since no one is there to answer it (fewer cards come with
`--mode auto` or `--yolo`; a host command always asks). Each refusal is said on stderr and listed in
`permissionDenials`, the model is told no one could answer, and the run exits with 1.

Use `-o <file>` or `--output <file>` to also write the last assistant message as plain text to a file.
A write error goes to stderr and exits nonzero after the turn.

With `git diff | orcli -p "review this"`, the diff follows the prompt in a `<stdin>`
block. With `orcli -p` and no prompt argument, stdin provides the whole prompt.

### Git review

Run `orcli review` from inside a Git worktree with one of these scopes.

- `--base <ref>` reviews the committed diff from the unique merge base with the local ref
  to the current HEAD. orcli resolves both endpoints and the merge base to commit IDs first.
- `--commit <ref>` reviews one resolved commit. For a merge commit the comparison is
  against its first parent.
- `--uncommitted` reviews staged, unstaged and untracked changes. The turn reads the live
  worktree and index, so keep both stable while it runs. A clean worktree needs no model turn.
- A quoted instruction sets a custom review scope, such as a directory or behavior to inspect.

A review starts a new read-only Plan session at the root of the current worktree. The
model's findings are text on stdout, or in the `result` field with `--json`. Use the exit
code and `status` to see how the command ended.

| Exit code | JSON `status` | Meaning |
| --- | --- | --- |
| 0 | `completed` | The turn finished. `result` may contain findings. |
| 0 | `no_changes` | The worktree was clean for `--uncommitted`. |
| 1 | `failed` | Daemon startup, review execution or a permission request failed. |
| 2 | `invalid_scope` | The Git scope could not be resolved. |
| 130 | `failed` | The review was interrupted. |

With `--json`, these outcomes include `scope`, `result`, `isError` and `error`.
`scope.kind` is `base` (with `base`, `mergeBase` and `head` commit IDs), `commit` (with
the `commit` ID) or `uncommitted`. An unresolved scope has `scope: null`. Turns that ran
include the usual print-mode metadata. CLI argument or configuration errors, including
conflicting scopes, exit with code 2 and a diagnostic on stderr.

Enable completions with the command for your shell.

```bash
source <(orcli completions bash)         # Bash
autoload -Uz compinit && compinit           # Zsh, if not already initialized
source <(orcli completions zsh)          # Zsh
orcli completions fish | source          # Fish
orcli completions powershell | Out-String | Invoke-Expression  # PowerShell
```

The session is a full-screen interface (ratatui) that reads as a chat: the conversation, a status
line, the composer, and on a wide terminal a sidebar with the session (its values in colour), its
context (tokens, share of the model's context window, cost, tool calls, read from the task's journal
after each turn) and the files it changed. The user's messages are on the left after an accent bar; each turn of
the model starts with a header in the engine's colour (`◆ Codex · model · effort`) and ends with a
footer (`✓ done in 12s · 3 tools · 11.2k tokens · $0.02`, or stopped, or failed). Its reasoning shows
live (`⣾ Thinking… 4s` and its last lines), then folds into one row (`▸ Thought for 6s`); its tool
calls are a timeline of steps, one row each with their state, kind, target and duration, sub-agents
under their delegation. A click on a reasoning or a step opens it, `ctrl+o` opens them all. The
model's text is revealed smoothly as it comes, and a permission card takes the place of the composer
until it is answered. The composer shows the message's images and `$names` as chips, and a toolbar
whose model, effort, speed and mode each open their list on a click.

Press `ctrl+p` to open the command palette or type `/` in an empty composer to see suggestions.
Tab completes a name or value. Enter opens the selected command in a dialog. For example,
`/config` opens display settings, `/effort high` highlights `high` and `/rename First draft`
lets you edit the title. Press Enter in the dialog to apply the choice. Actions such as
`/new` and `/quit` wait for confirmation. Esc, the close button and a click outside dismiss
the dialog or go back one level. With the composer active, Esc stops the running turn.

`shift+tab` cycles through Plan, Auto and YOLO. `/plan` switches between Plan and the last build
mode. `$` at the start of a word lists the skills and agents of the folder (`harness_catalog`, or the task's journal on an older
harness) and inserts the one chosen as `$name`; `@` lists its files and folders and inserts
`@path`. The task works in the folder itself, as OpenCode and Codex do, so the project's dev server
and editor see each change at once; with `--placement worktree` it works in an isolated worktree of a
git repository and `/appliquer` brings its changes back. orcli refuses to open outside a terminal.

As soon as the engine and the folder are known, orcli asks the harness to prepare the session
(`harness_prepare`): the task, its worktree, its sandbox and the engine's own program are then ready
when the first message is sent, as Claude Code's CLI is by the time one has typed. A session opens
on the engine last used, with the model and effort last chosen for it and the model's name shown
before the engine lists its models (`last.json`; `--engine`, `--model` and `--effort` win), so that this starts with orcli and not when
the engine is picked again: an engine's own start takes seconds (about seven for Claude Code under
the sandbox on Windows), and a message sent before it is over waits for the rest. Another engine
prepares another task; one never used is removed (on `/new`, on leaving, or by the harness itself
after 15 minutes). A harness without `harness_prepare`, or an engine it does not prepare,
starts with the first message as before.

Options: `--engine`, `--model`, `--mode plan|auto|full`, `--placement worktree|folder`;
`--yolo` (as in Codex, also `--dangerously-bypass-approvals-and-sandbox`) is the `full` mode: the
kernel (the code the model runs) leaves the sandbox and runs with the user's own rights, said in red in
the composer; the usual permission cards are lifted, the harness's own decisions still ask (see
orcharness's `docs/agents/permission-modes.md`); Codex and Claude Code keep their engine sandbox
while `engine.sandbox` is on;
`--harness <path>` (or `ORCLI_HARNESS`) runs a given `orcharness-kerneld` instead of the installed
package; `--data <dir>` uses another data folder.

For writing workers, start a Kernel session with `orcli --workers`. This selects
a Git worktree for a new session and enables delegation in Auto or Full access.
`/workers` lists the child tasks and lets you open a child's conversation or
return to its coordinator. It also exposes pause, resume, and stop for a
declared plan. An interrupted child can be reopened by its exact ID with
`orcli -s <task-id>`. Bash sessions run solo.

Between turns, select another engine with `/engine` and submit your next message. Kernel keeps
the live Python state and can summarize older turns to fit the target model. Bash has a 20 KiB
allowance for the serialized handoff and incoming message. A refused switch leaves the message
in the composer. The new engine starts its own provider conversation for that same task.

The interface speaks English by default; `--lang fr` (or `ORCLI_LANG=fr`) switches it to French, and
`/lang` opens a choice of the two at runtime. Menus name slash commands the same in both languages (`/new`, `/status`); only their
descriptions are translated, and a French name typed whole (`/nouveau`, `/reprendre`…) still runs its command. What the harness says is shown as it wrote it.
`/connect` lists engines and their sign-in state. Choose one to connect or reconnect,
or use `/connect grok` to go straight to Grok. `/login`, `/connexion` and `/signin` also work.
This checks existing logins first and keeps your current engine. With Kernel,
`/engine grok` selects Grok directly and opens its sign-in if needed. Cancel with Esc
to keep the previous engine. If the current conversation's CLI login has expired,
signing in to the same engine lets you continue on its managed account.
For Codex, choose **This computer**
to open a local browser or **Another device** to display a link and a one-time code
(`ctrl+y` copies the code). The daemon advertises the available choices. Older daemons
use their platform default. Claude Code opens its own sign-in page and accepts a pasted
code. Kernel can use an existing Grok CLI subscription with `orcli --engine grok`.
Choose **Another device** to connect a separate Grok account with a one-time
code. A failed renewal asks you to sign in again. API providers use a masked
key field. OpenCode opens a terminal.

`/logout` (`/deconnexion`) lists managed connections while the session is idle.
Check the selected account or key and press Enter to confirm, or Esc to cancel.
Sign out of a borrowed CLI account in the original CLI. Use `/doctor` to check which
login a new session will use.
`/mcp` and `/mcps` open one MCP servers panel, as Grok Build's: the servers the session's engine
gets (Claude's own file for Claude, Codex's for Codex, OpenCode's, the user's and the project's for
every engine), grouped by origin with their counts, each with its status in brackets and its source.
The arrows, the wheel and a click move the selection; Enter, → and ← fold a group or unfold a
server to its error and its tools (in a session, the tools its journal lists). `/` searches by
name and `f` filters by status. `r` refreshes, `i` signs a server in (its page opens in the
browser, the address the browser landed on can be pasted back, Esc cancels the sign-in), Space
connects or disconnects it in a session, `a` adds a server with `orcli mcp add`'s arguments
and `x` removes one of the harness's own file. Before the session's first message the panel probes
each enabled server in the background and shows what it found; there, Space switches a server of
the harness's own file in that file, and turns another file's server off for the sessions of this
run. `orcli mcp list` keeps every source.

### Session workflow

Use Auto for day-to-day work. A session works in the folder it opens on; on Linux, approve the
specific SSH command when the harness shows its card. Use `orcli --placement worktree` for
changes that should live in an isolated Git worktree. Continue with `orcli -c`. If more than one session matches the project, pick it with
`/resume` in the terminal. Use `--yolo` in a disposable container or VM without host credentials.
The aliases `/clear`, `/exit`, `/sessions` and `/models` run `/new`, `/quit`, `/resume` and `/model`,
respectively.
Use `/delete` to remove the open session, or Ctrl+X on a past session in `/resume`. Both ask for
confirmation before removing the conversation and its isolated worktree.

### Pin a project's orchestration package

Set `orchestration.systems` to `true` in the daemon's `flags.json`. The
data directory shown by `orcli status` contains that file. The daemon reads
the setting when it starts.

Put `.orcli/system.json` at the root of the Git worktree. Outside Git, orcli looks in
the current folder.

```json
{
  "id": "team-workflow",
  "digest": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
}
```

Use the ID and full SHA-256 digest returned by Orcharness when you import the
declarative package, for example with
`orcli call harness_system_import '{"path":"/absolute/path/to/package"}'`.
Approve the revision for the project through Orcharness's project trust flow.
orcli sends the two values to Orcharness for new interactive and non-interactive
sessions, including when launched from a subdirectory. A harness without exact
digest support stops before the first turn. Orcharness checks the installed
revision and project trust and reports any refusal.

To select another revision, update the digest and open a fresh session (in the
terminal, use `/new`). Resuming a saved session uses the revision in its journal.
If the file is absent, session creation uses the regular harness defaults.

### Export a session to HTML

`/export --html [path]` writes a standalone HTML file you can open in a browser. The
default filename is the session ID followed by `.html`. Pass `--force` to replace an
existing file. The export includes the conversation and tool titles, which can contain
private text or paths. The file stays local and orcli provides no hosted sharing.

### Defaults and profiles

The optional `config.json` lives in [`~/.orcli`](#layout-on-a-machine). Without it, a session
opens in mode `auto`. Help and
`orcli doctor` display its path.

```json
{
  "engine": "codex",
  "mode": "auto",
  "profiles": {
    "planning": { "mode": "plan", "effort": "high", "lang": "fr" }
  }
}
```

The file and each profile can set `engine`, `model`, `effort`, `mode` and `lang`.
Select a profile with `--profile <name>` or `ORCLI_PROFILE`. A project can set its
defaults in `.orcli/config.json` at the Git worktree root, or in the current folder
outside Git. Settings follow this priority, from highest to lowest.

1. An explicit command-line option.
2. The selected profile in the user file.
3. The local project file.
4. The user file defaults.
5. The saved engine, model or effort.
6. The built-in default.

Use `orcli doctor` (or `orcli doctor --json`) to see the file that supplied each
effective setting. Invalid settings and unknown profiles report the file and key.
A project can restrict its mode to `plan`. Choosing broader access requires a
user setting or an explicit command-line option. Profiles and automatic updates
are configured by the user. Local project defaults apply to local sessions.
`ORCLI_LANG` sets the fallback language when the options and files supply none.
A resumed session keeps its engine and account.

The sidebar gauge and the bottom edge of the prompt show the remaining model
context. For example, `Context 64k / 256k · 75% left` means the last request used
64,000 tokens of a 256,000-token window. The gauge shrinks as the window fills.
Account limits are separate. On a narrow terminal the prompt label shortens
to `Context 75% left`, then `Ctx 75% left`, and disappears if there is no room.

Open `/config` and press Enter on **Composer context** to hide or show the label.
This saves `"composer_context": false` or `true` (the default) in your user
`config.json`. The sidebar gauge stays visible when the sidebar is open.

Omit `status_line` or set it to `[]` for the default display. A nonempty array
selects the items and their order. For example, `"status_line": ["branch", "context", "clock"]`
adds a separate copy of the context reading above the prompt, between the branch and clock.
Available items are `engine`, `model`, `effort`, `mode`, `context`, `cost`,
`branch`, `folder`, `quota` and `clock`.

### Local plugins

Run `orcli plugin add <directory>` with a local directory or checked-out Git repository.
At its root, place `plugin.json` with a `name` field, for example
`{"name":"team"}`. Add prompt commands as `commands/<name>.md` and skills as
`skills/<name>/SKILL.md`. Names use lowercase ASCII letters, digits, hyphens or
underscores. The plugin register lives inside the orcli user directory.

Installed commands appear in `/` as `/team:command` and expand into a draft. Skills
appear in `$` as `team:skill`. Selecting a skill attaches its Markdown to the draft
for you to send. Packaging, installation and updates run no plugin content.

`orcli plugin list` shows installed names. `orcli plugin update <name>` refreshes the
stored copy from the original directory. `orcli plugin remove <name>` removes the
stored copy. Open a new orcli session to pick up registry changes.

A manifest may include an `mcp` map. A declaration is either
`{"type":"local","command":["program","argument"]}` or
`{"type":"remote","url":"https://example.test/mcp"}`. Inspect the specific declaration
with `orcli plugin mcp <plugin> <server>`. To register that server with the local
harness under `<plugin>-<server>`, run
`orcli plugin enable-mcp <plugin> <server> --confirm`. Plugin installation, updates
and removal leave the harness's MCP registry alone.

### Notification commands and session hooks

In the user configuration, `"notify": ["/path/to/notify-json", "--quiet"]` names
a program and optional arguments. orcli starts it directly and writes one JSON
record on standard input. The record carries
`event`, `session`, `folder`, `title` and `message`. Notification events are
`turn_finished`, `turn_failed`, `permission_waiting`, `question_waiting` and
`plan_waiting`. The external command is independent of terminal bells and focus.
The title can include the first line of the prompt.

The user file can also set `"hooks": {"session_start": ["/path/to/program"], "turn_end":
["/path/to/program"]}`. `session_start` observes an opened session. `turn_end`
observes completion, failure or interruption. Hooks receive the same JSON fields
with their own event names. They have no power over turns or permissions. Commands
run from the user configuration directory, with a ten-second limit. orcli discards
their output and reports the first failure for each command in the session.
Project configuration cannot supply executable commands. Tool hooks are managed
by the harness when available.

### Updates

An open session checks orcli and compatible harness releases in the background. Sessions
sharing an installation make at most one automatic check per hour for the same channel,
target and release sources. `status` and `doctor` show the selected channel and the installed
and available versions for the local installation. Available versions come from the local
cache and may be unknown until a check succeeds. Their JSON output includes an `updates`
object. Run `orcli update --check` to check the release metadata immediately without writing
to the installation.

| Command | English | Français |
| --- | --- | --- |
| `orcli update --check` | Check for updates without installing them. | Vérifie les mises à jour sans les installer. |
| `orcli update` | Update a release installation of orcli and its harness. | Met à jour la version publiée d’orcli et son harness. |
| `orcli harness update` | Update only the harness. | Met à jour uniquement le harness. |

Use `orcli --lang fr update --check` for the report in French.

Set the release channel and update policy in your user `config.json` or in a user profile.

```json
{
  "update": "notify",
  "updates": { "channel": "stable" }
}
```

| Channel | Eligible releases |
| --- | --- |
| `stable` (default) | Published releases without a prerelease tag |
| `latest` | Published releases including prereleases |

Choose a channel for a single command with `orcli upgrade harness --channel latest` or
`orcli upgrade --channel latest`. Switching back to `stable` keeps a newer installed
version. To select a specific CLI release, run `orcli upgrade <version>`. This uses a
stable harness by default so that older CLIs can perform their update.

| `update` | What happens |
| --- | --- |
| `notify` (default) | The footer and sidebar announce the update. `/update` (`/upgrade`, `/maj`) installs it. |
| `auto` | The update is installed in the background. Restart orcli to use it. |
| `disable` | Background checks are disabled. |

`ORCLI_DISABLE_AUTOUPDATE=1` also disables background checks. A build from source shows
the available orcli release and the command to rebuild. Run `orcli upgrade` to update its
harness. Release metadata and integrity checks are described in [Preparing the orcli
release packages](docs/release-packages.md).

### When an engine cannot be used

`orcli doctor` reads, in one go, the harness (version, sandbox, RPC protocol) and each engine it
announces: whether it is enabled, its account, the sign-in of its own CLI when the harness sees one,
its program, its provider instances and its models. Each engine ends with a verdict: usable, or the
first check that fails and what to do. What the harness says is shown as received; `--json` gives
every raw answer. `/doctor` (`/diagnostic`) gives the same report from inside a session.

One harness holds a data folder. On Linux and macOS every orcli on it (sessions in several
terminals, `-p`, `status`, `call`, `doctor`) shares one daemon, reached on `<data>/orcharness-kerneld.sock`
and started in the background by the first command that finds none. Closing orcli leaves it
running with its agents; a daemon of another harness package than the active one is replaced at the
next start unless it is at work, and `orcli call server_shutdown` stops it. A `-p` run that
started the daemon and then failed (an unknown engine, a model refused) stops it. On Windows each command
starts its own `--stdio` daemon, so one at a time per data folder. Several sessions at once need harness 0.2.15 or later: an older daemon
sends its updates to the newest session only.

`--debug` (or `ORCLI_DEBUG=1`), on any command, appends every line exchanged with the daemon to
`<orcli folder>/debug.log`, one JSON object per line: its time (`t`, milliseconds), its direction
(`dir`: `out` or `in`), the line itself (`line`) and, for an answer, how long its call took (`ms`).
API keys, sign-in codes and tokens are replaced by `***`; prompts, answers, file contents and account
emails are not, so read the file before sharing it. Past 5 MB it starts again and the previous one is
kept as `debug.log.1`.

The interface follows [DESIGN.md](DESIGN.md); the opening screen shows Bloub ([jeremy-prt/bloub](https://github.com/jeremy-prt/bloub), MIT) from `assets/bloub.bin`, made by `tools/bloub/render.ts`.

## Install

Linux x86_64 and Apple Silicon macOS use the same installer. It downloads prebuilt binaries.

```sh
curl -fsSL https://github.com/makescape/orcli/releases/latest/download/install.sh | bash
```

The [Unix installer](scripts/install-release.sh) links `~/.local/bin/orcli`. To select a version or
installation folder, download `install.sh` and run `bash install.sh --version <tag> --home <dir>`.

On Windows x64, download `install.cmd` and `install.ps1` from the **same**
[orcli release](https://github.com/makescape/orcli/releases/latest) into one folder.
Open PowerShell in that folder and run the launcher.

```powershell
.\install.cmd
```

The [Windows installer](scripts/install-release.ps1) adds the installation's `bin` folder
to your user PATH. Use `-NoPath` to keep PATH unchanged, `-Version <tag>` to select an orcli
release or `-OrcliHome <folder>` to change the destination.

Both installers check the orcli archive against `SHA256SUMS`. The new CLI selects the newest
compatible [Orcharness release](https://github.com/makescape/orcharness/releases) that includes
your platform and RPC protocol. It checks the archive and each file in `harness.json` before
switching the installed pair. Versions can differ across platforms. Run `orcli --version`
and `orcli status` to check the pair, then `orcli doctor` to check engine access.

## Current limits

- Packages are checked with SHA-256. A retained harness package can be selected manually in `harness/current`.
- Direct file attachments are limited to images. Use `-i` in print mode or paste an image in a session.
- A data compatibility floor that refuses a harness older than the data.

## Install from local checkouts

Windows:

```
.\scripts\install.cmd
```

Builds orcli and `orcharness-kerneld` (from `..\orcharness`, or `-Harness <dir>`) in release, installs
them under `%LOCALAPPDATA%\orcli` as the layout above describes, and adds `bin\` to the user's
PATH: `orcli` then opens the app from any terminal. `-DebugBuild` compiles faster, `-SkipHarness`
only replaces orcli, `-NoPath` leaves PATH alone. The new harness is staged and checked by the new
orcli (`check-package`) before anything installed changes: a pair of different RPC protocols is refused and
the previous pair stays, as it does when the new orcli cannot be written. Once the new pair is in place, the older packages under `harness\` are deleted:
only the latest stays. `-SkipHarness` keeps the installed harness, so it is refused when that harness speaks
another protocol: across a protocol change (to 4), install both.

Linux and macOS:

```
scripts/install.sh
```

The same, under the `<home>` of the layout above, and `~/.local/bin/orcli` linked to the app (the
script says what to add to the shell's profile when that folder is not in PATH). `--harness <dir>`,
`--home <dir>`, `--debug`, `--skip-harness` and `--no-link` match the Windows options, the protocol check and
the refusal of `--skip-harness` across a protocol change included. The Claude
engine's bridge (`kernel/claude-sdk/dist` of orcharness, built with Bun) is installed when it was built
for this system.

On Linux, `scripts/install.sh --bash` also builds a standalone Bash binary. Use the explicit path
printed by the installer to run that build when an official package is installed alongside it.

```
scripts/uninstall.sh [--home <dir>] [--purge]
```

Removes the app, the harness packages and the `~/.local/bin/orcli` link (only when it still points at this
installation). The data (`data/`, `history.jsonl`, `last.json`) stays for a later install; `--purge` deletes the
whole `<home>`. Linux and macOS only: on Windows, delete `%LOCALAPPDATA%\orcli` and its `bin\` from the
user's PATH by hand. The local installation scripts and the Unix uninstaller use English
by default. Set `ORCLI_LANG=fr` to read their messages and help in French.

Pasting into the input: a path or `file://` URL of an image (png, jpg, gif, webp) becomes
`[Image #N]` and the image is sent with the message, in its `images` (at most 10, 3.75 MB each; the harness
checks the rest; Codex, Claude Code and an ACP agent that announces image prompts take them, OpenCode
2.2.6 among them; a message the harness refuses comes back to the input with its images); any other
file reference is written as a plain path. A placeholder is one block: Backspace removes it whole, and a click selects it so that
Backspace or typed text replaces it. As in OpenCode, dragging selects text in the input or the
conversation and copies it to the clipboard; the wheel scrolls the conversation. Hold shift for the
terminal's own selection.

## Development

```
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo clippy --target x86_64-unknown-linux-gnu --all-targets -- -D warnings
cargo clippy --target aarch64-apple-darwin --all-targets -- -D warnings
```

Run these checks locally before merging. The last two check Linux and Apple Silicon targets
without running their binaries. The project keeps this validation local by decision of
2026-12-11. The separate [native packaging workflow](.github/workflows/native-release.yml)
covers selected draft pull requests and manual release checks. It does not run this suite
on every pull request. See [native release checks](docs/native-release-ci.md).

`src/tui` holds the interface: `app` (state and what changes it), `view` (the screen), `transcript`,
`editor`, `dialog`. The screen is tested on ratatui's `TestBackend`; nine ignored tests go through a real
daemon (eight in `src/tui/mod.rs` run real turns, one in `src/daemon.rs` shares a daemon between two
commands; see their comments). Run them after a change to how orcli talks to the harness.

The dependency on `orcharness-rpc` is fetched from the public Orcharness repository with the machine's git
(`.cargo/config.toml`).

## License

Apache-2.0 (`LICENSE`), as the orcharness-kernel harness.
