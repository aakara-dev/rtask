# rtask

Local terminal task list with Markdown notes. One Rust binary and one plain
text file: no daemon, no database, no account, no network. A command takes
about 2 ms, most of which is the OS starting the process. Run with no arguments to open the TUI;
subcommands work from scripts and the shell.

```text
$ rtask add Fix deploy '#work' '!1' @fri
added 1 󰄱  Fix deploy  #work   in 4d
```

- Data: `~/.local/share/rtask/` (the same path on macOS and Linux); see
  [Storage](#storage)
- Notes open in `$EDITOR` (falls back to `nvim`, then `vi`)
- Icons need a [Nerd Font](https://www.nerdfonts.com/) in your terminal
- Colour is turned off when output is piped or `NO_COLOR` is set

---

## Install on a new machine

### 1. Install

**Homebrew (macOS and Linux, Apple Silicon or Intel):**

```bash
brew install aakara-dev/tap/rtask
rtask --version                        # expected: rtask 0.3.0
```

That's the whole install: one prebuilt binary, nothing else needed. Upgrade
later with `brew upgrade rtask`. Without Homebrew, download the archive for your
platform from the [releases page](https://github.com/aakara-dev/rtask/releases)
and put `rtask` anywhere on your `PATH`.

**From source** (to hack on it):

| Need | Why | Check |
|---|---|---|
| Rust 1.89+ (edition 2024) | builds the binary | `rustc --version` |
| A C toolchain | Rust links with the system linker | `cc --version` |
| A Nerd Font | status and priority icons | glyphs render, not boxes |

```bash
# macOS
xcode-select --install                 # linker
brew install rust                      # or: curl https://sh.rustup.rs -sSf | sh

# Debian / Ubuntu
sudo apt install build-essential
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

```bash
git clone https://github.com/aakara-dev/rtask.git && cd rtask
cargo install --path . --locked        # puts `rtask` in ~/.cargo/bin
# or, to also get SQLite storage (see Storage; ~1.8MB larger, as in releases):
cargo install --path . --locked --features sqlite
rtask --version                        # expected: rtask 0.3.0
```

Make sure `~/.cargo/bin` is on your `PATH`. Rustup adds it for you; with a
Homebrew Rust, add `export PATH="$HOME/.cargo/bin:$PATH"` to `~/.zshrc`.

### 2. Shell integration (zsh)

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

### 3. Bring your tasks along (optional)

Copy the data folder, before running rtask on the new machine (so it doesn't
ask which storage to use). With the default file storage, `tasks.tsv` holds
the tasks and `undo.log` the undo history (optional):

```bash
ssh newhost 'mkdir -p ~/.local/share/rtask'
scp ~/.local/share/rtask/{storage,tasks.tsv,undo.log} newhost:~/.local/share/rtask/
```

With SQLite storage, copy `storage` and `tasks.sqlite3` instead, with rtask
closed on both machines.

Copying `tasks.tsv` is also a complete backup, safe to do while rtask is open
(every save replaces the file in one step, so a copy is never half-written).
For SQLite, `sqlite3 ~/.local/share/rtask/tasks.sqlite3 ".backup tasks-copy.sqlite3"`
is safe while rtask is open.

**Coming from an older SQLite version of rtask?** Nothing to do. On first run,
if `tasks.db` exists and `tasks.tsv` doesn't, rtask imports every task through
the `sqlite3` command-line tool (preinstalled on macOS; `apt install sqlite3`
on Debian/Ubuntu) and prints how many it imported. Undo history isn't carried
over. `tasks.db` is left untouched; delete it once you're happy.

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
cargo install --path . --locked --force    # add --features sqlite if you use it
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

## Storage

Tasks live in one of two backends:

| Backend | Files | Best for |
|---|---|---|
| `file` (default) | `tasks.tsv`, `undo.log` | up to ~2,000 tasks; plain text you can `grep` and diff |
| `sqlite` | `tasks.sqlite3` | larger lists: changes stay ~3ms however many tasks there are |

On the first run in a terminal, rtask asks which one to use (Enter picks
`file`). Without a terminal (scripts, pipes) it picks `file` without asking.
The choice is saved in `~/.local/share/rtask/storage`. Data from earlier
versions keeps the file backend, without being asked. SQLite storage needs a
build with the `sqlite` feature. Release binaries and Homebrew have it;
a plain `cargo install` doesn't.

### Switching later

```bash
rtask storage            # current backend, data path, task count
rtask storage sqlite     # move everything to SQLite
rtask storage file       # and back
```

Expected output:

```text
$ rtask storage sqlite
moved 2481 tasks and 200 undo steps to sqlite storage (~/.local/share/rtask/tasks.sqlite3)
kept ~/.local/share/rtask/tasks.tsv.bak
kept ~/.local/share/rtask/undo.log.bak
```

A move carries every task, the id counter and the undo history, so
`rtask undo` keeps working across it. It reads the new copy back and compares
it with the old one before switching. The old files are renamed to `*.bak`,
not deleted (a later move back replaces older `.bak` files). Close the TUI
first: a TUI left open refuses to save afterwards ("storage changed to …;
restart rtask"), so nothing is lost, but it has to be restarted. Above 2,000
tasks on the file backend, `rtask storage` suggests the move.

### When SQLite pays off

Whole-command wall time (process start included), mean of 30 runs on an Apple
Silicon Mac, from `scripts/bench-storage.sh`:

| Tasks | Backend | `list --all --json` | `show` | `mod` | `add` |
|---:|---|---:|---:|---:|---:|
| 300 | file | 2.5ms | 2.1ms | 2.5ms | 2.5ms |
| 300 | sqlite | 3.0ms | 2.5ms | 2.8ms | 2.8ms |
| 2,000 | file | 4.4ms | 2.4ms | 3.2ms | 3.3ms |
| 2,000 | sqlite | 5.5ms | 2.5ms | 2.9ms | 2.9ms |
| 5,000 | file | 7.9ms | 2.9ms | 4.6ms | 4.6ms |
| 5,000 | sqlite | 10.1ms | 2.5ms | 2.8ms | 2.8ms |
| 50,000 | file | 59.5ms | 11.1ms | 25.5ms | 25.4ms |
| 50,000 | sqlite | 84.5ms | 3.1ms | 3.1ms | 3.1ms |

The file backend reads, and for a change rewrites, every task, so its cost
grows with the list. SQLite touches only the rows involved. Listing *every*
task stays faster with the file backend, because both then read everything.
Run the script on your own machine with `scripts/bench-storage.sh [sizes…]`
(needs `hyperfine` and `jq`).

### File backend

```text
~/.local/share/rtask/
  storage     which backend holds the tasks: file or sqlite
  tasks.tsv   all tasks: a header line, then one task per line
  undo.log    previous states of changed tasks, newest last (last ~200 steps)
  lock        empty; held while a change is written, so the TUI and the CLI
              can run at once (and while `rtask storage` moves data)
```

`tasks.tsv` is plain text, so `grep`, `diff` and git work on it. Each line
holds these fields, separated by tabs:

```text
id  done(0/1)  priority  created  updated  due(YYYY-MM-DD or empty)  project  title  notes
```

`created` and `updated` are Unix timestamps (UTC). Inside text fields, tabs,
newlines and backslashes are written as `\t`, `\n` and `\\`. If you edit
the file by hand, close the TUI first and keep the header line; to undo a bad
hand edit, restore your copy, since `rtask undo` only covers rtask's own
changes.

Each change is written to a temporary file, flushed to disk with `fsync`, then
renamed over `tasks.tsv`. A crash leaves either the old file or the new one,
never a mix. That is the same durability SQLite gives with its default
settings.

### SQLite backend

`tasks.sqlite3` holds the tables `tasks` (timestamps as Unix seconds, as in
`tasks.tsv`), `undo_log` (last ~200 steps) and `meta` (the next id and undo
step). It runs in WAL mode, so the TUI and the CLI can read and write at the
same time. To look inside, run
`sqlite3 ~/.local/share/rtask/tasks.sqlite3 'SELECT * FROM tasks'`. Don't add
`-readonly`: it can't open a WAL database after a clean close.

---

## Developing

```text
src/main.rs   CLI (clap), table output, zsh integration
src/app.rs    TUI state and key handling
src/ui.rs     TUI rendering (ratatui), colours, Markdown preview
src/db.rs     Db: picks and dispatches to a backend, migration, due-date parsing
src/store/    backends: file.rs (tasks.tsv, undo.log, legacy tasks.db import),
              sqlite.rs (tasks.sqlite3, `sqlite` feature), mod.rs (marker, lock)
scripts/bench-storage.sh   file vs SQLite timings at several list sizes
src/cal.rs    dates and local time without a date crate; reads the zone file
```

```bash
cargo run                       # TUI against your real database
cargo test                      # unit + render tests (temporary data dirs)
cargo test --features sqlite    # the same, plus both backends and migration
TZ=America/New_York cargo test matches_libc   # check local time for a zone
cargo clippy --all-targets
cargo build --release           # optimized, LTO, stripped
```

Any change to the line layout (`Task::encode` / `Task::decode` in
`src/db.rs`) must bump the header (`FORMAT`, now `rtask-tasks 1`) and keep
reading the previous version. An older binary then refuses the file instead
of misreading it. Notes are the last field, so an appended field would
otherwise end up inside them.

Benchmark with [hyperfine](https://github.com/sharkdp/hyperfine) against a
throwaway copy:

```bash
HOME=/tmp/rt hyperfine -N --warmup 10 'rtask list' 'rtask list --json' 'rtask mod 1 -P 2'
```

To try changes without touching your tasks, point `HOME` somewhere else:

```bash
HOME=$(mktemp -d) cargo run -- add test task
```

### Releasing

Pushing a version tag builds and publishes the binaries
(`.github/workflows/release.yml`): clippy and tests run on each platform first,
and the release stays a draft until all four builds are uploaded.

```bash
# 1. bump `version` in Cargo.toml, commit, then:
git tag v0.3.0 && git push origin main v0.3.0
gh run watch                                   # wait for the release workflow

# 2. point the Homebrew formula at the new archives
gh release download v0.3.0 -R aakara-dev/rtask -p '*.sha256' -D /tmp/rtask-sums
cat /tmp/rtask-sums/*.sha256
```

Update the version in the four `url`s and their four `sha256` values in
`Formula/rtask.rb` in
[aakara-dev/homebrew-tap](https://github.com/aakara-dev/homebrew-tap), push,
then `brew upgrade rtask`.
