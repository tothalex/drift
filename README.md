# drift

A terminal UI for reviewing your working changes like a pull request:
everything that differs from the base branch — committed or not — in one
view. **[tothalex.github.io/drift](https://tothalex.github.io/drift/)**

![launching drift in a repository with working changes](assets/launch.gif)

The comparison point is `git merge-base <base> HEAD`, diffed against the
working tree, so committed work, uncommitted edits, and untracked files
all show up together. The base branch is auto-detected (`origin/HEAD`,
then `main`, then `master`; an orphan branch that shares no history with
it falls back to its own upstream), and can be switched from inside the
app.

The same UI also opens real pull requests: browse the repo's open
GitHub PRs or GitLab MRs, read the discussion, reply to review threads,
comment on lines, resolve, delete — without leaving the terminal. See
[Pull requests](#pull-requests).

## Install

**macOS / Linux**

```sh
curl -fsSL https://tothalex.github.io/drift/install.sh | sh
```

Prebuilt binaries (x86_64/aarch64) land in `~/.local/bin` (override with
`DRIFT_INSTALL_DIR`). The Linux binaries link against glibc (2.17+,
so any distro from the last decade) — language plugins are loaded with
`dlopen`, which a static binary cannot do. On musl-based distros
(Alpine, etc.), install with cargo instead (below).

**Cargo**

```sh
cargo install drift-tui    # installs the `drift` binary
```

Builds from source on your machine (Rust 1.96+). On musl distros a
native build links musl dynamically, so language plugins work; with a
rustup musl toolchain add `RUSTFLAGS="-C target-feature=-crt_static"`.

**Windows (experimental)**

Grab `drift-windows-x86_64.zip` from the
[latest release](https://github.com/tothalex/drift/releases/latest) and
unzip it. Then, from PowerShell in the folder containing `drift.exe`, move
it somewhere permanent and add that folder to your user `PATH`:

```powershell
New-Item -ItemType Directory -Force "$env:LOCALAPPDATA\Programs\drift" | Out-Null
Move-Item drift.exe "$env:LOCALAPPDATA\Programs\drift\"
[Environment]::SetEnvironmentVariable("Path",
  [Environment]::GetEnvironmentVariable("Path", "User") + ";$env:LOCALAPPDATA\Programs\drift", "User")
```

Open a new terminal and `drift` is available. (Alternatively: Start menu →
"Edit environment variables for your account" → edit `Path` → add the
folder there.) Windows Terminal is recommended. Windows support is new —
if something misbehaves, please
[open an issue](https://github.com/tothalex/drift/issues).

Or build from source on any platform: see [Build](#build).

**Updating**

```sh
drift update           # install the latest release in place
drift update --check   # just report whether one exists
```

Both print the changelog for everything between your version and the
latest, so you see what you're getting before it installs.

drift also checks GitHub for a newer release on launch (at most once a
day) and mentions it in the status bar; disable with `check = false`
under `[update]` in the config. The self-update replaces the running
binary only — installs managed by cargo or homebrew are refused with
the right command instead. If highlighting breaks after an update,
rebuild the grammar plugins: `drift lang build`.

## Usage

```sh
drift              # review the current repo
drift --base dev   # compare against a different base
drift ~/some/repo  # review another repository
drift --pr 123     # open pull request #123 right away
drift doctor       # check the CLIs drift drives: versions, auth
```

## The diff view

The primary view is your own working changes — everything since the
base branch, kept live as you edit:

- Changes are shown inside their enclosing code block (function, class,
  if, …) resolved with tree-sitter, not as bare hunks; the scope can be
  widened and narrowed with `[` and `]`. Other files fall back to plain
  hunks.
- Press `w` to peek the block under the cursor as it reads now: the
  code pane switches to the new side only — no deletions — with new
  lines accented so the change stays findable, and the cursor still on
  the line you pressed it. `[` and `]` walk the enclosing blocks
  outward and back in; `w` again (or Esc) returns to the diff.
- Changed lines are marked by gutter accents and word-level emphasis on
  the exact edit.
- Long lines wrap at the pane edge (vim-style, hanging behind the
  gutter) instead of clipping. Wrapping is display-only: motions,
  visual mode, yanks and send-to-agent all stay on real lines. A line
  longer than the whole pane can show stops there, with a count of
  what's left (`… +87,046 bytes`).
- Huge files wait for you instead of holding up the review: a file
  over 16 MB, a diff past 20,000 lines, or a file that looks minified
  (a line over 20,000 bytes among lines averaging over 500) shows a
  one-line note in place of its diff, and `o` loads it anyway. A
  source over 1 MB, or one whose parse takes longer than half a
  second, falls back to plain hunks.
- Comment-only lines render as prose with `TODO`/`FIXME` tags accented;
  unchanged comment blocks can be folded to a one-line summary.
- Two-pane focus: `h` aims the cursor keys at the file tree, `l` at the
  code view (the lit-up header shows which; clicking a pane focuses it
  too). `H`/`L` step between files, skipping ones checked off and
  generated ones.
- Each pane keeps its own `/` search with match highlighting; `n`/`N`
  cycle the focused pane's matches — and in an unsearched code view
  they hop between the changes themselves, so large files navigate by
  edit, not by scrolling.
- File tree with review progress: check files off as you go, navigation
  skips what's done. A check remembers the version it was made
  against: when the file changes after it — an agent edits a file you
  already reviewed — the check drops and the file is marked `↻` until
  you check it again. Only real changes count: saving identical
  content, or switching review scope, keeps the check. A name clipped
  by a narrow pane shows its full path in a tooltip under the cursor.
- The tree groups the changes by what each file is: **code** first,
  then **tests**, **docs**, **config**, **dependencies** (manifests),
  and **generated** output last — each group a collapsible header over
  its own directory tree, showing how much of it is reviewed (`2/5`).
  The rules go by path alone, so they work for any language, and a
  changeset of a single kind keeps the plain tree. `f` switches to the
  plain directory tree and back, the cursor staying on its file; `[tree] layout = "directories"` starts there instead (see
  [Configuration](#configuration)).
- Generated files — lockfiles (`Cargo.lock`, `package-lock.json`,
  `go.sum`, …), minified bundles, protobuf and `*.generated.*` output —
  recede in the tree, navigation steps over them (a review never opens
  on one), and they don't count toward review progress; they're still a
  `j`/`k` away. The repository has the final say through
  `.gitattributes`: `linguist-generated` marks more files,
  `-linguist-generated` opts one back in.
- Vim-style keys (counts, `g`/`G`, visual mode, yank) and full mouse
  support (wheel per pane, click to place the cursor, drag-to-copy,
  pane resize).
- Live reload: the working tree is watched, so edits made outside the
  app — your editor, an AI agent, a `git commit` — appear as they land,
  without losing your cursor or scroll position. Gitignored paths
  (build artifacts) never trigger a refresh.
- Press `e` to open the file in your editor at the cursor's line
  (neovim by default, configurable — see below); edits show up in the
  diff the moment you save.
- The review board: press `b` for every worktree — and every branch —
  of the repo, with what each one holds, how long ago it moved, and
  which agent is working in it. See
  [The review board](#the-review-board).
- Review scopes: narrow to committed work only (HEAD against the base),
  to uncommitted changes only (the working copy against HEAD — what
  `git status` reports), or to one commit — or keep everything at once.
  `B` picks a scope on the current worktree without going through the
  board. One commit opens on its message: a `# commit message` entry
  pinned above its files carries the full message, author, and date,
  and the status bar shows its subject.
- Nothing slow runs on the keys: views are computed on background
  threads, the files around the tree cursor ahead of time, so stepping
  through a review lands on finished ones however large the
  changeset. A view that takes longer than a moment says `loading…`
  and arrives when it's done. Scanning the working tree works the same
  way — at launch, on `r`, and when you switch scope, base or worktree
  — so drift opens at once on a repository of any size.

Press `?` inside the app for all keybindings.

## Syntax & themes

Highlighting ships with the One Dark Pro palette. Every color is
configurable — UI accents and the full syntax palette alike, with
per-language overrides, and a custom theme is a single TOML file next
to the config. See [Configuration](#configuration).

Languages install on demand (see [Languages](#languages)): no grammar
is compiled into drift itself. Files without an installed language
still review fine — they show as plain hunks without colors or block
scoping.

## Languages

Every language is a plugin: a tree-sitter grammar fetched and compiled
on your machine, plus a highlight query. The first time drift shows a
file whose language is available but not installed, it offers it right
there — press `y` and keep reviewing while the grammar builds in the
background; highlighting and block scoping appear in place when it's
ready. `n` declines for the session.

The same works from the command line:

```sh
drift lang install rust      # curated: bash, c, cpp, csharp, css, dockerfile,
                             #   go, html, java, javascript, json, lua, markdown,
                             #   php, python, ruby, rust, toml, tsx, typescript,
                             #   yaml
drift lang install https://github.com/tree-sitter-grammars/tree-sitter-zig
drift lang list              # installed and installable
drift lang build             # rebuild all grammars (after a drift upgrade)
drift lang remove rust
```

Installing needs `git` and a C compiler — the only place drift uses
a compiler (and, besides the pull-request fetch prompt, `git`). A
plugin lives in `~/.config/drift/languages/<name>/`:

- `language.toml` — the manifest: language name, file extensions, the
  grammar repo pinned to a commit, and `block_kinds`, the grammar's
  node kinds that count as reviewable blocks (what `[`/`]` widen to);
- `highlights.scm` — the tree-sitter highlight query, yours to edit.
  For the languages drift curates deeply (rust, typescript, tsx,
  javascript, python, go) the installed file is drift's full query
  stack: the grammar's bundled queries *plus* hand-tuned supplements
  that close the gaps against editor-grade highlighting. Other
  languages get the grammar repo's bundled query.
- `injections.scm` (optional) — embedded-language regions, tree-sitter
  style: html ships one, so `<style>` and `<script>` bodies highlight
  with the css / javascript grammars when those are installed too.

Compiled grammars are cached in `~/.cache/drift/grammars/`, and
`[theme.<name>]` sections theme any installed language.

Curated entries are complete, tested manifests (and query stacks)
checked into this repo's [`languages/`](languages/) directory — adding
one to the registry is a one-file PR. URL installs scaffold the
manifest and point out what only a human can fill in (chiefly
`block_kinds`; `drift lang build` flags node kinds the grammar doesn't
have). Note that grammars are native code compiled into a library
drift loads — install only grammars you trust.

## The review board

Press `b` (or click the comparison in the status bar) for the board:
every worktree of the repo on one list, most recently active first —
what each one holds (`+2 ~1`: two commits, one file changed on top of
them), how long ago it moved, and, when drift runs inside
[herdr](https://herdr.dev), the agent working in it and whether it is
busy.

![the review board: worktrees, branches, and drilling into one](assets/board.gif)

- **Two axes, one panel.** `b` again flips between the repo's
  worktrees — live working copies, uncommitted work included — and its
  branches, each reviewed at its tip whether or not anything has it
  checked out. No checkout and no stash: a branch is read where drift
  already sits, so only committed work is in scope. Each axis keeps its
  own place, and `[board] first = "branches"` opens on that one.
- **Drill in without leaving the panel.** `l` — or Enter, which is the
  same key here — opens a row into its scopes and commits and closes it
  again (`h` closes it from anywhere inside); on a scope or commit line
  it selects. So "what is the agent in `receipt-lines` writing right
  now" is `l` on the row, then `l` on its **uncommitted** line, and
  reviewing the whole of it is the **all changes** line at the top of
  the row — **all commits**, on a branch, which is committed work
  already.
- **The columns fit what is in them.** Names and branches widen to
  their longest entry, an expanded row widens the panel to fit the
  commit summaries it holds — up to the share of the terminal
  `[picker]` allows (80% by default). Anything still too long — a
  runaway subject, a deeply nested branch — shows in full in a tooltip
  under the cursor, the same answer the file tree gives a clipped name.
- **It reopens where you left it** — the same rows open, the cursor on
  the line you picked — so bouncing between two worktrees costs one key
  each way.
- **The agent column follows the work, not the pane.** An agent shows
  on the worktree its latest turn changed: a Claude session that moved
  into a `.claude/worktrees/` checkout, or one that never left the main
  checkout but edits another by path, shows on the row it is writing
  to — not on the one its pane was started from. Subagents and workflow
  agents count toward the session that launched them, and several
  agents in one worktree show as the busiest plus a count
  (`● claude working +1`). herdr only: it is the one backend that
  reports the session id that makes the difference knowable.
- **Navigates like the panes.** `j`/`k` take counts (`5j`), `g`/`G`
  jump to the first and last line (`12G` goes to line 12), and `/`
  searches the rows on screen — live as you type, with `n`/`N` stepping
  the matches.
- Base branch and pull requests are actions at the foot of the same
  board, so the whole "what am I reviewing?" question has one key.

## Pull requests

drift doubles as a PR review tool. Press `p` (or run `drift --pr 123`)
to list the repository's open pull requests (GitHub) or merge requests
(GitLab) and open one — the same file tree, block-scoped diffs, review
progress, and search as the primary view, with the whole review
conversation in place:

![reviewing a pull request with an inline thread](assets/pr.gif)

- Inline review threads sit under the exact diff lines they were written
  on, with their resolved/unresolved state; `T` folds a thread down to
  its head line. Threads that no longer match the current diff stay
  reachable instead of disappearing.
- A virtual `# conversation` entry pinned at the top of the tree holds
  the PR description, the PR-level discussion, and those outdated
  threads.
- Comment anywhere: `a` on a diff line starts a new inline thread, `a`
  on a thread's `[a] reply` row answers that thread, and `A` writes a
  PR-level comment from wherever you are.
- Comments are composed in a small in-app box — `enter` posts,
  `shift+enter` (or `alt+enter` in terminals without the kitty keyboard
  protocol) adds a line, `esc` cancels; the box's footer shows the keys
  that work in your terminal. While a comment posts, a spinner marks
  the exact row it will land on.
- On comment rows `r` toggles the thread resolved/unresolved and `d`
  (pressed twice, with the author named in the confirmation) deletes
  your comment — the `[r]`/`[d]` hints under each thread advertise
  them; elsewhere both keys keep their global meanings.
- `r` refetches the open pull request without losing your place; `p`
  (or clicking the `#N` status segment) returns to the list, where the
  first row leads back to your local changes.
- Checking a file off with `x` ticks it as **viewed** on GitHub, and the
  ticks already on the PR come back as checks when you open it — so the
  progress you make in the terminal is the progress your teammates see,
  and picking a review back up on another machine keeps your place. The
  tick is sent in the background; `x` never waits on the network, and a
  refusal puts the check back and says why. A file GitHub marked
  *dismissed* — viewed, then changed underneath you — comes back
  unchecked for a second look. Turn it off with `--no-viewed-sync` or
  `viewed_sync = false`. GitLab has no such API, so there the checks
  stay local to your session.
- When the PR's commits exist locally, diffs get full syntax
  highlighting and block scoping. When they don't, drift offers to fetch
  them: `y` runs `git fetch origin pull/<n>/head` (GitLab:
  `merge-requests/<n>/head`) in the background — objects only, no branch
  or worktree changes — and the views fill in when it lands; `n` keeps
  the plain hunk view for that PR. Nothing is fetched without asking,
  and the fetch never prompts for credentials in drift's terminal (ssh
  runs in batch mode unless you configured your own ssh command).
- Large pull requests open too: past GitHub's size limit for a whole
  diff, drift loads it file by file. A single file the forge leaves out
  as too large (GitHub and GitLab both do, for big lockfiles and
  generated code) says so in place of its diff, rather than passing
  for unchanged.

drift talks to the forge through the official CLIs — [`gh`] for GitHub,
[`glab`] for GitLab — so install the one for your forge and run its
`auth login` once. That's also what makes GitHub Enterprise and
self-managed GitLab work: authenticate the CLI against your host
(`gh auth login --hostname git.corp.example`) and drift picks the forge
from the repo's `origin` remote. If your hostname names neither
"github" nor "gitlab", set it explicitly in the config:

```toml
[forge]
kind = "gitlab"          # or "github"
# gh = "/path/to/gh"     # binary overrides, if not on PATH
# glab = "/path/to/glab"
# viewed_sync = true     # x also ticks the file viewed on GitHub
```

[`gh`]: https://cli.github.com
[`glab`]: https://gitlab.com/gitlab-org/cli

## Send to an AI agent

Reviewing often turns into asking: *why is this here? explain this.
refactor that.* Press `s` on a line — or on a visual-mode selection —
to hand it to an AI agent CLI running in a sibling pane. A small box
takes your instruction; `enter` delivers a ready prompt into the
agent's input: the instruction, the full `path:lines` location, and
the selected code fenced below it. A selection that covers a change is
sent unified-diff style — `-` old lines, `+` new lines — so the agent
sees exactly what changed; unchanged code goes plain.

![sending a selection from drift to Claude Code](assets/agent.gif)

The same flow with drift and the agent living in panes of a [herdr]
session — there drift also sees each agent's live idle/working state:

![sending a selection from drift to a claude agent pane in herdr](assets/agent-herdr.gif)

This works through [herdr], a terminal workspace manager for AI coding
agents — or through plain tmux, [cmux], or [Rex]. In herdr, drift finds
every agent pane automatically, with its live idle/working state. In
tmux, cmux and Rex, agent panes are recognized by their running process
(claude, codex, aider, …) with the same closest-first targeting. tmux
and cmux cannot say whether an agent is idle or working; Rex can, for
agents that report their state to it — Claude Code does. Auto-detection
takes the innermost session drift runs inside — herdr or tmux ahead of
the cmux surface or Rex terminal holding them — and `backend = "tmux"`
forces one from anywhere (cmux excepted: its socket answers only its own
surfaces unless you widen `socketControlMode`). An agent split in
drift's own tab wins outright — the drift-beside-claude layout never
shows a picker. Otherwise one agent pane and the prompt goes straight
there; several and a picker asks (closest first, each row saying where
its agent is — "this tab", or its workspace and tab names, in Rex its
session and working directory — and preselecting the last one used).
Inside the compose box `↑`/`↓` re-aim the prompt at another session at
any point — the title follows. The choice sticks: once a prompt has gone
to a session, later sends aim there directly until that pane goes away.
The `[agent]` config section can pin a target for good:

```toml
[agent]
# backend = "auto"    # auto | herdr | tmux | cmux | rex | off — naming one
#                     # forces it from outside that session too
# target = "claude"   # pin an agent name or pane id; empty = auto-pick
# submit = true       # false: stage the prompt in the agent's input
#                     # without pressing enter, to edit it there first
#                     # (cmux has no staging — it always submits)
# template = "{input}\n\n{file}:{lines}\n```\n{code}\n```"
#                     # {file} is the absolute path; {relfile} the
#                     # repo-relative one, {start}/{end} bare numbers
```

drift never talks to a model itself — the prompt lands in the agent you
already have open, with its context, session, and subscription. Other
multiplexers (WezTerm, kitty) can plug into the same seam later.

drift drives these sessions through their own CLIs. herdr must be
**0.7.5 or newer** (older releases predate the pane commands drift
sends through); gh, glab, and tmux need no particular version. When a
send or PR call fails oddly, `drift doctor` says which external CLI is
missing, too old, or unauthenticated — its output is the first thing
to paste into a bug report.

[herdr]: https://herdr.dev
[cmux]: https://cmux.com
[Rex]: https://www.superlogical.com/rex

## Configuration

Every keybinding and color is configurable via
`~/.config/drift/config.toml` (respects `$XDG_CONFIG_HOME`). Generate the
documented default file with:

```sh
drift --init-config
```

Keys take single characters, named keys (`enter`, `space`, `tab`, arrows,
`pageup`/`pagedown`, `home`/`end`), optionally prefixed `ctrl-`; listing
an action replaces all of its default keys. Colors take ANSI names,
256-color indexes, or hex values — including the full syntax palette,
and a `[theme.<lang>]` section (naming any installed or curated
language — rust, typescript, go, …) overrides any syntax color for
that language only. A top-level `base = "…"` sets the default
comparison branch. With a [Nerd Font](https://www.nerdfonts.com)
terminal, `icons = true` (or `--icons` for one session) adds
per-language file icons and folder glyphs to the tree, an icon per
review group, and icons for the pinned conversation and commit entries
— opt-in, because drift can't detect the terminal's font.

Colors layer in three steps: a base colorscheme, then `[theme]` /
`[theme.<lang>]` overrides on top. The built-in colorscheme is
`onedark`; a custom one is a file next to the config:

```toml
# ~/.config/drift/config.toml
colorscheme = "mytheme"

# ~/.config/drift/themes/mytheme.toml — same keys as [theme]; missing
# keys keep the built-in defaults
keyword = "#fb4934"
string = "#b8bb26"

[rust]
bracket = "#fe8019"
```

The file tree starts grouped by kind (code, tests, docs, config,
dependencies, generated); `f` flips to plain directories and back.
To start in directories:

```toml
[tree]
layout = "directories"   # or "groups", the default
```

Picker panels — the review board and the lists it chains into — are
sized by what they hold, up to a share of the terminal:

```toml
[picker]
width = "80%"     # ceilings, not fixed sizes
height = "80%"
```

Raise them and a wide terminal shows long branch names and commit
summaries in full rather than clipping them to a tooltip; lower them to
keep the panel off most of the screen. Percentages between 10% and
100%, written `"80%"` or `80`.

The editor is a top-level `editor = "…"` command; `{file}` and `{line}`
are substituted, and the file path is appended when `{file}` is absent:

```toml
editor = "nvim +{line}"           # the default
# editor = "code -g {file}:{line}"
# editor = "subl {file}:{line}"
```

## Build

```sh
cargo build --release   # binary at target/release/drift
cargo test
```

Git repositories are read natively (via gitoxide) — the `git` binary is
not required to review. Only `drift lang install`/`build` shell out to
`git` and a C compiler, to fetch and compile grammar plugins — and the
pull-request view's fetch prompt, to `git fetch` a PR's commits when you
accept it.
