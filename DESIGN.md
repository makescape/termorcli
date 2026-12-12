# orcli design

orcli is a full-screen terminal interface (ratatui). It takes Grok CLI's look (xAI's `grok`
1.0.104, measured on screen in `grok-rea/RAPPORT.md`): a canvas of its own painted under everything,
neutral greys, the hues of Tokyo Night for what carries a meaning, and a grey selection. It keeps
its own icon, its sidebar and its two languages. This file is the reference for the interface;
`src/tui/theme.rs`, `src/tui/view.rs` and `assets/` implement it.

## Principles

- **A painted canvas.** orcli paints its own background (`CANVAS`) under the whole screen, in
  the dark palette as in the light one, as Grok does: no cell shows the terminal's own background.
  Raised things are lighter greys over it (`SURFACE`, `PANEL`); there is no accent colour.
- **Grey for structure, colour for meaning.** Text is one of five greys (`STRONG`, `TEXT`,
  `MUTED`, `HINT`, `FAINT`). The few hues say something: the engine's own colour, green for done,
  red for risk, yellow for a warning, blue for what is named, the mode's colour.
- **A neutral selection.** The selected row of a list and the chosen answer of a card are bold
  `STRONG` text on `SELECTED_BG`, a lighter grey: never a coloured background. (The open tab of
  `/status` is only bold, as Grok's: see *Session status*.)
- **Red means risk or failure, nothing else.** An error, a refused folder, a failed tool, and the
  `⏵⏵ bypass permissions on` line of `--yolo`.
- **Bash sessions identify Bubblewrap.** The composer and sidebar show the current mode with the
  sandbox. The picker offers Plan, Auto and YOLO. Plan reads the project, Auto can ask to open an
  HTTPS connection, and YOLO runs with the default sandbox limits and no cards.
- **Nothing moves without a reason.** The screen is redrawn when something changes. Time alone redraws
  it only while a turn runs (spinner, seconds) or while a footer message waits, at 250 ms, and while
  text received is still being revealed, at about 60 frames a second; an idle screen is never redrawn.
  Each frame is one synchronized update (mode 2026). The cursor is a steady bar: a blinking one
  restarts its blink at each frame and flickers.
- **A background is never set without its foreground**, so either palette stays readable.
- **Both languages fit.** Every label exists in English (default) and French; layouts leave room for
  the longer of the two and truncate with `…` rather than wrap a label.
- **Prose follows the layout**: answers and plans wrap at the width of the conversation, with
  room for its margins and the sidebar when it is open (see *Reading column*).
- **Same on Windows, Linux and macOS.** Only Unicode that the default fonts of the three systems draw:
  box drawing (rounded corners `╭╮╰╯`, the heavy `┃` and the dashed `┆` too), block elements
  (`▌ ▀ ▄ ━`), braille for the spinner, `◆ ◇ ◈ ✓ ✗ ■ ● ○ · • › ❯ ▸ ▾ ⏵ ❚ ⏎ ⇧ ⇥ ⇣`. The steps no
  longer carry an icon of their kind: Grok's `◆` replaced them. Grok's own glyphs are in that list: `❯` is a dingbat as `✓ ✗` are, `◈`
  and `●` geometric shapes as `◆ ○` are, `⇣` an arrow as `⇧ ⇥` are; none has an emoji
  presentation. Not `⏸`: Windows Terminal draws it as a two-cell emoji over the space after it; no
  character of emoji presentation.

## Colours

Two palettes, GrokNight (dark) and GrokDay (light). The dark values are measured on Grok's screen;
the light ones are measured where GrokDay showed them (canvas, `STRONG`, `TEXT`, `MUTED`, `HINT`,
`FAINT`, `BORDER`, `BORDER_DIM`, `YELLOW`, `LINK`) and inferred from them elsewhere (marked `*`).

| Token         | Dark      | Light       | Use |
|---------------|-----------|-------------|-----|
| `CANVAS`      | `#141414` | `#EEEEEE`   | the painted background of the whole screen |
| `SCROLL`      | `#111111` | `#E6E6E6`*  | the gutter of the conversation's scroll bar |
| `SCROLL_THUMB`| `#191919` | `#DADADA`*  | the thumb of the conversation's scroll bar |
| `SURFACE`     | `#242424` | `#E2E2E2`*  | raised: a user's message, menus, cards (permission, question), dialogs, the lists against the composer |
| `SELECTED_BG` | `#363636` | `#D4D4D4`*  | the selected row, the chosen radio `(●)`, with bold `STRONG` text |
| `PANEL`       | `#1C1C1C` | `#E8E8E8`*  | code blocks, a step's code and a command's output (in `STRONG`), the track of a menu's scroll bar |
| `STRONG`      | `#E1E1E1` | `#262626`   | titles of cards and dialogs, values, a user's message, the text typed in the composer, a step's name, a command's output, key labels in menus |
| `TEXT`        | `#C8C8C8` | `#444444`   | body text of answers, paths, the spinner, the key of a hint, the open tab of `/status` |
| `MUTED`       | `#787878` | `#626262`   | labels, secondary text, a turn's model and effort, reasoning |
| `HINT`        | `#6C6C6C` | `#767676`   | descriptions, timestamps, the action words of hints and (dimmed) the `│` between two, `… +N lines`, a turn's footer, the reasoning's row, a list's bullet, a step done that shows nothing more, a menu's argument hint, `[↓]` `[stop]` |
| `FAINT`       | `#585858` | `#A5A5A5`   | placeholders, branch and folder lines, separators `·`, `$`, a block's footer `◇ python`, the frame of a modal and its rules (as measured on Grok's), the thumb of a menu's scroll bar |
| `BORDER`      | `#505058` | `#A5A5AF`   | the composer's border (and the menus and find box against it) |
| `BORDER_IDLE` | `#323237` | `#C9C9CF`*  | the composer's border while the focus is elsewhere or the reader is open |
| `BORDER_DIM`  | `#333333` | `#CDCDCD`   | the opening card, the sidebar's edge |
| `FOCUS`       | `#3C3C41` | `#BDBDC5`*  | the frame of a focused block |
| `INLINE_CODE` | `#3A95AB` | `#186E82`*  | `inline code` in prose, bold, without its backticks |
| `HEADING`     | `#7AA2F7` | `#34548A`*  | a heading of an answer, bold (the token `BLUE`) |
| `LINK`        | `#7AA6DA` | `#2F64D2`   | a link's label and the host of an address, underlined as Grok's; a link of the sign-in box |
| `YELLOW`      | `#E0AF68` | `#A27612`   | Grok's warn colour: warnings, announcements, a session waiting for an answer, a context over 70 %, `new activity` |
| `RED`         | `#F7768E` | `#8C4351`*  | errors, failed steps and turns, deleted files, `--yolo`, a context over 90 % |
| `GREEN`       | `#9ECE6A` | `#385F0D`*  | a step that succeeded, an added file, Codex, a session ready, an isolated worktree |
| `BLUE`        | `#7AA2F7` | `#34548A`*  | what is named: model and effort in the sidebar, `[Image #N]` and `$name`, gauges, Grok |
| `VIOLET`      | `#BB9AF7` | `#5A3E8E`*  | OpenCode; a step running, its `◆` and the bar of its live block (Grok's live colour) |
| `ORANGE`      | `#FF9E64` | `#965027`*  | Claude, any other engine, a changed file |
| `CYAN`        | `#7DCFFF` | `#0F4B6E`*  | a running session in the sidebar |
| `SELECTION`   | `#33467C` | `#B9C6E6`*  | text selected with the mouse, the other matches of a search |
| `DIFF_ADDED`  | `#063806` | `#D5EDD0`*  | background of an added line |
| `DIFF_REMOVED`| `#3F0E15`*| `#F5D6DB`*  | background of a removed line |

The dark hues are Tokyo Night's (enkia, MIT), as Grok's; the light ones are taken after Tokyo Night
Light's.

User themes are JSON files in `~/.orcli/themes`. The filename, without `.json`, is
the theme name. A file can override any token in the table or the mode colours
`PLAN`, `AUTO_REVIEW`, `PLAN_BORDER` and `BYPASS_BORDER`. Each override is an
RGB value such as `"#34548A"` or a terminal palette index from 0 to 255. An
optional `base` chooses `dark`, `light` or `auto`. Missing tokens use that base
palette, or the terminal's detected palette when the base is absent.
`HEADING` shares `BLUE` until overridden separately. Code syntax retains its
own highlight palette. `/theme` lists and saves the selected theme.

**Mode colours**: each mode has a colour for its word on the composer's border, as Grok
writes its mode there: plan `PLAN` `#C4A96F`, auto `AUTO_REVIEW` `#617FBE` (Grok's auto-review),
yolo `RED`. Plan and yolo also tint the whole border in a darker one, as Grok tints it for plan:
`PLAN_BORDER` `#726444`, `BYPASS_BORDER` `#8F4552`* (darkened as plan's is); auto keeps `BORDER`,
as Grok's auto-review does (measured `#505058`). Light: `#80621E`*, `#C4B692`*; `#3D5A9A`*;
`#D99AA6`*.

**Engine colours** (`theme::Family`, read from the engine's id or name): Codex (or OpenAI) `GREEN`,
Claude `ORANGE`, Grok, xAI and OpenRouter `BLUE`, OpenCode `VIOLET`, any other `ORANGE`. The
engine's colour is its name in the sidebar, the mark and the model of its turns'
header, and the spinner of its reasoning.

**The engine's name**, outside the engine lists, is its provider as the harness names it
(`providerName`: `Claude`, `ChatGPT`, `OpenRouter`), never the program behind it (`Claude Code`,
`Codex`), which would read as another application than orcli; an engine without one keeps its
name. The engine lists and the sign-in name the program, its provider in the hint.

**Code highlighting** is orcli's own syntect theme of the Tokyo Night palette (enkia, MIT),
as Grok highlights code: keywords `#BB9AF7`, functions `#7AA2F7`, strings `#9ECE6A`, numbers and
constants `#FF9E64`, operators and punctuation `#89DDFF`, brackets `#9ABDF5`, types and built-ins
`#0DB9D7`, imports `#7DCFFF`, parameters `#E0AF68`, comments `#565F89`, plain text `#B2B2B2`; a
comparison (`==`) is a keyword, and what changes the flow (`return`, `raise`, `break`) is an italic
keyword, as Grok's. The light palette uses the same roles in Tokyo Night Light's hues. No file is
taken from Grok.

**Glyph language**, as Grok's: `❯` the prompt and the marker of a selected row (`!` in its
place in shell mode), `◆` a step or the thinking, `◈` grouped steps, `◇` the footer of a block, `┃` the left bar of a live or failed block
and of a card, `│` then `┆` the first and next lines of a command in an approval, `(●)` `(○)`
radios, `[✗]` close, `▾` `›` open and closed (Grok's open mark is `⌄`, which is not in the glyphs
of *Principles*: `▾` is the nearest allowed), `⇣` tokens received, `[stop]` `[↓]` buttons,
`┌ ┐ └ ┘` and `│` the frame of the item the keyboard focuses in the conversation (box drawing,
drawn by the three systems' default fonts).

**Key hints** read `Key:action  │  Key:action`: the key bold `TEXT`, `:action` `HINT` and the `│`
between two hints `HINT` dimmed, as Grok's. A key is written as Grok writes it, each word of a chord with a capital and a
single character as it is (`Ctrl+c`, `Shift+Tab`, `Esc`, French `Maj+Entrée`, `Échap`), from the
effective key map; a hint whose action has no key is left out, and the hints that do not fit go
from the last, never cut. So do the keys of what takes the composer's place (a card or a
question). A modal says its own keys centred on its last row as Grok's do, `↑/↓ nav  |  Enter
select  |  Esc close`: the key bold `TEXT` and written as in a hint (a choice of keys key by key,
`e/Space/→`), what it does `HINT`, the `|` `FAINT`; the footer under it stays empty. What does not
fit is left out from the end.

Set `"theme": "dark"`, `"light"` or `"auto"` (default), or choose in `/theme`. Automatic mode uses
the terminal's answer to an OSC 11 background query, falling back to dark.

**Message times**: a user's message and an answer show the local time they were written at the
right of their first row in `HINT`, as Grok's: `12:26 PM` in English, `12:26` in French. The time
is the journal's (`tsMs` of the entry), so a message shows it once the journal has it, and a past
session shows each one; a message the journal has not given a time to shows none, never a guess.
Set `"timestamps": false` in `config.json` (or a profile) to show none; `/status` Config lists it.

## Layout

- **Frame**, as Grok's: a blank row at the top, the first row, a blank row, then what the screen
  shows; under the composer a blank row, the footer and a blank row. Each band (the first row, the
  conversation, the status line, the composer, the footer) keeps two columns of margin on each side
  of the screen. A terminal under 16 rows gives up the four blank rows. The docked sidebar takes
  the whole height at the right; the footer is the conversation's column's.
- **Opening screen**: three bands. On the first row (*First row*), as Grok's opening screen draws
  it, the branch in `STRONG` dimmed and the folder in `FAINT`, then where the task will work
  (` · isolated worktree`) in `FAINT`. A folder the harness refuses (too big without git, one the
  sandbox must not grant, a task's own worktree…), at `harness_folder_kind` or at the first
  `harness_start` (a repository moved or removed since included), never stops orcli: the
  session works without a project, in a folder of its own the harness gives it
  (`harness_session_folder`, `sessions/<task>` in its data), and the row
  says only ` · no project` (` · sans projet`) in `FAINT` after the folder, as a session's first
  row, as Codex and OpenCode say nothing of it there. The harness's reason, as received and
  whole, is in `/status` (Status tab, `Why`, `Pourquoi`, under the placement). A message sent
  then goes there with no other step; one the
  harness refused at its start goes there by itself, unless Esc stops it first. A refusal is
  an answer that names the folder; any other error (a timeout, a lost connection) and a folder
  the harness cannot give either are said in red in the row's place, as before. The folder of
  its own is asked for only when a task is prepared or started there, and one made but never
  started in is deleted when orcli leaves it (another session resumed, orcli quit).
  Quitting gives the harness two seconds for that, after the terminal is given back: a folder
  a daemon that does not answer keeps stays in its data, swept by nothing. The
  input at the bottom, on the footer; the row above it is kept for a toast. Between them, centred
  in height, a card as Grok's (as wide as the screen less three columns on each side, a rounded
  `BORDER_DIM` border, a row and two columns of margin): Bloub (24 × 12 cells) on its left, then
  `▌orcli` bold `STRONG` with its version in `HINT`, its tagline in `MUTED`, and the keys that
  start something, one a row, the action bold `STRONG` and its key bold `TEXT` against the right
  edge (send, new line, `/` commands, `/resume`, quit). Bloub is left out when the card is too low
  or too narrow for it, the card when there is no room for its text. A menu of the message (`/`,
  `$`, `@`) open against the input takes the card away, as Grok's goes once `/`
  is typed; closed, the card is back.
- **First row**, as Grok's, in a session: the Git branch in `FAINT` (the short commit when detached, nothing
  outside a repository; read from `HEAD`, a worktree's `.git` file followed, at most every two
  seconds), then the folder shortened in `TEXT`: the home folder as `~`, every folder but the
  last two by its first letter (`~/D/l/sandbox/orcharness`), then ` · no project` (` · sans
  projet`) in `FAINT` for a session working in a folder of its own. In a session, the right side
  holds `[Sidebar]` (`[Panneau]`) in `HINT`, a click away from toggling the sidebar as `ctrl+b` does. It
  goes first when the row cannot keep 24 columns of the folder, then the folder is cut.
- **Session**: the first row, the conversation on the left, read as a chat, a status line, a row
  for what is new below or a toast, then the composer or a permission card in its place. From 110
  columns, a 40-column sidebar on the canvas, the screen's whole height, behind a `BORDER_DIM`
  edge, its title on the first row's: the session's title in
  bold `STRONG`, the session (folder, engine, model, effort, mode, place, state), its context,
  the files it changed, and the harness build at the bottom in `FAINT`. The placement shows
  a worktree's detached state, starting commit and source branch when the journal has them.
  Clicking the abbreviated worktree path copies the full path. Above the build, as OpenCode's
  update notice, the update the background check found (`update: orcli 0.2.0 · harness 0.3.1 ·
  /update`) in `YELLOW`, `updating …` in `CYAN` while it installs, then `… · restart orcli to use
  it` in `GREEN`; the footer says a new finding once (`update available: … (/update)`), and a failed
  install there (`update failed: …`), which drops the notice. Without the sidebar the notice stays:
  under the actions of the home card, and on the status line of a session under 110 columns. Its headings are bold `TEXT`,
  its labels `HINT`; its values are `STRONG` or carry their meaning in colour: the engine in its
  colour, model and effort `BLUE`, mode `plan` `PLAN`, `auto` `AUTO_REVIEW` and bypass `RED`,
  place isolated worktree `GREEN` (`no project`, `sans projet`, for a folder of its own), state ready `GREEN`, running `CYAN`, waiting for an answer
  `YELLOW`, stopped `RED`. A changed file's letter is `GREEN` when added, `RED` when deleted,
  `ORANGE` otherwise, its path `TEXT`, its `+4` `GREEN` and `−1` `RED`. Under the context, once the engine reported a rate
  limit, a `Quotas` group: the notice in words (`seven_day: allowed_warning` is `Weekly limit almost
  used up`, `rejected` is `used up`; a text that does not parse is shown as received), `YELLOW`,
  `RED` once refused, then the account's quota windows, read once per notice shown,
  from a session's history too (`harness_account`), as the *Usage* tab of /status draws them, the noticed window named by the
  notice in its colour. It never goes in the conversation. Without the sidebar (under 110
  columns), the status line says the notice in words in the same colour while no turn runs. A change of mode the harness reports (`permission mode: full, kernel restarted`)
  is said in orcli's words as an information row in `MUTED`: `mode yolo`, `full` being `yolo`
  on screen; with `--debug` it also says why the kernel restarted (`mode yolo : le noyau Python a
  redémarré hors sandbox, ses variables sont perdues`). The harness's notice of a missed prompt
  cache (`cache.miss`) is said in the language of the interface:
  `Prompt cache missed: 12,616 tokens sent again without the cache (the start of the context
  changed)`. The cache warning when changing model (`cache.model_change`) and the notice of an
  unconfirmed follow-up (`turn.steer_unconfirmed`) appear once each in the conversation with the
  harness's words. Three more are information rows in `MUTED`, in orcli's words, the raw text kept
  when it does not parse: a change of engine (`task.engine_changed`, `claude:cli>codex:default`)
  is `engine changed: Claude → ChatGPT`, by the engines' provider names; a reopened task
  (`task.reopened`) is `session resumed: new Python kernel, the engine starts from a summary of
  the earlier turns`; the skills loaded (`skills.loaded`, its list and one `warning:` row per skill
  left out) are one row, `skills: 34 loaded · left out: audit (lien hors des dossiers de skills de
  l'utilisateur, non suivi)`, each skill left out by its folder's name with the harness's reason,
  one left out for a homonym that is loaded not said. A failed turn's notice (`turn.failed`) is
  an error, `✗` in `RED` with the harness's text as received, and the `status` error that ends
  the turn adds nothing when the turn already shows that text: one line per failure. Any other notice of the harness is a `! `
  row in `YELLOW`. Under the
  context, once the engine keeps a task list (Claude Code's `TodoWrite` or the harness's Codex checklist),
  `Tasks  1/3` then the last list the engine took (a refused one changes nothing, an empty one
  empties it), each task as in the conversation.
- **Sidebar visibility**: `ctrl+b`, `/sidebar`, `/panneau` or a click on `[Sidebar]` in the first
  row toggles the docked sidebar and keeps that choice for the next launch. Below 110 columns the
  same actions open or close a right-hand panel over the conversation, on `SURFACE` since it lies
  over it, with `Esc:close` in the footer. Esc dismisses it without changing the saved choice or
  the draft.
- **Sidebar context**. The heading `Context` has `95% left` aligned right. The gauge below
  fills with the percentage **remaining**. Both are green below 70% used, yellow from
  70% used and red from 90% used. Follow with `12,547 / 258k tokens used`, `$0.12 spent`
  and `Tools Used  4`. In French, show `Contexte`, `95 % restants`,
  `12 547 / 258 k jetons utilisés`, `0,12 $ dépensés` and `Outils utilisés  4`.
  When only the token count is known, show `7,038 tokens · limit unknown` or
  `7 038 jetons · limite inconnue`. With no reading, show `…`. Leave the gauge and
  percentage out until both counts are available. Use the latest request for this engine and
  model. Never divide cumulative spend by a model limit. Prefer a measured session window.
  Prefix the percentage with `≈` in the sidebar and composer when the limit comes from the
  exact model's catalog. Grok, OpenRouter and compatible endpoints can supply this limit.
  On resume, match an older request by the reported model and engine. Never borrow the largest
  window in the list or a previous engine's window. Keep the task's cost (`budget.usage`
  `usd`) and its `tool.requested` count independent of the last request.
- **Footer**, as Grok's: one row of key hints (`Key:action  │  …`, *Colours*) for the state the
  screen is in, the messages in line counted first (`2 queued`):
  - nothing typed: `Shift+Tab:mode  │  Ctrl+p:commands  │  Ctrl+o:tools  │  Ctrl+c:quit`, then
    `Tab:conversation` once there is a conversation to focus (last, so it goes first when the
    row is short);
  - the focus on the conversation, as Grok's scrollback: `Space:prompt  │  Enter:open  │
    Ctrl+l:quote  │  ↑↓:move  │  Ctrl+o:tools` (French `Espace:saisie  │  Entrée:ouvrir  │
    Ctrl+l:citer  │  ↑↓:déplacer  │  Ctrl+o:outils`);
  - the reader, as Grok's: `Esc:close  │  Enter:quote  │  /:search  │  w:no wrap  │  r:raw  │
    ↑↓:scroll` (`w:wrap` once wrapping is off, `r:rendered` once raw); while its search is
    typed, `Enter:next match  │  Esc:end search`;
  - a draft: `Enter:send  │  Shift+Enter:new line  │  Ctrl+g:editor  │  Ctrl+p:commands`;
  - a turn running: `Esc:interrupt`, with a draft `Enter:steer turn` (or `queue`) and
    `Ctrl+Enter:interrupt and send`, then `Ctrl+o:tools`;
  - a menu of the message: `↑↓:move  │  Tab:complete  │  Enter:choose  │  Esc:close`; the sign-in:
    `Esc:close`; a modal that says its own keys on its last row (the palette and its lists, help,
    `/status`, the reports, confirmations…): nothing, as Grok's footer under a modal;
  - a permission card, a question or a plan to decide: the keys of what takes the composer's
    place, as Grok's footer says its approval's (`1–4:answer  │  Tab:next option  │  Esc:deny`;
    see *Permission card*, *Question*, *Plan ready*); the card itself no longer has a row of
    keys; find: `Enter:next match  │  Esc:close`; the shell: `Enter:run  │  Esc:leave shell`.
  A message wins over the hints, in `STRONG`, for 5 s: what went wrong, what is under way
  (`reading file lines…`); a confirmation is a toast instead. The address of a link under the
  mouse wins over all. The folder is on the first row. The mode and context are on the
  composer's border.
- **Toasts**, as Grok's: a confirmation (`copied`, the effort `ctrl+t` chose, plan or build mode,
  the language, a session renamed, exported, archived or restored) is `✓ text` in bold `TEXT`,
  right-aligned on the row above the composer, for as long as a footer message stays.
- **Alerts**: while the terminal is unfocused, a finished or failed turn or a new answer request
  rings the bell and sends a desktop notification with the session title. Focus reporting is
  requested from the terminal. Until it reports focus, only a turn of at least five seconds can
  alert. A plan choice takes the place of the completion alert. Set `"alerts": "off"` to silence
  alerts, or `"alerts": "bell"` for only the bell (default: `"desktop"`).
- **Terminal title**: `orcli` at the opening screen and `orcli · <title>` in a session,
  prefixed with `!` when a card, question or plan choice waits. The terminal's previous title is
  restored on exit where its title stack is supported. Set `"terminal_title": false` to leave it alone.
- **Quitting**, as in Codex: `ctrl+c` stops the turn, else closes what is open, else clears the
  input; with nothing left the footer says only `Ctrl+c:press again to quit` (`Ctrl+c:appuie
  encore pour quitter`), as Grok's, and a second one while it stays quits. Any other key forgets
  the first, and the footer its hint. `ctrl+d` on an empty input quits
  at once. `/quit` asks for confirmation. Once closed on a session, the terminal keeps `▌orcli`
  (the bar `STRONG`), then labels dim and values bold: `Session <title>`, `Continue orcli -s
  <id>`, the context's tokens and what was spent. Nothing when no message was sent.
- **Resume** (`orcli resume`): a screen of its own at startup. `/resume` opens the same controls
  in a modal over the current session, including while loading. Title, the filters (this folder
  or all, by last message or by creation), the search line, the sessions, a separator, the keys as hint
  bars (`Enter:resume  │  Ctrl+e:preview  │  …`, then the archive keys on a second row) and `n / N`. Each session is one row as Grok's: `❯ title  ·  how long ago` (the marker on the
  selected one, the title `TEXT`, the time `HINT`), its folder at the right edge when all are
  shown; the selected one in the selected style. Under it, once a preview read it, the first
  sentence of its last answer in `HINT` (a sentence ends at `.`, `!` or `?` and a space): the
  picker reads only the sessions' creation and prompts, so a session not previewed has no such
  line, never a guess. Moving to the end or searching with
  no matches reads older journal pages while keeping the selection. A session id can be opened
  directly, regardless of its position in that list. `ctrl+e` toggles the selected session's
  latest exchanges below its row. Enter always resumes the selected session. On a harness with
  session metadata, `ctrl+t` switches between active and archived sessions. `ctrl+a` archives the
  selected active session or restores the selected archived session. Its conversation stays stored.
  `Ctrl+f` toggles the fork tree. A fork appears indented below its source with its starting
  turn when known. A fork whose source is outside the visible sessions appears on its own.
  `ctrl+x` (the key that stops a sub-agent in `/agents`, after a confirmation too) deletes the
  selected session, on the archive keys' row (`Ctrl+x:delete`, `Ctrl+x:supprimer`): a confirmation
  first, `Delete this session?` naming it and saying that its conversation, its worktree and its
  uncommitted changes are deleted for good (`Supprimer cette session ?`). Enter calls
  `harness_delete` and the list loses the row at once, so it can be neither resumed nor deleted
  again meanwhile; it comes back if the harness refuses. Esc keeps it. Use `/delete` (`/supprimer`)
  to delete the open session. It asks for the same confirmation, refuses while a turn is running,
  and returns to a new session when the harness confirms deletion. For a session in the project
  folder, the confirmation says that its conversation will be deleted and the folder remains.
- **Session title** (`ctrl+r` in the resume picker, or `/rename <title>`, `/renommer <titre>`):
  a nonempty title replaces the first prompt line in the picker, sidebar and exit summary.
  The rename box starts with the supplied title or the existing title. Enter saves and Esc cancels. The harness
  stores titles and sends updates to the picker and session. With an older harness, orcli
  stores titles by task id in its own folder.
- **Fork** (`/fork`, `/bifurquer`): a list with `Latest checkpoint` first and earlier turn
  checkpoints newest first, with the start of each prompt. Enter opens a new session there.
  An earlier checkpoint puts its turn's prompt in the composer for editing. A running or
  stopping turn prevents a fork, and the footer gives the reason.
- **Turn undo and redo** (`/undo`, `/annuler`; `/redo`, `/retablir`): before the first
  undo of the session, a box warns that the task's files go back to their state before the
  turn and the kernel restarts. Enter confirms and Esc cancels. Undo and redo wait for
  any slash-menu prompt listing already in progress for that task. Undo reloads the conversation
  and task changes, puts the returned prompt in the composer, and adds a muted row
  `1 turn undone · /redo to restore it`, with the paths reported changed back when known.
  Redo restores the conversation and files and clears an untouched restored prompt.
  The harness gives the reason if a turn is running or a new message has consumed redo.
  An older harness reports that it cannot edit turns.
- **Dialogs**. Completions stay against the composer while typing. The permission mode
  control on the toolbar keeps its quick list above the input. Enter on a slash
  command opens its modal. An engine already chosen inline or specified by name skips
  the engine list. A picker, report or existing confirmation opens directly.
  Commands taking text open an editable field with any arguments already typed. An action
  such as `/new`, `/plan` or `/quit` waits for confirmation. An unavailable command explains
  why in a dismissible dialog. Esc cancels without running the action. Keyboard shortcuts
  outside a slash command keep their direct actions.
  - *Modals*: the palette, the lists it opens, settings, help,
    `/status`, diagnosis, the MCP servers, the reports of `/ps` `/rules`, the task changes, sign-in, a
    sub-agent, confirmations, rename, a denial note, full details, the reader, which says its keys
    in the footer and has a frame of its own as Grok's does (see *Reader*). A square frame centred on the
    screen, up to its own width (84 columns for a list, 100 for a report, 140 for the task
    changes), on the canvas: `┌─ Title ─────── [✗] ─┐`, the title bold `STRONG`, the frame and `[✗]`
    in `FAINT` as Grok's (measured `#585858`). A click on `[✗]` closes it as its cancel key does
    (back to the palette for a list it opened). A list has a blank row, `search:` in `HINT` and
    what is typed, a rule across the frame, then its rows `◆ Label          hint`, the `◆` `FAINT`,
    the label `STRONG`, the hint `HINT` four columns from the frame; `search:` three columns from
    the frame and `◆` two, as Grok's; the selected row in the selected style to both edges. The palette, while nothing is typed, groups its rows in sections, each a
    `Session ─────` header in bold `HINT` after a blank row: Session, Model & mode, Skills &
    agents, Tools, then Custom commands. Its keys are centred on its last row. A list shows as
    many rows as the screen leaves (at most 22) and scrolls to keep the selected one in view,
    with its section's header when there is room. Short windows spare the blank rows around
    search. A long filter shows its end and the cursor. In narrow settings dialogs the
    current value takes priority over the description of what selecting it does.
  A list opened from the palette says `esc back`: `esc`, `←`
  or Backspace on an empty filter return to the palette, on the row it was opened from, and a
  model's effort list returns there too. Opened by its own command or a click, a list closes.
  A left click outside a menu or modal invokes the same cancel action as Esc, including for
  sign-in. The full-screen resume list has no outside area.
  The engine list holds every engine the harness announces, its hint the provider then its state
  (`signed in`, `not signed in`, `off`): an engine that is off stays listed but is not chosen, and
  the footer says why. `/model` opens a searchable modal for every engine. The model modal shows
  loading and harness errors inside the frame, and its bottom row shows the favorite shortcut.
  Its reset choice is a single `Default (Opus 5.5)` row with the catalog's default model name
  when known, or `Default` when the catalog does not name it.
  Another engine may be chosen between turns. On daemons advertising `engineSwitchProtocol`, the
  next message names the target engine and its own instance in `harness_send` while the task stays
  open. The daemon prepares the context and reports `task.engine_changed`. A refusal returns the
  prompt to the composer and restores the previous engine selection. An older daemon or a Kernel
  session with writing workers uses `harness_close` and `harness_resume` instead, waiting for the
  close before sending the new message. A closed session resumes directly on the selected engine.
  The mode list names the kernel's sandbox and what asks: sensitive calls in auto,
  code without approval in read-only plan, and approval for secrets in yolo. The choices after a
  plan use the same build-mode hints.
- **Help** (`/help`, `/aide`), as Grok's keyboard shortcuts: a modal titled `Keyboard shortcuts`
  built from the keymap's single table (the keys in effect, configured ones included). `  / to
  search` then a rule, then the groups, each `› Input (26)` closed and `▾ Input` open, its rows
  `◆ What it does` with its keys against the right edge in `HINT`, written as a hint writes them
  and joined by ` / ` (`Shift+Enter / Alt+Enter / Ctrl+j`), as Grok's: Essentials (open at
  first), Input, Conversation, Lists cards and viewers, and Commands when a command has a key. An
  action this harness does not offer is left out. `↑` `↓` move, `→`, `e` or `space` open the
  group selected, `←` closes the group of the row selected, enter opens or closes a group. `/`
  searches every key, what it does and its id in the configuration (`(undo)`, no longer shown):
  the groups that match open on their matches; enter keeps
  the search, Backspace on an empty one ends it, esc clears it, and esc again closes the help.
  It scrolls to keep the selected row in view. It no longer closes on any key: its keys row
  says `↑/↓ nav  |  e/Space/→ expand  |  ← collapse  |  / search  |  Esc close`.
- **Sign-in** (`/connect`, also `/login`, `/connexion` and `/signin`): choose an engine to
  connect or reconnect. Incoming results update both lists in place, keeping the search
  and selection. `/connect grok` goes straight to Grok. Connecting another account
  does not switch the conversation to that engine. Escape cancels the account check.
  With Kernel, `/engine grok` selects a connected engine or opens its sign-in if needed,
  even when the selected engine is already Grok. Keep the previous engine until sign-in
  succeeds. A cancelled or failed sign-in cannot switch engines.
  If the current task used a CLI account confirmed signed out, a successful sign-in on
  that engine targets its managed account on the next message. Keep the task, model and
  effort. Never replace a working CLI login or a named account this way.
  The provider opens a box
  `Sign in to <engine>` as wide as 70 columns. Claude and ChatGPT: one `TEXT` line saying a page opens
  in the browser, then its link in `LINK`, cut at the width of the box: one link over every row it
  takes, underlined whole under the mouse, opened whole by `ctrl+click` and copied whole by `ctrl+y`;
  `waiting for its link…` in `FAINT` until the harness has it; Claude adds a `› ` field (`TEXT`)
  for the code its page may give. A ChatGPT sign-in by device code (Linux) shows instead one `TEXT`
  sentence `Ouvre <page> et saisis le code <code>`, the code alone on its row in bold `STRONG`, and
  `ctrl+y` copies the code; no browser opens. Until the code comes, `en attente du code de
  connexion…` in `FAINT`, and no page to click. Once ChatGPT accepts it the code goes and the box
  says `Code accepté : connexion en cours…`, unless the sign-in failed: its error then. An engine billed to the API (OpenRouter): its key in the same
  field, shown as `•` only. What the harness refused stays in the box in `RED`; the key help in
  `FAINT` closes it. Engines that sign in through their own terminal (OpenCode) open nothing here:
  the footer says where to go.
  Once an attempt ends, its code and link are unavailable to every shortcut. In a small
  terminal the retry hint takes precedence over the full text of the failure. A late
  acknowledgement of a pasted Claude code confirms delivery in the footer only.
  Saving another API key selects its exact instance for new sessions while it is ready.
  A disappearing CLI instance loses its cached check. Enter retries a failed initial
  engine lookup once, keeping the draft until a destination is known.
  When Codex advertises sign-in methods, show its supported choices before starting OAuth.
  Use the browser on this computer or a code on another device. If a CLI session is
  already available, keep it as the first choice. Neither flow signs out the CLI.
  When Grok advertises device sign-in, show its link and one-time code in the same box.
  With a borrowed Grok CLI login, the picker offers that login and a separate managed account.
  Open Grok's link yourself on any device. Sign-out targets the selected managed account.
  Older daemons select their platform default for Codex. An authorization link or code never enters
  the debug log. Only the matching attempt can complete a pending dialog.
- **Sign out** (`/logout`, `/deconnexion`). While idle, list managed subscriptions,
  individual saved keys and agent connections. Show the selected target again before
  confirming with Enter. Escape leaves it untouched. Explain borrowed CLI logins without
  offering to delete them. Refresh account checks after sign-out, including on failure.
  In the Bash harness the same picker marks a missing CLI. Selecting a provider gives its CLI the
  current terminal for OAuth, then restores orcli and refreshes the account without changing engines.
- **Connect an OpenAI-compatible endpoint**. The kernel flag `providers.declarative` exposes
  `openai-compatible`. Its `/login` row asks for a name, an HTTPS API base URL, an optional
  model ID and a masked key in the sign-in box. Leaving the model ID empty asks the endpoint for
  its models. The kernel validates the address and stores the key in its vault. The box shows validation errors and model-list
  failures, and retrying a model list uses the saved instance. A configured model skips discovery,
  so the service checks its key on the first turn. `/engine openai-compatible` lists saved endpoints
  by name. Both paths open a searchable picker for the chosen endpoint's models. The next message
  uses that endpoint only after a model is selected. The selection applies to the running orcli
  process. Esc preserves the draft and previous selection.
  A connection already submitted may still be saved by the kernel.
- **Choose an OpenRouter model**. `/engine openrouter`, the OpenRouter row of `/engine`, and
  `/model` when OpenRouter is active open the same modal. It reads the harness's public
  catalog before asking for a key. The first section, `Frontier`, uses OpenRouter's Intelligence
  Index ranking and groups up to two distinct models per provider, highest ranked first. Providers
  follow the rank of their first model. Compatible models are searchable by name or ID. Batch
  variants are left out of the OpenRouter picker and the session's model list.
  If the ranking is unavailable, the modal shows the compatible catalog on its own. Enter on a
  model checks for a usable saved instance. When one is missing, the masked key prompt names the
  selected model and Enter saves the key once. The harness must list that model for that exact
  instance before the engine and model change. Esc leaves the previous destination and draft in
  place. A key already submitted may still reach the vault. The service checks the key when used.
- **Diagnosis** (`/doctor`, `/diagnostic`): a modal as tall as four
  fifths of the screen at most, titled `Diagnosis`. `asking the harness…` until its answers
  are in, then the report of `orcli doctor` in `TEXT`: the installation, then one block per engine,
  its name in bold, its rows indented under it, and its verdict after `→`, `GREEN` when the engine is
  usable and `RED` otherwise. Last, as `grok doctor` does, a block `Terminal` in bold: only what
  the process observes, `unknown` otherwise. `program` (`TERM_PROGRAM`, `TERM`); `new line`:
  whether Ctrl+Enter and Shift+Enter are told apart from Enter (the keyboard enhancement the
  interface asked for and got; the Windows console reports modifiers; `orcli doctor` asks
  the terminal only when both standard input and output are one); `clipboard`: OSC 52, which no
  terminal confirms, and unverified over SSH (`SSH_CONNECTION`, `SSH_TTY`, `SSH_CLIENT`);
  `colours`: 24-bit when `COLORTERM` says `truecolor` or `24bit`; `multiplexer`: tmux, zellij or
  screen from their variables. Each finding that can get in the way has a row `fix: …` in
  `YELLOW` with the exact thing to do (`export COLORTERM=truecolor`, `set -g set-clipboard on` in
  tmux…). `orcli doctor --json` carries the same facts as `terminal`. A row too long goes on
  under its value, in the same colour. The arrows, the page keys and the wheel scroll it; its
  keys centred: `↑/↓ scroll  |  Esc close`.
- **Task changes** (`/diff` or a click on a changed file in the sidebar): a list of files
  and their added and removed line counts beside the selected patch, with old and new line
  numbers. Additions and removals use green and red markers and tinted backgrounds. Known languages use the
  answer's code highlighting. The heading explains that it shows changes since the task
  started, separate from the folder's uncommitted work. Binary files and empty patches have
  their own labels. A truncated patch reports the omitted changed lines the harness counts.
  `↑` and `↓` choose a file, `[` and `]` move between hunks, the page keys scroll the patch,
  and `esc` closes the viewer.
- **Session status** (`/status`): a modal as Grok's `/context`, without a title: its first row is
  four tabs, `Status  Config  Usage  Stats` (`État  Réglages  Usage  Stats`), the open one bold
  `TEXT` as Grok's (measured `#C8C8C8`), the others `HINT`, then a rule across the frame, the open
  tab, and its keys centred (`Tab/←→ tabs  |  ↑/↓ scroll  |  Esc close`, `Enter period` on
  Stats). It is as tall as five
  sixths of the screen; `[✗]` or `esc` gives the input back. `tab` goes to the next tab and around,
  `shift+tab` back, as do `→` and `←`; the tabs stay in place while the open one scrolls. The same for every engine: what
  an engine does not report is left out, never guessed. Labels are bold `TEXT` in one column,
  values `TEXT`, what explains a value `MUTED`.
  - *Status*: orcli's and the harness's versions, the session's name (`/rename to add a name`
    in `MUTED` without one), its id, folder and placement (a session without a project names its
    own folder, and its placement says `no project, a folder of its own`, `sans projet, un dossier
    à part`, then `Why` (`Pourquoi`) gives the harness's refusal of the folder in `MUTED`, wrapped
    under itself in its column when the box is too narrow); then the engine, the model with its
    effort and speed, the model reported for the running Claude turn (`Running model`,
    `Modèle en cours`), and the last confirmed response model (`Last response`,
    `Dernière réponse`), if reported. The response is in `YELLOW` when the harness proves a
    difference from its advertised model. The mode says what it asks for, and the context is a gauge of twenty cells
    with the share used and the tokens over the capacity; then the account with its plan, the
    organization and the latest rate-limit notice in words in `YELLOW`. Then, under `What fills the
    context`, the engine's own breakdown of its context when its journal has one
    (`engine.<id>.context`: Claude Code's `/context`, read between two turns), one row a category it
    names: `◆ Messages  1.3k tokens  (0.5%)`, the share of the window it reported. An engine that
    reports a total only (Codex, ACP agents) has no such rows: nothing is split or estimated here.
  - *Config*: the settings in effect (language, theme, alerts, terminal title, reduced motion,
    mouse, queuing during a turn, composer context, message times, tool density, prompt to the top on send,
    remapped keys), `(default)` in `FAINT` after one the file does not set, then the path of
    `config.json`. This tab is read-only. Use `/config` to change the composer context setting.
  - *Usage*: the engine in use and nothing else, so that a quota and what was used against it
    read together. Its first row names the engine in bold `STRONG`, then its account and plan
    in `MUTED`; its last row says in `FAINT` that Stats counts every engine. Between them:
    the session (estimated cost, context, tool calls); each quota window of the account
    by its name in words (`5-hour limit`, `Weekly limit`, the provider's own name when orcli
    does not know it), a gauge up to fifty cells as Grok's (`██████████░░░░░░░░░░`, filled in
    `MUTED`, `YELLOW` from 70% and `RED` from 90%, the rest `░` in `FAINT`), the share used, and the time until its reset in `MUTED` (a past reset has no gauge); then
    the daemon's last 24 hours, 7 days and 30 days of that engine's provider, one row a model
    and a `Total` row when there are several: input tokens (cache reads and writes included),
    output tokens and the API-equivalent cost when it has a price.
  - *Stats*: the last 98 days as the daemon counted them. A map of one column a week and one row
    a weekday from Monday, each day in four shades of `BLUE` (`░░ ▒▒ ▓▓ ██`) of the busiest
    one and `·` in `FAINT` for a day without a token, months above, a legend under. Then the
    period of the numbers (98, 7 or 30 days, the chosen one bold `STRONG`, `enter` goes to the
    next): favorite model, total tokens, estimated cost, active days, most active day, longest
    and current streak, sessions over the 98 days, and the split between input, output and
    cache. It counts every engine; days are UTC days. Both are said under the numbers.
- **MCP servers** (`/mcp` and `/mcps`, one panel, as Grok Build's "MCP Servers"): a large
  modal over whatever is behind, from the row under the first row down to the row above the
  composer, two thirds of the screen's width (96 columns at least, the whole width less the
  margins on a narrower screen), centred; `┌─ MCP servers ── [✗] ─┐` as every modal. Its first
  row `/ to search` in `HINT` (what is typed in `TEXT` once `/` focuses it) and `f filter: All`
  against its right edge, a rule, then the servers the session's engine gets (an agent's own
  file, `claude` or `codex`, for that agent's engine; OpenCode's, the user's and the project's
  for every engine; none of an agent's own while the engine is not resolved), grouped by
  origin under a header `v Claude (5 ready, 6 total)` in bold `STRONG` (`>` folded): the
  engine's agent, OpenCode, orcli (the harness's own file), Project. Each server
  `  › name [status] · 12 tools        (source)`: its name `STRONG`, its status in brackets
  (`[ready]` `GREEN`; `[connecting…]`, `[not connected yet]`, `[disabled]` and
  `[disabled for this session]` `HINT`; `[needs sign-in]` and `[not trusted]` `YELLOW`;
  `[failed]` `RED`), its tool count `HINT` once a probe gave it, its source against the right
  edge in `FAINT`. The selected row (a header, a server, or a line of an unfolded server, so that
  the end of a long one is reached; keys then act on that server) is the selected style across
  the frame; ↑/↓, PageUp/PageDown, the wheel move it and a click selects a row. Enter, → and ←
  fold and unfold a header or a server, which then shows its error in `RED` and its tools
  (name `TEXT`, first line of its description `HINT`); in a session the tools its journal lists
  (`harness_journal`: the newest `mcp.tools` result, else the newest `mcp.servers` listing), else
  those the probes of this run found, else says the session has not listed them yet. `/`
  searches by name (Enter or Esc leave the search line; each opening starts without a search or
  a filter), `f` cycles All,
  Ready, Needs sign-in, Failed, Disabled. The keys on the last rows, left-aligned as Grok's,
  `key what | key what`, wrapped: `/ search | f filter | r refresh | a add | i auth | Space
  enable/disable | x remove | Esc close`. What a key cannot do on the selected row is said in
  the footer.
  The panel sends a server's management ID when the harness supplies it and uses it to
  match settings, statuses and journaled tools. It displays the server's label throughout.
  The statuses are read again each second while it is open: `harness_mcp_statuses` in a
  session (each opening also reads the listing once for the rows' origins), else the listing
  (`harness_mcp_servers`) with the folder's project declarations, Not trusted until the user
  trusts them. Before the task the panel waits for the engine to be resolved, then each
  opening probes the enabled rows of the user's sources (`harness_mcp_probe`, three at a time,
  a row asked again first in the queue and never twice, never a disabled or not trusted one,
  none once a task exists) and each shows what its probe found. Rows read for another engine
  or before the task are neither shown nor acted on; nothing acts on a row while it connects
  or is probed. Keys: `r` on a server probes it again before a session, on a header (or in a
  session) reads everything again as a new opening; `i` opens the sign-in box of a server
  that needs OAuth or of any remote one (the box of `/login`, its page as a link, a pasted
  return address, Esc back to the panel with the sign-in cancelled, its sign-in sent with the
  row's source before the task); Space in a session disconnects a server or connects a
  disabled one; before a session it turns a server of the harness's own file off or on in
  that file (`harness_mcp_enable`), and for another file's server (an agent's, OpenCode's, a
  project's), which the harness does not edit, remembers the choice for this run of orcli
  and this folder (another folder neither shows nor sends it):
  the row says `[disabled for this session]`, and each start that creates a task names those
  of its engine and folder in `mcpDisabled` (resolved by reference and source, never
  another engine's declaration of the same name): the harness leaves them off from its first
  turn, the message going at once. A start in a folder of its own is the same session starting
  elsewhere: it sends the choices made for the session's folder, and the harness ignores a name
  its task lacks. The field needs harness 0.2.30 (orcharness#159): an
  older harness ignores it and connects them as any other; `a` opens a line taking `orcli mcp add`'s arguments
  (`name [--url URL] [--header k=v] [--env k=v] [-- command…]`, its refusals) for
  `harness_mcp_add`; `x` removes a server of the harness's own file after a confirmation
  (`harness_mcp_remove`), and on another row says which file declares it.
- **Project approval rules** (`/rules`, `/regles`): a list of the current project's saved
  approvals, available when the harness supports them. Each row names the tool and server.
  Enter opens a confirmation naming that rule. Enter again revokes it, and Esc returns to
  the list.
- **Background jobs** (`/ps`, `/taches`): a scrollable report in a modal of the session's kernel jobs,
  with each command, state and last output line when the daemon includes it.
- **Trace** (`--debug`): the opening screen says `debug: trace in <path>` in `YELLOW` at the
  end of its card, cut at the card's width. Nothing else changes on screen.

## Command line

- **MCP** (`orcli mcp list [--json]`): lists declarations and their state without
  exposing header or environment values. `mcp add <name> -- <command> [args]` or
  `mcp add <name> --url <url>` adds a server. `mcp remove <name>`, `mcp enable <name>`
  and `mcp disable <name>` change the harness's file. `mcp test <name>` probes the
  configured server and lists its tools. Failed mutations and probes exit with an error.
- **Session list** (`orcli sessions list [--all] [--json]`): lists the sessions of the current
  folder, or every folder under the selected data directory with `--all`. JSON is an array
  of objects with `id`, `folder`, `status` and `title`. Unavailable folders and titles are
  `null`. Status comes from the harness snapshot, with `closed` for a durable session whose
  runtime is absent. The Kernel listing excludes archived sessions.
- **Session export** (`orcli sessions export <id> [path] [--json] [--force]`): reads a saved
  transcript by ID from any folder, without opening a session or running a turn. It uses
  the same Markdown and JSON as `/export`. The optional path (also `--output`) defaults to
  `<id>.md` or `<id>.json` in the current folder. A file already there requires `--force`.
  An unknown ID or a failed write reports an error on standard error and fails the command.
- **Session wait** (`orcli sessions wait <id> [--timeout <seconds>] [--json]`, also
  `orcli task wait`): observes the exact session ID through the already running daemon
  for the selected data folder on Linux and macOS. It exits when the session is idle,
  closed, failed, or needs a permission decision or an answer. The wait after connecting
  defaults to 120 seconds. Ctrl+C ends the waiter with exit code 130 and leaves the task
  running. JSON is one object with `id`, `status` and `error` (the daemon's message or
  `null`). The exit codes are 0 for `idle` or a clean `closed`, 1 for `failed` or
  `closed` with an error, 3 for `action_needed`, 4 for `unknown`, and 124 for `timeout`.
  An idle status carrying a turn error is reported as `failed`. Bash sends those errors
  in live updates only, so an already idle Bash session has the snapshot's `idle` status.
  Connection and RPC errors go to standard error with exit code 1. The waiter never starts
  a daemon or sends a command that changes the task.
- **SSH sessions** (`orcli --ssh <host> [resume]`): opens the session picker for every
  project on the selected OpenSSH host. Use `--session <id>` to open a known session
  directly or `--continue` for the latest session on the host. The remote login must
  provide `orcharness-kernel-server` on its command path. orcli runs its `attach`
  command over OpenSSH with noninteractive authentication and a known host key.
  `status`, `doctor`, `call`, `sessions list`, `sessions export` and `-p --session <id>`
  can use the same connection. The bridge checks the RPC protocol before any session
  call. Quitting the interface closes the SSH connection and leaves the turn running.
  Open the same host and session ID to load its transcript and current state.
  File completion and Git review use local project files and are unavailable in SSH
  sessions. Transcript exports are written locally.
- **Print** (`-p`): one turn outside the screen. `--continue` sends the prompt to the latest
  session of the current folder. `--session <id>` sends it to the named session of any folder.
  The session keeps its engine and account. A missing session is an error on standard error.
- **Ephemeral print** (`-p --ephemeral`): starts a fresh local Kernel session with an in-memory
  journal. Requires `ephemeralSessionProtocol: 1` before sending the prompt. Resume and writing
  workers are unavailable. Read the result and worktree details before closing the session.
  Standard output and the requested answer file work as in an ordinary print turn.
- **Print output**: `--json` writes one object at the end. `--json-stream` writes one JSON
  object per line to standard output: `text` as it arrives, `tool` when a step starts and
  ends, `question` when the harness accepts a skip, and a final `result` with the fields of
  the `--json` object.
- **Structured print output** (`orcli -p <prompt> --engine codex --output-schema <file>`):
  reads a JSON Schema file for one turn, including when continuing a Codex session.
  The Kernel harness must advertise `outputSchemaProtocol: 1`. It validates the schema
  before admitting the turn and validates Codex's final reply before publishing it.
  The schema root is an object. Each object declares `properties`, lists every key in
  `required`, and sets `additionalProperties: false`. Arrays declare `items`.
  Other supported keywords and limits are listed in the [Harness schema contract](https://github.com/makescape/orcharness/blob/a446b451d123df6f4d2ab6bfc0cceb2005a311dc/docs/agents/orcharness-kerneld-daemon.md#caller-defined-final-replies).
  Standard output gets the validated JSON object, or `result` holds that object with
  `--json` and `--json-stream`. The stream carries tool and question events and the final
  `result` event. With `-o`, the file gets the validated JSON object as well.
  An unreadable or invalid schema, an unsupported harness, engine or mode, and a
  malformed or nonconforming reply exit `1`. A missing option argument or use outside
  `-p` exits `2`. A failed structured reply leaves the answer file untouched and uses
  `result: null` if it reaches a final JSON envelope.
- **Git review** (`orcli review --base <ref>|--commit <ref>|--uncommitted [--json]`):
  checks the local scope before opening a daemon connection, then uses the same review
  prompt as `/review` in a fresh read-only Plan turn using the print runner. A base
  comparison pins the unique merge base and HEAD. A commit review pins its commit ID.
  An uncommitted review reads the live index and worktree, and skips the turn if clean.
  JSON adds the resolved `scope` and the execution `status`. Findings stay in `result`.
- **Answer file** (`-o <file>`, `--output <file>`): after a print turn, writes its last answer
  as plain text to the file as well. A write error goes to standard error and fails the command.
- **Piped input**: with a print prompt on the command line, text read from a pipe follows it
  between `<stdin>` and `</stdin>`. With no argument, the pipe supplies the whole prompt.
- **Completions** (`orcli completions <shell>`): writes a script for Bash, Zsh, Fish or
  PowerShell to standard output. Its commands and options come from a single table.
- **Configuration**: help and diagnosis show the path to `config.json` in the user's
  `~/.orcli` folder. A session that names no mode opens in `auto`. Its engine, model, effort, mode and language are defaults. `--profile <name>`
  (or `ORCLI_PROFILE`) can override them, followed by explicit options. Where the
  file and options give no value, the last engine, model and effort are recalled before
  the built-in defaults. A configuration error says which file and key caused it.
- **Keys**: the `keys` object overrides one action at a time (the focus on the conversation
  and the reader included: `focus_conversation`, `focus_prompt`, `focus_next`,
  `focus_previous`, `focus_quote`, `reader_search`, `reader_wrap`, `reader_raw`), for example
  `"keys": {"commands": "f2", "undo": "ctrl+u", "clear_draft": ""}`. An empty string unbinds
  the action, including its default alternatives. A profile overrides individual actions.
  Keys use names such as `enter`, `pageup`, `f2` and `ctrl+shift+z`. A conflicting pair
  names both actions at startup. A terminal without distinguishable key reporting can
  refuse a configured chord with its reason. `/help` and the footer show the effective keys.
  The resume picker, model picker, question card and diff also have their own actions. This
  lets a key such as `ctrl+e` preview a session in the picker and still move to the end of the
  draft in the composer. The diff's added and removed backgrounds and syntax highlighting
  follow the active colour palette. Reports, question review and the agent viewer use static
  indicators and display received content immediately with reduced motion.

## Components

- **Composer** (the input), as Grok's: a rounded border on the canvas, as tall as its text (up to
  8 rows) and its two borders. `❯ ` in `TEXT` before the first row, the rows that wrap under the
  text. The text in `STRONG`, as Grok's; a command typed at its start (`/`, `/mo`, `/model`, to
  the first space), its `[Image #N]` and known `$name` in `BLUE` (no other row repeats them), its
  placeholder `Ask anything…` in `FAINT`. What the next turn runs with is on the bottom border at
  the right: `─ GPT-6.2-Sol (high, Fast) · plan ─╯`, the
  model, effort and speed in `MUTED` (with no model chosen, the engine's default by its own name,
  `Opus 5.5`, never "default model"; `…` while the list is read). For Claude's default choice,
  an init model for the running turn (for example
  `Sonnet 5.5`) updates the composer, sidebar and configurable model status segment. The
  confirmed response model supersedes it for the same turn. An explicit next choice still
  appears in the composer, and catalog effort, speed and quota stay sourced independently.
  The effort picker, composer and sidebar use the harness catalog's `defaultEffort`
  when the user has left the choice to the model. An absent value stays unknown, even
  for a familiar model name. An explicit effort always wins.
  After `·` in `FAINT`, the mode is drawn in its colour (*Colours*):
  `plan`, `auto`, or `⏵⏵ bypass permissions on` bold `RED`.
  Plan and yolo tint the whole border (`PLAN_BORDER`,
  `BYPASS_BORDER`); auto keeps `BORDER`, as Grok's auto-review. A border too short gives up the
  speed, then the effort, then cuts the model; the mode's word stays. A click on
  the model, the effort, the speed or the mode opens its list. While the focus is elsewhere
  (`composer_idle`, set by the conversation's focus) or behind the reader, as Grok's: the border `BORDER_IDLE`, the
  prompt `FOCUS`, the placeholder `BORDER`, the labels `FAINT` and the text `MUTED` (the nearest
  greys of the palette to Grok's `#414141`, `#4E4E4E` and `#5C5C5C`). How to send is in the footer, no longer on the
  input. Speed (`/speed`, `/vitesse`) is shown only when the model offers a fast tier.
  Its list has `Standard` and `Fast`, with the provider's description when available. It keeps
  the chosen speed per engine, independently of effort, and applies Fast only to models that offer it.
  `ctrl+t` cycles the current model's efforts in catalog order and names the new effort in a toast.
  The OpenRouter modal keeps Frontier's provider ranking. For other engines, the modal puts
  favorites first, then recent models, then the remaining choices in catalog order. `ctrl+f`
  toggles `★` on the highlighted model and keeps it selected. Favorites and recents are kept per
  engine, and a model becomes recent when a turn is sent with it.
  `shift+tab` cycles through Plan, Auto and YOLO for the next turn. `/plan` switches
  between Plan and the last build mode (`auto` at first). A toast names the resulting mode.
  During an active turn on an engine the harness lists for steering, Enter sends a text follow-up
  into that turn and the conversation displays the harness's projected message. The footer
  says `Enter:steer turn` or `Enter:queue` during the turn. Attachments and file ranges wait in the queue.
  If the harness reports busy, unsupported, unavailable or rejected, the follow-up waits in
  the queue and the footer says so. Uncertain delivery is reported without retrying the message.
  The sign-in last read for each engine is kept in `last.json` (`signIn`: the CLI instance it ran
  on, or none for its own account, and whether it was connected). At launch, an engine kept
  connected sends at once to where it went last time, with no footer message, while its sign-in
  is read again in the background (that CLI instance first); the read it stands on saying
  otherwise drops it at once, a read that resolves before the message goes (or before its start,
  waiting for a folder of its own, is sent) decides instead, and every read is kept. A first turn
  started on what was kept and refused shows the harness's error in the conversation, keeps the
  engine signed out in `last.json` at once (the next launch waits), and puts the message back in
  the input: it goes once more by itself only if the reads find another connected destination
  and the input still holds exactly what was sent (typed into since: `ready: press enter`), once
  the folder read again after the refusal answered (the footer says `checking the folder…`,
  `dossier en vérification…`, while only the folder is waited for), never a third time. `/login` and a new sign-in never go on what was kept.
  Enter before the engine's sign-in is read (or while a resumed session loads) keeps the message
  in the input and the footer says `checking the sign-in…` (`connexion en vérification…`) until
  it is known; it then goes by itself, once, as Codex CLI and OpenCode send as soon as they can,
  if the input (its text, pasted blocks and images) and the session are still those of that
  Enter. Changed since, nothing goes and the footer says `ready: press enter` (`prêt : appuie sur
  entrée`); a read that failed sends nothing and says its reason then `· enter reads it again`.
  An engine chosen meanwhile takes the message: it goes to the engine shown when it is sent,
  once that engine's sign-in is known (as it is chosen when it already is), and its model list
  too when a speed is kept for it, so that Fast goes with it. A command's prompt (`/review`, the plan's next step) is
  not held: it is not in the input, so the footer says why and the command is run again.
  Set `"queue_during_turn": true` in `config.json` to always queue. Ctrl+Enter still stops the
  turn to send a new one.
  When the harness supports user shell commands, typing `!` first on an empty draft enters
  shell mode. The prompt becomes `!` and the border's left says `! Shell`, both bold `YELLOW`,
  the footer `Enter:run  │  Esc:leave shell`, and Enter runs the command in the
  open session through the harness. Esc cancels the draft, and Backspace leaves shell mode
  when the line is empty. The harness asks for permission as for a cell and gives the reason
  if it refuses the command. The conversation shows its projected step and output, put at the
  top as a message sent is (*Prompt to the top on send*): the output reads under it, never past
  the bottom.
- **Plan**: the plan a turn proposes, when the harness sets it apart from the model's other text
  (a `plan` block): its Markdown between two rules as wide as the conversation, the first bold `PLAN`
  and titled `Plan`, the last `FAINT`.
- **Context compaction**: one muted row, `context compacted`, with the before and after
  token counts when the journal has them. Click the row or use `ctrl+o` to show the journaled
  summary. If the harness cut the journal payload, the opened row says the summary is unavailable.
  `/compact` or `/compacter` asks the harness to compact an open idle session. The status line
  spins while the harness reports it running. The same folded row appears when the summary is
  committed. The footer shows the harness's refusal or says when the harness is too old.
- **Question** (the model asks during a turn): in the composer's place, in a permission card's
  chrome (the `┃` bar on `SURFACE`), and after any card. `›  Question 2/3 · <header>` as a card's
  question (bold italic `TEXT`), the question in `STRONG`, its options one per row with their
  description in `HINT`, each a radio `(●)` `(○)` (`[x]` / `[ ]` when several may be checked),
  then the row `Other:` for a free answer; the row under the cursor is drawn as the selected row
  of a list; its keys are the footer's (`↑/↓:choose  │  text:your own answer  │  Enter:confirm
  │  Esc:skip`, then `Tab:next` and `Shift+Tab:previous` for several). No digits: what is typed
  goes to `Other:`. `↑` `↓` choose, `space` checks, any text typed or pasted goes to
  `Other:`. For a single question, `enter` sends the answer. For several, `tab` moves forward,
  `shift+tab` returns to the previous question, and `enter` accepts the current answer and moves
  forward. The selected rows, checked boxes and typed text stay when revisiting a question. After
  the last question, `Review your answers` lists each question and its answer or `Unanswered`.
  The arrows scroll the review, `shift+tab` goes back to edit, and `enter` sends. With blanks,
  `enter` asks for confirmation and a second `enter` sends. `esc` skips the whole request
  (the model goes on without an answer). The status line says `waiting for your answer`.
  Once answered or skipped, the conversation keeps one `·` row in `MUTED` per question:
  `<question> → <answer>`, or `→ skipped`.
- **Plan ready**: a turn sent in plan mode that ends well, with no message queued, shows in the
  composer's place (never over the conversation: the plan stays readable above), in a card's
  chrome, a list titled `›  Plan ready` in bold italic `PLAN`, its choices as radios. Claude Code and Codex must have produced a plan block in that turn.
  Engines without plan blocks offer the choice after any successful plan turn. The choices are
  `build · auto`, `build · yolo` and `keep planning`, the
  last build mode selected. A build row switches to that mode and sends `Carry out the plan.` as
  the next turn. `keep planning`, `esc`, or any text typed or pasted (it goes to the composer)
  stay in plan mode: the next message refines the plan and its turn asks again. Shift+Tab selects
  the previous row without changing mode or sending a turn. Other keys keep
  the list and do their own work (scrolling the conversation). Its keys are the footer's.
  When the host advertises identified plan decisions, the card opens at idle for `plan.proposed`.
  It offers `run the plan in auto mode` and `keep planning` in the same chrome. The second row
  opens a short optional note with Enter to send and Esc to return to the choices. Esc on the
  choices dismisses the card. Only Enter sends a decision for the proposal's identifier. The
  footer and sidebar switch to Auto after the daemon accepts approval.
  It grows with the text up to 8 rows. Enter while a turn runs, or while it is still stopping,
  queues the message instead of refusing it: the queue is sent one message per turn as each ends.
  `ctrl+enter` stops the turn and sends the message (or, the input empty, the first queued one)
  first; `esc` stops it and puts the queue back in the composer, before what is typed; `↑` on an
  empty composer takes the last queued message back to edit.
- **Draft editing**: `ctrl+z` undoes, `ctrl+shift+z` or `alt+z` redoes. Consecutive typing
  and a paste each take one step; the cursor, text and attachments come back together.
  `↑` and `↓` move through wrapped rows before recalling history. `ctrl+k` cuts to the end of
  the line and `ctrl+y` inserts that cut again. `ctrl+u` or `alt+delete` clears the draft, as
  `alt+delete` does in Claude Code.
  `ctrl+r` opens a row below the composer, `history: <query>` (`historique : <requête>`).
  The composer shows the newest match while the query is typed; `ctrl+r` or `↑` goes older,
  `↓` newer, `enter` keeps the match for editing, and `esc` brings back the original draft.
  `ctrl+g` or `/editor` (`/editeur`) hands the terminal to the editor set in `$VISUAL`
  or `$EDITOR`, with collapsed text expanded. A successful edit replaces the draft and keeps
  images whose markers remain. If the editor is missing or fails, the draft stays and the
  footer says why.
- **Status line** of a running turn, as Grok's, one row above the composer (the toast's row
  between): on the left, a column in, the spinner, then what the turn does now in `TEXT` with the seconds of
  that activity in `HINT` (`Thinking… 1.1s`; Codex `Reasoning…`; `Running python` for a cell,
  `Running <tool>` for any other step, and what it acts on in `HINT`, cut first; `<engine> is writing`; `<engine> is working` without
  seconds when nothing dates it), then `· n queued`. On the right, in `HINT`: the turn's time
  (`4.0s`), `⇣2.86k` the tokens the model sent in this turn once its engine reported them
  (Codex's requests, Claude Code's turn; nothing while unknown), then `[↓]` while the conversation
  goes on under the view (*Reading position*), then `[stop]` (`[arrêt]`), which stops the turn as
  esc does: `12s ⇣30.8k [↓][stop]`; the right side is left out when the row is too short. Until the
  turn shows anything (text, reasoning, a step), its first words say what it waits for, read from
  the task's journal twice a second: `preparing the session` (the task, its worktree, its
  sandbox), `starting <engine>` (the engine's own program, seconds on a first turn), then
  `<engine> is waiting for the model`. Before these words, a bar of those three steps, four cells
  each: `━` `TEXT` for the steps done, a light (bold `STRONG`) running along the current one, `─`
  `FAINT` for the steps to come. How to interrupt is in the footer.
- **Composer context**. The left end of the bottom border shows
  `Context 13k / 258k · 95% left` (French `Contexte 13 k / 258 k · 95 % restants`).
  Use the sidebar's remaining percentage and colours. Keep Shell or Vim first and
  preserve the model controls on the right. Shorten to `Context 95% left`, then
  `Ctx 95% left` when needed. Omit the whole label if it still does not fit.
  Unknown or invalid measurements leave the border clear.
- **Settings**. `/config` (`/réglages`) opens a modal. Select `Composer context`
  (`Contexte dans la saisie`) to toggle the label and save `composer_context` in the
  user settings. It starts enabled and is independent of the sidebar.
- **Configurable status line**. A nonempty `status_line` adds items in display order.
  `engine`, `model`, `effort`, `mode`, `context`, `cost`, `branch`, `folder`,
  `quota` and `clock`. They follow the current turn state and notices, and use
  the remaining space before the controls. Unknown values are left out. An empty
  list keeps the default display. Only an explicit `context` adds a copy on this line.
  The clock uses local time.
- **Queued messages**: above the status line, up to three, each one line `  › text` in `MUTED`
  (`… n more` after them), then their keys as a hint bar (`Ctrl+Enter:interrupt and send now  │
  ↑:edit`). The status line of a
  running turn adds `· n queued`. On Linux and macOS orcli asks the terminal to report
  Ctrl+Enter apart from Enter; a terminal that cannot sends it as Ctrl+J, a new line.
- **Streaming**: the model's text is revealed at a steady pace, not in the jumps its deltas come in.
  The live item keeps all the text received and shows a part that grows each frame (about 60 a second,
  only while text waits): a share of what waits, so that a steady stream shows about 150 ms after it
  came, at least 80 characters a second, at most 400 characters a second or as many as came over the
  last second, and never more than 1 s after it came. A whole answer that comes in one burst (Claude
  Code sends the answer after a tool result that way) thus types out over up to a second instead of
  appearing at once. Characters are revealed whole, and an inline marker still open on the last line
  revealed (`` ` ``, `**`, outside a code block) waits for its pair, so that it never shows raw for a
  frame (orcli #171). The committed message goes on being revealed
  where the text received left off when it continues that text, and is shown whole at once otherwise;
  the end of the turn does not cut a reveal short. Each item's lines are kept until it changes, so a
  frame wraps only the text that moved.
- **Menus of the message** (`/`, `$`, `@`), as Grok shows its own: the character
  typed stays in the composer with what follows it, and a list opens against the composer, above
  it, as wide as it, between two rules `─` in the
  surface's grey on the canvas (Grok's are `#242424`), the number of matches at the right end of
  the first in `HINT` (`17`; `4/5`, the selected file of all, for `@`). At most 8 rows (fewer when
  the screen leaves fewer above the composer, the selected one kept in view), on `SURFACE` to both
  edges: each entry `  name   what it is`, the name `STRONG`, what it is `HINT` from one column,
  the selected one `❯ name` in the selected style from its marker to the end of the row, its two
  first columns on `SURFACE`, as Grok's. More entries than rows: a scroll track in the last
  column, `PANEL`, its thumb `FAINT`, after a column of surface. A description too long for its
  column wraps to three rows at most, the last ending with `…`. A command that takes a value hints
  it after its name in `HINT` (`/model [model]`, `/rename [title]`, `/export [path] [--json]
  [--force]`). In a file, the letters typed are bold `BLUE`. What is typed after the character filters the list: a name
  typed whole first, then the names that start so, then a word of a description. `↑` `↓` choose,
  `esc` closes and leaves the text, a space ends the name and closes, Backspace over the character
  closes. `/` opens the commands at the start of an empty message, each by its slash name in the
  language of the interface (a command the palette shows with its key by its id: `/plan`): `tab`
  completes `/name `, `enter` opens the selected command's modal. With no command of that
  name, `enter` sends the line as a message. `/clear`, `/exit`, `/sessions` and `/models` are aliases.
  A space after `/model`, `/effort`, `/engine`, `/connect` or `/lang` opens value completions,
  filtered as the value is typed. Tab completes the highlighted value. Enter accepts an
  engine choice once. Without an engine, show the picker. Unmatched text stays editable
  in the picker. For other values Enter preselects the value and the next Enter applies it.
- **Vim composer**: off by default. `/vim` toggles it, or set `"vim": true` in
  the configuration. The composer labels Insert and Normal. Esc from Insert changes
  mode without stopping a turn, and Esc from Normal keeps the existing stop binding.
  Normal mode supports `h j k l`, `w b e`, `0 $`, `i a o`, `x`, `dd dw cw` and `u`.
- **Side questions**: `/btw <question>` asks about the current session while a turn is
  running or idle. A scrollable dialog shows the answer. Closing it leaves the turn
  and draft alone. The question and answer stay out of the conversation, its history
  and the debug trace. The command needs `sideQuestionProtocol` from the daemon.
- **Goal**: `/goal <objective>` (`/objectif`) sets an objective the daemon continues across
  turns. `/goal` reads the current objective and its state. `/goal pause`, `/goal resume`
  and `/goal clear` control it. The sidebar shows the current objective and state.
  The footer explains when the daemon lacks `goalProtocol` or `runtime.goal` is disabled.
  The conversation keeps the goal notices as the daemon sends them.
- **Session placement**: before the first turn, `/place` (`/lieu`) reads the Kernel's options
  for the current folder. A Git project offers its own folder and a detached worktree.
  Choosing the project folder requires confirmation because edits go directly there.
  Worktree changes stay in that directory until `/apply`. Its Git metadata is read-only
  to the isolated kernel, including when it tries to commit.
- **Extra directories**: before a new local Kernel session's first message, use
  `/add-dir <folder>` (`/ajouter-dossier`) to add a directory to that session. Quote
  a folder with spaces. The daemon checks the requested paths when the first turn
  starts. The sidebar and `/status` show the directories, using the daemon's recorded
  paths after start and on resume. An active session's directory permissions stay fixed.
- **Custom commands**: `commands/*.md` in the user's `~/.orcli` folder and
  `.orcli/commands/*.md` in the session folder appear after built-in commands.
  The filename names the command. Its hint is the front matter's `description:` or
  the body's first line, with the origin of a project command. The project copy wins
  when both folders define a name. A built-in name, including its aliases, reserves
  that name and the custom command's row says so. Enter in the arguments dialog expands the Markdown into
  a draft. `$ARGUMENTS` keeps the supplied text and `$1`, `$2` and so on take its
  words, with single or double quotes grouping words. Enter again sends the draft.
- **MCP prompts** (`/server:prompt`, as OpenCode): with a task open, the slash menu lists
  its servers' prompts after the custom commands, each with its server and description.
  The menu asks the harness (`harness_mcp_prompts`) as it opens between two turns, once
  per task until a turn ends or `/mcps` connects or disconnects a server, never while a
  listing or turn edit is in progress, and shows the last list meanwhile. During a turn it
  offers none (the harness refuses them then). Without a task there are
  none: the harness needs one, and orcli does not open a task for them. A built-in
  or custom command of the same name wins and hides the prompt (a custom one only on
  Linux and macOS: a Windows file name cannot hold the `:` of every prompt command). The words after the
  command go to the prompt's arguments in their declared order, quotes grouping words;
  an optional one left out is not sent. Enter in the arguments dialog asks the harness for the text
  (`harness_mcp_prompt`), a long paste folded in the composer counting whole, and sends
  it as the message, as if typed, unless the draft was edited meanwhile. A usage error stays
  in the dialog for correction. A harness without these methods (before 0.2.28) shows the menu without them.
- **Project instructions** (`/init`): sends the engine a prompt to inspect the project
  and write or update its `AGENTS.md`, preserving existing guidance. Any draft stays
  in the composer.
- **Review** (`/review`, `/revue`): choose uncommitted changes, a Git base branch, a
  recent commit or custom instructions. Branches and commits open searchable lists.
  Esc returns to the scope list. Enter sends the review in the daemon's read-only plan
  mode and asks for findings by severity, with file and line references. The composer
  keeps its draft and the review ends without the choice to build a plan.
- **Palette** (`ctrl+p`): a modal titled `Commands`, as Grok's: the session (new, resume), what
  the next turn runs with (engine, model, effort, plan / build), skills and agents, then the
  rest (apply, tools, find, copy, language, theme, tool density, diagnosis, help, quit), in those sections while nothing
  is typed (see *Dialogs*). Each row's hint is its slash name, the same in every
  language as in Claude Code and Codex (only the description is translated; a French name typed
  whole, `/nouveau`, still runs its command), or its key (`$`, `ctrl+o`).
  Language opens a choice of `English` and `Français`, the current one selected.
- **Skills and agents** (`$` at the start of the message or after a space): a menu of the message
  (a dialog when the palette opens it) of the folder's
  skills and declared agents, each named with its kind and description as the hint, filtered by what
  is typed. Enter or Tab replaces the `$` and what follows it by `$name `. Esc leaves the
  text. Typing more in the same word or pressing `Ctrl+Space` at its end reopens the list.
  An empty list says why:
  none for this folder, still loading, or (an older harness) that it comes with the first message.
- **Files and folders** (`@` at the start of the message or after a space): a menu of the message, of the session
  folder's files and folders (what git tracks or would track, else a walk that skips hidden folders
  and build output; 20,000 at most, a name that is not UTF-8 left out), a folder ending with `/`
  and hinted `folder`. The typed letters match the path in order, ignoring case. Whole paths
  come first, then matches in the file name, at word starts and in shorter paths. Matched
  letters are highlighted; long paths lose their beginning so the file name stays visible.
  It opens at once, `the list is loading…` until the listing, run off the interface's thread,
  comes back. Tab on a folder completes `@folder/` and keeps the list open inside it.
  An explicit path starting with `../` at any depth, `~/`, or an absolute path lists that
  directory's immediate entries and matches by prefix, ignoring case. Hidden directories
  appear only after a dot. Either slash works when typing a path. Enter or Tab on an external
  folder keeps browsing from that path. An unreadable folder shows an error in the list.
  Choosing a file there puts a removable file reference
  in the draft and includes a snapshot of its text with the message. The session keeps its
  folder and tool permissions. An external file must be regular UTF-8 text. The message and
  its joined text together fit within the harness's 64 KiB prompt limit.
  Enter or Tab on a file inserts `@path `, as Claude Code and Codex name a file. Enter on a
  local folder inserts its path and a space. Esc leaves the text. Typing more in the same
  word or pressing `Ctrl+Space` at its end reopens the list.
  Typing `#` (the `file_range` shortcut) after choosing a file replaces the inserted space, so `@path#10` names
  one line and `@path#10-20` names an inclusive range. Paths that contain spaces or a
  hash are quoted. On send, the daemon reads the file in the task's folder and the
  message includes a titled block of the named lines. A range that is invalid or
  unavailable, or a binary or missing file, keeps the draft for editing.
  Inside a word (an email), `@` is text.
- **Image placeholder**: a pasted image path becomes `[Image #N]` in `BLUE`, followed by one space.
  `ctrl+v` or a terminal paste with no text reads an image from the local clipboard; ordinary
  terminal text paste works as before. If no clipboard content can be read, the footer says
  to paste an image path on this machine. A late read is discarded if the draft or cursor moved.
  It is one block: Backspace or Delete removes it whole, the cursor crosses it whole, and the others
  are numbered again from 1. Only a placeholder inserted by the editor carries an image.
  A typed, pasted or recalled placeholder written as text stays ordinary text.
  As in Codex, a left click selects it (drawn reversed: `SURFACE` on
  `BLUE`), and Backspace, Delete or typed text then replaces it; a click elsewhere in the input puts
  the cursor there. No underline and no link: Windows Terminal underlines every OSC 8 link. Thumbnails
  were tried (Kitty, Sixel) and left out: they did not render reliably in Windows Terminal.
- **Large paste**: more than 1,000 characters are shown at the cursor as `[Pasted Content N chars]`
  in `BLUE` (`[Texte collé N caractères]` in French). The cursor crosses it in one move,
  Backspace or Delete removes it whole, and a click opens its text for editing. Sending,
  queuing or recalling the message keeps the full text, including its spaces and newlines.
- **Mouse**: dragging across the conversation pauses following and highlights the selected text in
  reverse video. Release sends the selection to the terminal clipboard (OSC 52). While it is selected,
  the footer shows Ctrl+C to copy again, Enter to copy and follow new output, and Esc to clear.
  The input keeps its editable selection on `SELECTION`: releasing copies it, Backspace or Delete
  removes it, and typing replaces it. The wheel scrolls the conversation three rows a turn; in a
  list, it moves the selection. The terminal's own selection
  stays at hand with shift held. A click without a drag on a block's `[Copy]` button copies it.
  A click that dismisses a dialog has no effect on a control beneath it.
  Set `"mouse": false` to leave all mouse events to the terminal.
  In tmux with mouse off, orcli also leaves them to the terminal.
- **Prompt to the top on send**, as Grok's "Snap prompt to top on send": a message sent goes
  to the top of the conversation (its block's first row on the conversation's first row) and
  its answer fills the page under it, blank rows under it until it does; what was above is
  scrolled away. Once the answer reaches the bottom, the conversation follows its end as it is
  written, as Claude Code's and Codex's do (Grok's stays on the prompt; orcli #192).
  A reader who scrolls, searches, drags a selection or focuses an item before that keeps the
  view where they put it: what comes past the bottom then says `new activity · ↓ back to
  bottom` as below, and `ctrl+end`, a click on that row or scrolling to the end follow the end
  again. Scrolling up from it keeps the blank rows until the conversation fills the screen. Set `"snap_prompt_to_top": false` in
  `config.json` (or a profile) to leave the conversation where it is, following its end;
  `/status` Config lists it.
- **Reading position**: the conversation follows its end while the reader is at the bottom.
  Scrolling up keeps the first visible item's row in place as text streams, the terminal resizes,
  or a step opens or closes. While the conversation goes on under the view, the status line says
  `[↓]` in `HINT` at its right, as Grok's (before `[stop]` while a turn runs); a click on it
  follows the end again, as `ctrl+end`. When new activity arrives below, the row above the composer says
  `new activity · ↓ back to bottom` in `YELLOW` (`nouvelle activité · ↓ retour en bas`).
  Click it, press `ctrl+end`, or scroll down to the end to follow again.
- **Scroll bar**, as Grok's: while the conversation is taller than its rows, the screen's margin
  right of it (its last column, the column before the sidebar's edge when it shows) is a gutter in
  `SCROLL` along the conversation's rows, with a thumb in `SCROLL_THUMB` where the view is; it goes
  once the whole conversation fits.
- **Find in session**. `/find` and `/chercher` open a search dialog over the composer
  to keep the highlighted text visible. `F3` replaces the composer with
  `find in session…` (`chercher dans la session…`). As the reader types, it highlights
  case-insensitive matches in prompts and answers, with the current one drawn as the selected row and the
  others on `SELECTION`. The counter says `2 of 7` or `no match` (`2 sur 7`, `aucun résultat`).
  Enter and Shift+Enter go to the next and previous match, wrapping at either end. Esc returns
  to the draft with its cursor and to the reading position from before the search.
- **User message**, as Grok's: a `SURFACE` block across the conversation (two columns from the
  screen's edges), a blank row of it above and below, then `❯ ` in `TEXT` three columns in and the
  message in `STRONG`, wrapped within the
  reading column under its first character; its `[Image #N]` and known `$name` in `BLUE`; the time
  it was sent at the right of its first row (*Message times*). The `▌` bar it had is gone: the
  block and `❯` say it. Right-aligned bubbles were tried and left out: the user prefers one
  reading column.
- **Conversation's columns**, as Grok's: everything but a user's block starts under its `❯`, three
  columns in (an answer's prose, a step's `◆`, a turn's footer); a live or failed block's `┃` is on
  the block's edge and its rows follow two columns after it, under the same column.
- **Turn header**: before what the model does first in a turn, `◆ GPT-6.2-Sol · high`: `◆` and the
  model bold in the engine's colour, the effort in `MUTED`. The answer, reasoning and steps
  follow with no blank row. A turn with an unknown model names the engine (`◆ ChatGPT`). A
  Claude init or response report updates the running turn's header, even after its first row
  was drawn.
- **Reasoning**, as Grok shows it: while the model reasons, a live block behind a `┃` in `FAINT`:
  the thinking orb then `◆ Thinking… 4s` (`◆` and the seconds `HINT`, the word bold `HINT`), then
  its last three lines in `MUTED`, after a `…` in `HINT` when earlier ones are left out. The orb
  (`src/tui/orb.rs`) is a sphere of 26 dots turning about every six seconds, in braille, 4 columns
  by 2 rows, in the engine's colour, beside the label and the first line (it stays: it is
  orcli's, Grok has none). Once anything else comes, one row: `◆ Thought for 2.5s ›`
  (French `◆ Réflexion : 2,5 s ›`), `◆` and the time `HINT`, the word bold `HINT`, timed from its
  first delta to the first item after it, with its tenth under ten seconds. Codex reasons
  (`Reasoning…`, `Reasoned for 2.5s`, `Raisonnement`); the others think. A reasoning committed
  without deltas says no time. `ctrl+o` or a click on its row opens it (`›` becomes `▾`) on its
  whole text, in `MUTED` italic behind a `│` in `FAINT`. An engine that sends no reasoning shows
  none.
- **Task list** (Claude Code's `TodoWrite` and Codex's live checklist): a step `◆ tasks 1/3`, then one row a task under it,
  shown open or not: `✓` `GREEN` and the text `FAINT` crossed out once done, `▸` `STRONG` and what
  it says while under way in bold, `○` and the text `MUTED` still to do.
- **Steps** (tool calls), as Grok's, one row each: `◆ name target`, the name bold `STRONG`, its
  target in `MUTED` (a file an edit changes in `ORANGE`), all of it in `HINT` once a step that
  shows nothing more under its row (no command, no edit, nothing opened) is done, as Grok's
  `◆ Read calc.py`: its main argument, or for code the
  `title` the model gave the cell, else the line that says what the cell does: the comment it opens
  with, else its first statement past the imports and past the text of a long string, a command it
  runs shown as `$ git log -3`; cut with `…`. A cell of the harness's Python kernel (`run_code`)
  is named by that alone, bold `STRONG`, and says `python` before its duration: `◆ Lire la config
  python · 0.1s` (orcli #193), the tool's name being the harness's word, not the reader's;
  one with no code yet says `◆ python`. Its duration at the right edge in `FAINT` (from the
  call to its result, on the client's clock), a name alone cut before it. While it runs, the same row, `◆` in `VIOLET`: a step
  keeps one shape from its start to its end, as Claude Code's `● Bash(…)` and Codex's row in place
  (orcli #167), so that a call that ends does not flash; nothing of a step moves, the status
  line spins and counts its time. Once done, `◆` is `GREEN` for a command that
  succeeded (Grok's `Ran`), `TEXT` for an edit, `HINT` for any other step, `RED` for one that
  failed. Steps of one row follow each other with no
  blank row; a step that shows more than its row is parted from its neighbours by one. The tree of
  guides (`├─ └─ │`) and the icons of the kinds (`⌘ ▤ ✎ ⌕ ◍ ⑂`) were left out: Grok's `◆` says a
  step, its name says its kind. A Grok web step's name is bold `BLUE`. Code that calls a helper of
  the harness is a step named for it, with what it acts on: `skill operator-diagrams`, `write_file
  src/main.rs`, `grep fn main`. Code that searches the web or fetches pages
  (`orcharness.web_search("…")`, `.fetch(…)`) is a web step, named `web_search` with what it
  looks for or `fetch` with the hosts of its pages, and says what it brought back before its
  duration: `6 results · 20s`, `2 pages · 2.8s`.
  - *A command* (a shell, a `Bash`, code that runs) opened, or *any step that failed*, stands
    behind a `┃` on all its rows, as Grok's: `RED` once failed, `GREEN` once it succeeded; what it
    runs in `STRONG` there, as Grok's `Ran <title>`. A command that runs is not barred: it keeps
    the row it will have once done.
    Under its row: `$ command` (`$` `FAINT`, the command highlighted as
    shell, its next lines two columns in), or its code highlighted; then a blank row and its output
    in `STRONG` on `PANEL` across the row; then, once failed, a blank row and `exit code 1` in
    `RED` (French `code de sortie 1`) when its error or its output says one, else its error, else
    why in words (`refused`, `timed out`…). Closed, a failed command shows its first four lines of
    command and four rows of error; opened, all (up to 200 rows). An error longer than that
    loses its middle, never its end: its first row, `… +6 lines` in `HINT`, then its last rows,
    the last line whole (a traceback's exception says why the step failed), even when it alone
    takes more rows; with no middle left to cut, the error is shown whole, with no gap row.
  - *Long output*: its first two and its last three lines around `… +225 lines` (French `… +225
    lignes`) in `HINT` on `PANEL`. A click on that row, or `ctrl+shift+o` for the last visible
    step with hidden lines, shows its whole retained output. A web page keeps six lines at each
    end and its output within the reading column.
  - *An edit* (Claude Code's `old_string` and `new_string`, one or several, a file's `content`, a
    unified `diff` or `patch`, alone or for each of `changes`, a patch in Codex's format) shows its
    diff under its row, as Grok's, open or not: a blank row, then each line four columns in with
    its old and new line numbers where the edit gives them (a unified diff's hunks, a new file's
    lines), else its `+` or `-`, in `HINT` for a line kept, `GREEN` added, `RED` removed, then its
    code highlighted by the file's language, an added line on `DIFF_ADDED` and a removed one on
    `DIFF_REMOVED` to the right edge. Line numbers are never guessed: the strings of an edit do not
    say where in the file they are. Closed, its first twelve rows then `… +N lines` (a click shows
    all); opened, all, in the place of its input. Several files: each path in `ORANGE` above its
    rows.
  - Any other step opened shows its input on a labelled code panel (Python for `run_code`,
    highlighted), its output on `PANEL`, its error in `RED`. Opened, a search lists what it found,
    one row each (rank in `FAINT`, title, host in `LINK`). The sub-agents of a `delegate` call are
    rows under it, two columns in, each with its `◆` and its last step (`◆ Revue finished: …`);
    opened, every step of each. Sub-agents without a call of the turn gather under a `◆
    sub-agents` step of their own.
- **Session sub-agents** (`/agents`): a list of the current session's sub-agents with their
  name, engine, state and last step. Enter opens only that agent's steps and follows new
  activity. Arrows and page keys read earlier steps, End returns to the live tail, and Esc
  returns to the list. The `$` catalog still lists the skills and declared agents a prompt can name.
  When targeted interruptions are available, `ctrl+x` on a running agent in the list opens a
  confirmation naming it. Enter asks the harness to stop that agent, and the footer gives the
  harness's answer. The agent's existing finished step determines when its state changes.
- **Grouped steps**, as Grok's default density (*Tool density* `grouped`): two or more consecutive steps of one turn that
  succeeded or still run, and read, searched, listed, edited or ran a command, share one row (Grok waits for
  three; orcli folds from two so that a run never shrinks while it grows, orcli #169): `◈ Edited 2 files,
  explored 1 directory, 4 files, 2 searches, ran 1 command +16 -2 ›` (French `◈ Modifié 2
  fichiers, exploré 1 dossier, 4 fichiers, 2 recherches, lancé 1 commande +16 -2 ›`): `◈` in
  `HINT`, each verb bold `MUTED` and what it counts `MUTED`, the lines the edits added `GREEN` and
  removed `RED`, `›` `FAINT` (`▾` once open); the `◈` `VIOLET` while one of its steps runs. Click
  it or press `ctrl+o` to see the individual steps. A failed step, a web step, a shell the user
  ran, a task list and a delegation stay visible on their own and end the run.
- **Tool density** (`/density`, `/densité`), as Grok's `/density` in three levels (Grok has
  five): a modal `Tool density` (`Densité des outils`), each level with what it shows, the
  one in effect selected.
  - `Detailed` (`Détaillée`): every step on its own row, opened as `ctrl+o` or a click opens it
    (an edit's diff whole, a command's `$ command` and output): no `◈` row.
  - `Grouped` (`Groupée`, the default): as *Grouped steps* above.
  - `Compact` (`Compacte`): two or more consecutive steps that succeeded, of any kind, share
    one `◈` row, its counts as above plus `used 2 tools` (`utilisé 2 outils`) for a web step, a
    delegation or any other tool, and the `+16 -2` of the edits.
  In each, a step that failed stands alone and ends the run, as do a shell the user ran and a
  task list (their own state, which a count would hide); a step that still runs joins the run
  (a web step or a delegation only once done, their progress being their own rows). The choice applies at
  once: the whole conversation is drawn again, the steps clicked open or closed back to the
  level's default. Chosen in the list, it is written to `config.json` as `"density":
  "detailed" | "grouped" | "compact"` (the other keys kept, rewritten in alphabetical order; a
  file that does not parse is left as it is and the footer says why) and a toast says `Tool
  density: Compact`; a profile's `density` still wins at the next launch. Never written
  otherwise.
- **Keyboard focus on the conversation**, as Grok's scrollback focus: `Tab` on an empty
  composer with no menu, list or card open (`focus_conversation`, remappable; Tab keeps
  completing in a menu and switching tabs in `/status`) gives the focus to the conversation,
  on the last item whose top is on screen. The items are the user's messages, the answers,
  plans, reasonings, steps, a context compaction, and a group's `◈` row (its steps one by one
  once it is open). The focused one is framed one column outside the conversation, Grok's way:
  `┌` `┐` on the row above it, `└` `┘` on the row under it, `│` beside its rows, all in `FOCUS`;
  it is scrolled into view with its frame, from its top when taller than the screen. The
  composer dims (`composer_idle`, see *Composer*) and the footer says the focus's keys. `↑` `↓`
  (or `k` `j`, `focus_previous` `focus_next`) go from item to item and stop at either end;
  `Space` (`focus_prompt`), `Esc` or `Tab` again give the focus back to the composer, as does a click or
  any text typed (it goes to the composer); `Enter` opens the item: a message, an answer or a
  plan in the reader, a step, a reasoning, a compaction or a group opens or closes as a click
  on its row does. `Ctrl+l` (`focus_quote`, Grok's add to chat) puts the item in the draft as a
  quote, at its end on a line of its own: `> ` before each line of a message, an answer, a plan
  or a reasoning as written, of a step's name and target, of a group's row; the focus stays,
  a toast says `quoted in the draft`, and `ctrl+z` takes it back out. `ctrl+o`, the page keys,
  `ctrl+end`, `F3`, `ctrl+p` and `shift+tab` keep their work (the last three give the focus
  back first). A card or a question that comes gives the keys back to it; an item that goes
  (the conversation read again) passes the focus to the one before it.
- **Reader**, as Grok's message reader: a modal with rounded corners and no title, only `[✗]`,
  from under the first row down to the composer's middle row, three columns in from the screen's
  edges, with the message alone in it, two columns from its frame: an answer or a plan drawn as
  the conversation draws it, wrapped to the reader's width, a message in `STRONG`. Behind
  it, as Grok's: the first row in `FAINT`, the composer idle (*Composer*) with its sides and its
  bottom border showing under the reader, and the conversation through its margins (not the focus
  frame). Its keys are in the footer, as Grok's: the arrows,
  the page keys, `Home`, `End` and the wheel scroll; `/` (`reader_search`) searches it, case
  ignored, on a last row `/ query   2 of 5` under a rule (`no match`, `aucun résultat`), the
  matches on `SELECTION` and the current one in the selected style, `Enter` the next one,
  `Esc` ends the search; `w` (`reader_wrap`) stops wrapping long lines, cut at the edge, `←`
  `→` scrolling them, and back; `r` (`reader_raw`) shows the
  Markdown as written, and back; `Enter` quotes the whole message in the draft (as `Ctrl+l`)
  and gives the focus back to the composer; `Esc` or `[✗]` close it, the focus back on the
  item. Grok's filter (`f`) and selection (`v`) are left out: the mouse selects text.
- **Turn footer**, as Grok's: the last row of a turn, in `HINT`: `Worked for 1m 01s · 3 tools ·
  11.2k tokens · $0.02` (French `A travaillé 1 min 01 s · 3 outils · 11,2 k jetons · 0,02 $`):
  the turn's time, then, after `·`, the tools it called, the context of its last request and what
  the turn cost, as the activity says them (completed when the journal is read after it). A
  stopped turn: `Turn cancelled by user in 5.0s.` in `HINT` (French `Tour annulé par
  l’utilisateur en 5,0 s.`); a failed one: `Turn failed after 4s.` in `RED` (`Échec du tour
  après 4 s.`). It shows once the answer above it is revealed whole, never under text still
  being written (orcli #175).
- **Reading column**: answers and plans use the conversation's width, with space for the time
  when the journal has it. A user's message and a page a web step read keep their text within
  100 columns. Steps, their output and the turn's footer keep the conversation's width;
  a user's block spans it too.
- **Answer**: read as Markdown (`src/tui/markdown.rs`), its marks never shown. Its body in
  `TEXT`, the time it was written at the right of its first row (*Message times*). `**bold**`
  bold, `*italic*` italic, `~~struck~~` crossed out, a heading bold `HEADING` without its `#`. A
  list item after `•` (or its number) in `HINT`, as Grok's, what wraps hanging under its text, a nested item
  at its depth. A quote in `MUTED` behind a `│` in `FAINT`. A rule (`---`) as `─` in `FAINT`. A
  table as Grok's: a full grid in dim `HINT` (`┌┬┐`, `├┼┤` under the header and between two
  rows, `└┴┘`, a `│` between two columns), the header bold `TEXT`, each column as wide as its
  widest cell; the alignment of the rule row (`:-:`, `--:`) kept, a column of numbers on the right;
  too wide for the conversation, its widest columns narrow and their cells wrap. Under it, its
  footer: `◇ table   [Copy TSV]   [Copy CSV]   [Copy Markdown]` (French `◇ tableau   [Copier
  TSV]   [Copier CSV]   [Copier Markdown]`), `◇ table` in `FAINT`, the buttons in `HINT`, the last
  ones left out when the row is too narrow (Grok's `[Copy HTML]` is not offered). A click on a
  button copies the table, as tab- or comma-separated cells as they read (a cell with a comma or a
  quote quoted) or as it was written, through the same terminal channel as a selection, and the
  footer says `copied`. A mark without its pair stays as text, so text being written never loses
  characters.
- **Copy an answer** (`/copy`, `/copier`): sends the last finished answer's original Markdown
  to the clipboard through the same terminal channel as a mouse selection. With fenced code,
  `Copy to clipboard` offers `whole answer` first and then one choice per block, with its language
  and first line. Enter copies the chosen Markdown or bare code, and Esc closes the list.
  Until an answer has finished, the dialog says `no answer to copy` (`aucune réponse à copier`).
- **Export a session** (`/export`, `/exporter`): writes the daemon's transcript as Markdown
  with user messages, answers, plans and one line per step with its title and state.
  `--json` writes the transcript data as JSON. The default name is the session ID with
  `.md` or `.json` in the session folder. Give a path to choose its location, with
  quotes around a path containing spaces. An existing file needs `--force`. The footer
  gives the path written or the reason the export failed.
- **Links** of an answer: `[label](address)` is its label in `LINK` underlined, as Grok's, then
  its number ` [1]` in `FAINT`; the addresses come under the answer after a blank row, one a row,
  `[1] https://host/path` with the host in `LINK` underlined and the rest `FAINT`. An address is whole when the conversation is wide
  enough (the terminal then opens it on its own click), cut with `…` otherwise. The same address has
  one number; an address that is its own label is just `LINK`.
- **Opening a link**: orcli captures the mouse, so it does what the terminal would. The mouse over
  a link (a label and its number, an address under the answer, a result of an opened web search from
  its title to its host) underlines all of it and the footer says `ctrl+click opens <address>` in `LINK`;
  a click with ctrl held opens the page in the system's browser and the footer says `opened
  <address>`. Only `http` and `https` addresses open. The mouse moving redraws the screen only when
  it comes over a link or leaves one.
- **Code block** of an answer, as Grok's: its code on `PANEL` without a frame, a label or a
  margin row, from the indent across 100 columns when space permits, wider to fit longer code
  within the conversation, highlighted by its fence's language (syntect, the grammars `bat`
  uses, orcli's Tokyo Night theme of *Colours*; TypeScript and JSX read as JavaScript). An
  unknown language is plain `TEXT`. A row too long goes on under its indentation, not at the
  left edge (Grok wraps at column 0 and loses it). Under it, its footer: `◇ python   [Copy]`
  (French `[Copier]`), `◇ python` in `FAINT` (`◇ code` without a language), `[Copy]` in `HINT`;
  a click copies the bare code and the footer says `copied`; `/copy` stays for the keyboard. A
  block still being written is drawn as far as it goes. `inline code` in prose is bold
  `INLINE_CODE` on the canvas, without its backticks or a background.
- **Permission card**, as Grok's approval: replaces the composer; a `SURFACE` panel with a `┃` bar
  in `TEXT` on its left, its rows two columns after it, a blank row above and under them. Its
  question is what the request does, as Grok's: `›  Run pytest, then check` (`›` `HINT`, the
  summary the harness gives bold italic `TEXT`, `(2 waiting)` in `MUTED`; `Permission requested:
  <tool>` without a summary), then right under it what it runs, alone: a shell's command (a
  string, or its words joined) highlighted as shell, a cell's code as its language (Python when
  it names none), any other input as JSON in `TEXT`, on `SURFACE`: the first line behind `│`, the
  next ones behind `┆`, and `·` where a line too long for the card goes on (the bars `HINT`).
  A one-time host command shows its argument list as a shell command with argument boundaries
  preserved, followed by separate rows for its working directory and reason.
  Then a blank row and the answers the daemon offers, one radio row each,
  numbered from 1 without a gap (Grok skips some numbers; orcli does not): `1 (●) Allow (y)`
  chosen in the selected style to both edges, `2 (○) Whole turn (t)` otherwise (the digit `TEXT`,
  `(○)` `HINT`, the label `STRONG`; a refusal not chosen all `HINT`, as Grok's `No, reject`). A digit chooses and answers at once; the letter after each
  label still does, and `↑` `↓` `tab` move, `enter` answers the chosen one, `esc` denies. An
  answer waits 600 ms after the card came and after the key before it: letters typed in a
  burst, meant for the composer, never answer a card that appeared under them (`↑` `↓` `tab`
  still move). The card stays until the harness took the answer; on an error it can be
  answered again. The
  rule a harness proposes (`Always for this project: <tool> on <server> (p)`) is the last
  numbered row, as Grok's `Always allow`; no answer of the daemon goes without a digit (Grok's
  `always-approve` row has none: orcli's daemon offers no such answer, and `--yolo` is a mode
  asked before the session, never an answer here). Its keys are the footer's, as Grok's: `1–4:answer  │
  Tab:next option  │  Ctrl+n:deny with a note  │  p:this project  │  Ctrl+f:details  │
  Esc:deny`, each only when it works here; those that do not fit the row go from the last.
  The input preview takes up to eight wrapped rows. When the harness offers the full payload,
  a cut preview says `┆ … ctrl+f full details`. The details box scrolls like Diagnosis, highlights
  code with the answer's palette and labels a payload the harness had to truncate. Esc returns
  to the same selected answer.
  When the harness provides a write preview, the destination and the diff take the
  input's place above the answers, drawn as the conversation draws an edit (*Steps*), as Grok's:
  no `---`, `+++` or `@@` rows, the hunks' old and new line numbers in `GREEN`, `RED` or `HINT`
  instead of the signs, the code highlighted by the path's language, an added or removed line on
  its background to two columns from the card's edge. Binary files and unavailable diffs have their
  own labels. The details box holds the complete available diff and the original input.
  When denial notes are available, `ctrl+n` opens a single line titled
  `Tell the model why`. Enter sends the refusal with that note, Esc returns to the card,
  and `n` still refuses immediately without a note.
  A rule proposed by the harness adds `Always for this project` with the exact tool and server.
  Select it, press its digit or `p` to approve the request and save that rule.
- **Selected row**: bold `STRONG` text on `SELECTED_BG`, a neutral grey, as Grok's; in a menu
  against the composer, from its `❯` on.
- **Spinner**: Grok's six-dot braille wheel (`⠋⠙⠹⠸⠼⠴⠦⠧`) in `TEXT`, one frame per 250 ms tick,
  before what the turn does (*Status line*). Each frame is one synchronized update (mode 2026), so the cursor never shows on its way.
  With `"reduced_motion": true`, `NO_MOTION`, `ORCLI_SCREEN_READER` or `SCREEN_READER` set,
  the indicators are static and streamed text appears as soon as it arrives.

## Icon

The opening screen shows Bloub (Jérémy Perret, MIT, `assets/bloub-LICENSE`) at rest: its round body,
its two eyes cut out of it, looking around at random and blinking now and then. Its colours are Bloub's
own, not the palette above: a cream body (`#F9F9F9`) on the dark canvas and an ink one (`#0A0A0C`) on the
light one, as Bloub's icon does. No rings, no other state.

- `assets/bloub.bin`: frames on a 24 × 24 pixel grid, for each of the two palettes: the head turned to
  each look of a grid (7 yaws by 5 pitches), its eyes open, half shut and shut. `tools/bloub/render.ts`
  makes it from Bloub's own engine (its `idle` state), at a pinned commit: change the script and run it
  again, never the file. orcli embeds the file and draws it with `▀`/`▄`, two pixels a cell
  (`src/tui/icon.rs`); an empty pixel shows the canvas.
- Bloub holds a look 1.8 s, turns its eyes to another one drawn at random in 0.3 s, and blinks in one
  hold out of three. The opening screen redraws every 50 ms for it, and only then. With reduced motion,
  its eyes stay open, straight ahead.
