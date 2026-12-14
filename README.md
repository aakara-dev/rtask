# rtask

Local terminal task list with Markdown notes. One Rust binary and one SQLite
file: no daemon, no account, no network. Run with no arguments to open the TUI;
subcommands work from scripts and the shell.

```text
$ rtask add Fix deploy '#work' '!1' @fri
added 1 󰄱  Fix deploy  #work   in 4d
```

- Data: `~/.local/share/rtask/tasks.db` (the same path on macOS and Linux)
- Notes open in `$EDITOR` (falls back to `nvim`, then `vi`)
- Icons need a [Nerd Font](https://www.nerdfonts.com/) in your terminal
- Colour is turned off when output is piped or `NO_COLOR` is set

---

## Install on a new machine

### 1. Prerequisites

| Need | Why | Check |
|---|---|---|
| Rust 1.85+ (edition 2024) | builds the binary | `rustc --version` |
| A C compiler | SQLite is compiled in (`rusqlite` `bundled`) | `cc --version` |
| A Nerd Font | status and priority icons | glyphs render, not boxes |

```bash
# macOS
xcode-select --install                 # C compiler
brew install rust                      # or: curl https://sh.rustup.rs -sSf | sh

# Debian / Ubuntu
sudo apt install build-essential
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

### 2. Build and install

```bash
git clone <repo-url> rtask && cd rtask
cargo install --path . --locked        # puts `rtask` in ~/.cargo/bin
rtask --version                        # expected: rtask 0.1.0
```

Make sure `~/.cargo/bin` is on your `PATH`. Rustup adds it for you; with a
Homebrew Rust, add `export PATH="$HOME/.cargo/bin:$PATH"` to `~/.zshrc`.

### 3. Shell integration (zsh)

```bash
echo 'eval "$(rtask init zsh)"' >> ~/.zshrc
exec zsh
```

This adds:

| Command | Runs |
|---|---|
| `rtask` | open the TUI |
| `rtask 12 [13 …]` | `rtask show 12 …` (a bare id shows the task, it never deletes it) |
| `ta …` | `rtask add …` |
| `tm …` | `rtask mod …` |
| `tl …` | `rtask list …` |
| `tn …` | `rtask note …` |
| `tu` | `rtask undo` |

### 4. Bring your tasks along (optional)

The database is one file. If rtask was killed mid-run a write-ahead log
(`tasks.db-wal`) may be left next to it; fold it in before copying:

```bash
# on the old machine, with rtask closed
sqlite3 ~/.local/share/rtask/tasks.db 'PRAGMA wal_checkpoint(TRUNCATE);'
scp ~/.local/share/rtask/tasks.db newhost:~/.local/share/rtask/
```

The same command is a safe way to back up: checkpoint, then copy `tasks.db`.

---

## Usage

### Command line

```bash
rtask add Renew passport -p personal -d 2027-01-15
rtask add Fix deploy '#work' '!1' @fri      # inline: #project, !1..!3, @due
rtask list                                  # pending tasks (alias: ls)
rtask list --all -p work                    # include done, one project
rtask show 12 13                            # details + notes
rtask done 12 13                            # mark done (already done: left alone)
rtask reopen 12                             # mark not done (alias: undone)
rtask del 12                                # alias: rm
rtask undo                                  # revert the last change; repeat to go further
```

### Undo

Every change can be undone: add, modify, priority, notes, done/reopen and
delete. `rtask undo` reverts the whole of the last command, so after
`rtask done 3 4 5` one `undo` reopens all three. In the TUI, `u` undoes one
action at a time. The CLI and the TUI share one undo history (stored in the
database, the last 200 steps), so `u` in the TUI can undo a command you ran in
the shell, and the other way round. Commands that change nothing (`done` on a
finished task) add nothing to undo.

### JSON output

`list` and `show` take `--json` and print an array of objects:

```json
[
  {"id":12,"title":"Fix deploy","project":"work","priority":1,"done":false,"due":"2026-12-18","due_in":4,"notes":"","created_at":"2026-12-14T07:58:12Z","updated_at":"2026-12-14T07:58:12Z"}
]
```

`created_at` / `updated_at` are UTC; `due` is a local date and `due_in` the days
until it (negative when overdue, `null` without a due date).

```bash
rtask list --json | jq -r '.[] | select(.due_in != null and .due_in < 0) | .title'   # overdue
rtask list --json | jq 'group_by(.project) | map({(.[0].project): length}) | add'     # count per project
rtask list --json | jq -r '.[] | "\(.id)\t\(.title)"' | fzf | cut -f1 | xargs rtask done
```

Quote `'#work'` and `'!1'` in zsh: `#` starts a comment when
`interactive_comments` is on, and `!` triggers history expansion.

**Priority:** `1` high, `2` medium (default), `3` low.

**Due dates:** `YYYY-MM-DD`, `today`/`tod`, `tomorrow`/`tom`, `+3` or `+3d`,
`+2w`, `+1m`, or a weekday (`fri`, `friday`; always the next one, never today).
`none` clears it.

### Editing tasks

| What | CLI | TUI |
|---|---|---|
| Title | `rtask mod 12 -t "New title"` | `m`, then the Title field |
| Project | `rtask mod 12 -p work` | `m`, Project |
| Priority | `rtask mod 12 -P 1` | `1` `2` `3` on the selected task |
| Due date | `rtask mod 12 -d +3d` (`-d none` clears) | `m`, Due (shows the resolved date) |
| Notes (Markdown) | `rtask note 12` | `e` or `i` |
| Done / reopen | `rtask done 12` / `rtask reopen 12` | `Space` or `Enter` (toggles) |
| Delete | `rtask del 12` | `dd` or `x`, then `y` |
| Undo | `rtask undo` | `u` |

In the modify dialog, `Tab`/`↓` and `Shift-Tab`/`↑` move between fields,
`Enter` saves and `Esc` cancels. Several flags can go in one `mod`:
`rtask mod 12 -p work -P 1 -d fri`.

**Choosing the editor:** set `EDITOR`, with arguments if it needs them:

```bash
export EDITOR=nvim          # default if unset
export EDITOR="code -w"     # GUI editors must wait for the file to close
```

Quit the editor with an error (`:cq` in vim) to throw away your changes.

### TUI keys

Press `?` in the TUI for this list.

| Key | Action |
|---|---|
| `j`/`k`, `↓`/`↑` | move |
| `g` / `G` | top / bottom |
| `Ctrl-d` / `Ctrl-u` | half page down / up |
| `a` | add (accepts `#project !1 @fri`) |
| `m` | modify title / project / priority / due |
| `Space` / `Enter` | toggle done |
| `dd` / `x` | delete (asks y/n) |
| `1` `2` `3` | set priority |
| `u` | undo the last change (shared with the CLI) |
| `e` / `i` | edit notes in `$EDITOR` |
| `/` | search title, project and notes; `Esc` clears |
| `p` | project picker with pending counts (`j`/`k`, `Enter`) |
| `Tab` / `Shift-Tab` | next / previous project |
| `H` | show / hide completed |
| `q` / `Ctrl-c` | quit |

The task list takes 60–75% of the width and grows to fit long titles. The notes
pane keeps at least 34 columns and is hidden when the terminal is narrower than
72 columns.

---

## Adding your own aliases

### Option A: in your shell config (no rebuild)

Add functions **after** the `eval` line in `~/.zshrc`. Call the binary with
`command rtask` so you skip the `rtask` wrapper function:

```bash
eval "$(rtask init zsh)"

# your additions
tdo()  { command rtask done "$@"; }                 # tdo 12 13
tro()  { command rtask reopen "$@"; }               # tro 12
ts()   { command rtask show "$@"; }                 # ts 12
tw()   { command rtask list -p work "$@"; }         # work tasks only
tall() { command rtask list --all "$@"; }           # include completed
tadd() { command rtask add "$@" -d today; }         # due today
tx()   { command rtask del "$@"; }                  # delete
```

Use functions, not `alias`, when you need `"$@"` somewhere other than the end.
Reload with `exec zsh`, then check with `type tdo`. Before picking a name, run
`whence -p <name>` and make sure it prints nothing, so you don't hide a
command that's already installed (`tr` and `td` are common ones).

### Option B: change the built-in set (rebuild)

The functions printed by `rtask init zsh` live in the `ZSH_INIT` constant in
`src/main.rs`. Edit it, then reinstall:

```bash
cargo install --path . --locked --force
exec zsh
```

### bash

`rtask init` supports zsh only. In bash, add this to `~/.bashrc`:

```bash
rtask() {
  if (( $# == 0 )); then command rtask
  elif [[ $1 =~ ^[0-9]+$ ]]; then command rtask show "$@"
  else command rtask "$@"
  fi
}
ta() { command rtask add "$@"; }
tm() { command rtask mod "$@"; }
tl() { command rtask list "$@"; }
tn() { command rtask note "$@"; }
tu() { command rtask undo; }
```

---

## Developing

```text
src/main.rs   CLI (clap), table output, zsh integration
src/app.rs    TUI state and key handling
src/ui.rs     TUI rendering (ratatui), colours, Markdown preview
src/db.rs     SQLite schema, migrations, undo log, due-date parsing
```

```bash
cargo run                       # TUI against your real database
cargo test                      # unit + render tests (in-memory SQLite)
cargo clippy --all-targets
cargo build --release           # optimized, LTO, stripped
```

Schema changes go in `Db::migrate` in `src/db.rs`. Add a step for
`SCHEMA_VERSION + 1` and bump the constant. Migrations only run forward and
are keyed on `PRAGMA user_version`, so existing databases upgrade on next open.

To try changes without touching your tasks, point `HOME` somewhere else:

```bash
HOME=$(mktemp -d) cargo run -- add test task
```
