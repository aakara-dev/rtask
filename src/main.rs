mod app;
mod cal;
mod db;
mod store;
mod ui;

use std::cell::RefCell;
use std::io::{IsTerminal, Write as _};

use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

use crate::db::{Backend, Changes, Db, Filter, Reverted, Task, parse_quick_add, undo_summary};
use crate::ui::{icon, mocha};

// CLI output is collected and written once at exit: Rust's stdout flushes
// every line, which made a 300-row table cost ~300 write calls (~0.5ms).
thread_local! {
    static OUT: RefCell<String> = const { RefCell::new(String::new()) };
}

macro_rules! outln {
    () => {
        OUT.with_borrow_mut(|o| o.push('\n'))
    };
    // Format first, outside the closure, so `?` in the arguments works.
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        OUT.with_borrow_mut(|o| {
            o.push_str(&line);
            o.push('\n');
        })
    }};
}

/// Writes buffered output. A closed pipe (`rtask list | head`) is not an error.
fn flush_out() {
    let s = OUT.take();
    if !s.is_empty() {
        let _ = std::io::stdout().lock().write_all(s.as_bytes());
    }
}

#[derive(Parser)]
#[command(
    name = "rtask",
    version,
    about = "Local terminal tasks + Markdown notes. No args opens the TUI."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Add a task. Inline `#project`, `!1`..`!3` and `@due` in the title are parsed; flags win.
    Add {
        #[arg(required = true, num_args = 1..)]
        title: Vec<String>,
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short = 'P', long, value_parser = clap::value_parser!(i64).range(1..=3))]
        priority: Option<i64>,
        #[arg(short, long)]
        note: Option<String>,
        /// Due date: YYYY-MM-DD, today, tomorrow, +3d, +2w, +1m, mon..sun
        #[arg(short, long)]
        due: Option<String>,
    },
    /// List pending tasks as a table (--all includes completed).
    #[command(alias = "ls")]
    List {
        #[arg(short, long)]
        all: bool,
        #[arg(short, long)]
        project: Option<String>,
        /// Print a JSON array instead of the table.
        #[arg(long)]
        json: bool,
    },
    /// Mark one or more tasks done (already-done tasks are left alone).
    Done {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Mark one or more done tasks as not done.
    #[command(alias = "undone")]
    Reopen {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Show one or more tasks with their details and notes.
    Show {
        #[arg(required = true)]
        ids: Vec<i64>,
        /// Print a JSON array instead.
        #[arg(long)]
        json: bool,
    },
    /// Revert the last change: one CLI command or one TUI action. Repeatable.
    Undo,
    /// Delete one or more tasks.
    #[command(alias = "rm")]
    Del {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Modify title, project, priority or due date.
    Mod {
        id: i64,
        #[arg(short, long)]
        title: Option<String>,
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short = 'P', long, value_parser = clap::value_parser!(i64).range(1..=3))]
        priority: Option<i64>,
        /// Due date (same forms as `add --due`); `none` clears it.
        #[arg(short, long)]
        due: Option<String>,
    },
    /// Edit the task's Markdown note in $EDITOR.
    Note { id: i64 },
    /// Show where tasks are stored, or move them: `storage sqlite`, `storage file`.
    Storage { to: Option<StorageKind> },
    /// Print shell integration: eval "$(rtask init zsh)"
    Init { shell: Shell },
}

#[derive(Clone, Copy, ValueEnum)]
enum StorageKind {
    /// tasks.tsv: plain text, fastest for small lists (default)
    File,
    /// tasks.sqlite3: stays fast with large lists (needs the `sqlite` feature)
    Sqlite,
}

#[derive(Clone, Copy, ValueEnum)]
enum Shell {
    Zsh,
}

fn main() -> Result<()> {
    // Flush even on error, so `del 1 999` still reports deleting 1.
    let res = run();
    flush_out();
    res
}

fn run() -> Result<()> {
    let Some(cmd) = Cli::parse().command else {
        return tui();
    };
    if let Cmd::Init { shell: Shell::Zsh } = cmd {
        print!("{ZSH_INIT}");
        return Ok(());
    }
    let mut db = Db::open()?;
    let p = Painter::new();
    match cmd {
        Cmd::Add {
            title,
            project,
            priority,
            note,
            due,
        } => {
            let q = parse_quick_add(&title.join(" "));
            if q.title.is_empty() {
                bail!("title is empty");
            }
            let project = project.or(q.project).unwrap_or_else(|| "inbox".into());
            let priority = priority.or(q.priority).unwrap_or(2);
            let due = match due.or(q.due) {
                Some(d) => db.resolve_due(&d)?,
                None => None,
            };
            let id = db.add(
                &q.title,
                &project,
                priority,
                note.as_deref().unwrap_or(""),
                due.as_deref(),
            )?;
            outln!(
                "{} {}",
                p.paint(mocha::GREEN, "added"),
                p.task(&db.require(id)?)
            );
        }
        Cmd::List { all, project, json } => {
            let tasks = db.list(&Filter {
                include_done: all,
                project: project.as_deref(),
            })?;
            if json {
                outln!("{}", json_array(&tasks));
            } else if tasks.is_empty() {
                outln!("{}", p.paint(mocha::OVERLAY0, "No tasks."));
            } else {
                p.table(&tasks);
            }
        }
        Cmd::Done { ref ids } | Cmd::Reopen { ref ids } => {
            let done = matches!(cmd, Cmd::Done { .. });
            let (verb, same) = if done {
                ("completed", "already done")
            } else {
                ("reopened", "not done")
            };
            for &id in ids {
                let changed = db.set_done(id, done)?;
                let (msg, color) = if changed {
                    (verb, mocha::GREEN)
                } else {
                    (same, mocha::OVERLAY1)
                };
                outln!("{} {}", p.paint(color, msg), p.task(&db.require(id)?));
            }
        }
        Cmd::Show { ids, json } => {
            let tasks = ids
                .into_iter()
                .map(|id| db.require(id))
                .collect::<Result<Vec<_>>>()?;
            if json {
                outln!("{}", json_array(&tasks));
            }
            for (i, t) in tasks.iter().enumerate().filter(|_| !json) {
                if i > 0 {
                    outln!();
                }
                p.show(t);
            }
        }
        Cmd::Undo => {
            let reverted = db.undo()?;
            if reverted.is_empty() {
                outln!("{}", p.paint(mocha::OVERLAY0, &undo_summary(&reverted)));
            }
            for r in reverted {
                match r {
                    Reverted::Restored(id) => outln!(
                        "{} {}",
                        p.paint(mocha::BLUE, "restored"),
                        p.task(&db.require(id)?)
                    ),
                    Reverted::Removed(id) => {
                        outln!("{} #{id}", p.paint(mocha::RED, "removed"))
                    }
                }
            }
        }
        Cmd::Del { ids } => {
            for id in ids {
                let t = db.delete(id)?;
                outln!("{} {}", p.paint(mocha::RED, "deleted"), p.task(&t));
            }
        }
        Cmd::Mod {
            id,
            title,
            project,
            priority,
            due,
        } => {
            let changes = Changes {
                title: title.as_deref(),
                project: project.as_deref(),
                priority,
                due: due.map(|d| db.resolve_due(&d)).transpose()?,
            };
            if changes.is_empty() {
                bail!("nothing to change: pass --title, -p/--project, -P/--priority or -d/--due");
            }
            db.update(id, &changes)?;
            outln!(
                "{} {}",
                p.paint(mocha::BLUE, "updated"),
                p.task(&db.require(id)?)
            );
        }
        Cmd::Note { id } => {
            let changed = app::edit_note(&db, id)?;
            let msg = if changed {
                "note saved"
            } else {
                "note unchanged"
            };
            outln!(
                "{} {}",
                p.paint(mocha::GREEN, msg),
                p.task(&db.require(id)?)
            );
        }
        Cmd::Storage { to: None } => {
            let n = db
                .list(&Filter {
                    include_done: true,
                    project: None,
                })?
                .len();
            outln!("storage  {}", db.backend());
            outln!("path     {}", db.data_path().display());
            outln!("tasks    {n}");
            if db.backend() == Backend::File && n > db::SQLITE_HINT_AT {
                outln!(
                    "{}",
                    p.paint(
                        mocha::YELLOW,
                        &format!(
                            "over {} tasks: `rtask storage sqlite` keeps commands fast",
                            db::SQLITE_HINT_AT
                        )
                    )
                );
            }
        }
        Cmd::Storage { to: Some(k) } => {
            let to = match k {
                StorageKind::File => Backend::File,
                StorageKind::Sqlite => Backend::Sqlite,
            };
            match db.migrate(to)? {
                None => outln!("{} {to} storage", p.paint(mocha::OVERLAY1, "already using")),
                Some(m) => {
                    outln!(
                        "{} {} tasks and {} undo steps to {to} storage ({})",
                        p.paint(mocha::GREEN, "moved"),
                        m.tasks,
                        m.undo_steps,
                        db.data_path().display()
                    );
                    for b in m.backups {
                        outln!("{} {}", p.paint(mocha::OVERLAY1, "kept"), b.display());
                    }
                }
            }
        }
        Cmd::Init { .. } => unreachable!(),
    }
    Ok(())
}

fn tui() -> Result<()> {
    let mut app = app::App::new(Db::open()?)?;
    // ratatui::init installs a panic hook that restores the terminal first.
    let mut terminal = ratatui::init();
    let res = app.run(&mut terminal);
    ratatui::restore();
    // Close the DB (SQLite checkpoints the WAL, ~2ms) only after the shell
    // screen is back, so quitting looks instant.
    drop(app);
    res
}

/// Truecolor ANSI output for the CLI; plain text when piped or NO_COLOR is set.
struct Painter {
    color: bool,
}

impl Painter {
    fn new() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        Self {
            color: std::io::stdout().is_terminal() && !no_color,
        }
    }

    fn paint(&self, (r, g, b): mocha::Rgb, s: &str) -> String {
        if self.color {
            format!("\x1b[38;2;{r};{g};{b}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    /// `text` painted, then padded with plain spaces to `width` visible chars
    /// (so strikethrough and colour don't run into the padding).
    fn cell(&self, rgb: mocha::Rgb, text: &str, width: usize, strike: bool) -> String {
        let shown: String = if text.chars().count() > width {
            text.chars()
                .take(width.saturating_sub(1))
                .chain(['\u{2026}'])
                .collect()
        } else {
            text.to_string()
        };
        let pad = " ".repeat(width - shown.chars().count());
        let painted = self.paint(rgb, &shown);
        if strike && self.color {
            format!("\x1b[9m{painted}\x1b[0m{pad}")
        } else {
            format!("{painted}{pad}")
        }
    }

    /// Aligned table: id, status, priority, title, note, project, due, created, modified.
    fn table(&self, tasks: &[Task]) {
        const TS: usize = "YYYY-MM-DD HH:MM".len();
        let due = |t: &Task| -> (String, mocha::Rgb) {
            match (&t.due, ui::due_badge(t)) {
                (Some(d), Some((label, color))) if label != *d => (format!("{d} {label}"), color),
                (Some(d), Some((_, color))) => (d.clone(), color),
                _ => ("\u{2014}".into(), mocha::OVERLAY0),
            }
        };
        let width = |items: &mut dyn Iterator<Item = usize>, header: &str| {
            items.max().unwrap_or(0).max(header.len())
        };
        let id_w = width(&mut tasks.iter().map(|t| t.id.to_string().len()), "ID");
        let proj_w = width(
            &mut tasks.iter().map(|t| t.project.chars().count()),
            "PROJECT",
        );
        let due_w = width(&mut tasks.iter().map(|t| due(t).0.chars().count()), "DUE");
        let mut title_w = width(&mut tasks.iter().map(|t| t.title.chars().count()), "TITLE");
        // Columns other than the title, plus the two-space gaps between them.
        let fixed = id_w + 1 + 1 + 1 + 1 + 1 + 2 + 1 + 2 + proj_w + 2 + due_w + 2 + TS + 2 + TS;
        if self.color
            && let Ok((cols, _)) = crossterm::terminal::size()
        {
            title_w = title_w.min((cols as usize).saturating_sub(fixed)).max(12);
        }

        let h = mocha::OVERLAY1;
        outln!(
            // Row layout: id, sp, status, sp, prio, sp, title, sp, note, 2sp, project...
            "{}     {}    {}  {}  {}  {}",
            self.cell(h, &format!("{:>id_w$}", "ID"), id_w, false),
            self.cell(h, "TITLE", title_w, false),
            self.cell(h, "PROJECT", proj_w, false),
            self.cell(h, "DUE", due_w, false),
            self.cell(h, "CREATED", TS, false),
            self.paint(h, "MODIFIED"),
        );
        for t in tasks {
            let (status, sc) = if t.done {
                (icon::CHECKED, mocha::GREEN)
            } else {
                (icon::UNCHECKED, mocha::OVERLAY1)
            };
            let (due_text, due_color) = due(t);
            let note = if t.notes.is_empty() {
                " ".to_string()
            } else {
                self.paint(mocha::BLUE, icon::NOTE)
            };
            let title_color = if t.done { mocha::OVERLAY0 } else { mocha::TEXT };
            outln!(
                "{} {} {} {} {}  {}  {}  {}  {}",
                self.cell(mocha::OVERLAY0, &format!("{:>id_w$}", t.id), id_w, false),
                self.paint(sc, status),
                self.paint(
                    ui::priority_color(t.priority),
                    ui::priority_icon(t.priority)
                ),
                self.cell(title_color, &t.title, title_w, t.done),
                note,
                self.cell(mocha::TEAL, &t.project, proj_w, false),
                self.cell(due_color, &due_text, due_w, false),
                self.cell(mocha::SUBTEXT0, &t.created_local(), TS, false),
                self.paint(mocha::SUBTEXT0, &t.updated_local()),
            );
        }
    }

    /// Task line, then priority / timestamps, then the raw Markdown notes.
    fn show(&self, t: &Task) {
        outln!("{}", self.task(t));
        let dim = |s: &str| self.paint(mocha::OVERLAY1, s);
        outln!(
            "  {} {}   {} {}   {} {}",
            dim("priority"),
            self.paint(
                ui::priority_color(t.priority),
                ui::priority_name(t.priority)
            ),
            dim("created"),
            self.paint(mocha::SUBTEXT0, &t.created_local()),
            dim("modified"),
            self.paint(mocha::SUBTEXT0, &t.updated_local()),
        );
        if let Some(d) = &t.due {
            outln!("  {} {}", dim("due"), self.paint(mocha::PEACH, d));
        }
        if !t.notes.is_empty() {
            outln!();
            for line in t.notes.lines() {
                outln!("  {line}");
            }
        }
    }

    fn task(&self, t: &Task) -> String {
        self.task_w(t, 0)
    }

    fn task_w(&self, t: &Task, width: usize) -> String {
        let (status, sc) = if t.done {
            (icon::CHECKED, mocha::GREEN)
        } else {
            (icon::UNCHECKED, mocha::OVERLAY1)
        };
        let title = if t.done && self.color {
            format!("\x1b[9m{}\x1b[0m", self.paint(mocha::OVERLAY0, &t.title))
        } else {
            self.paint(mocha::TEXT, &t.title)
        };
        let mut s = format!(
            "{} {} {} {}  {}",
            self.paint(mocha::OVERLAY0, &format!("{:>width$}", t.id)),
            self.paint(sc, status),
            self.paint(
                ui::priority_color(t.priority),
                ui::priority_icon(t.priority)
            ),
            title,
            self.paint(mocha::TEAL, &format!("#{}", t.project)),
        );
        if let Some((label, color)) = ui::due_badge(t) {
            s.push_str("  ");
            s.push_str(&self.paint(color, &format!("{} {label}", icon::CALENDAR)));
        }
        if !t.notes.is_empty() {
            s.push(' ');
            s.push_str(&self.paint(mocha::BLUE, icon::NOTE));
        }
        s
    }
}

/// Tasks as a JSON array, one object per line. Timestamps are UTC (RFC 3339),
/// `due` a local date, `due_in` days from today (negative when overdue).
fn json_array(tasks: &[Task]) -> String {
    if tasks.is_empty() {
        return "[]".into();
    }
    let items: Vec<String> = tasks
        .iter()
        .map(|t| format!("  {}", task_json(t)))
        .collect();
    format!("[\n{}\n]", items.join(",\n"))
}

fn task_json(t: &Task) -> String {
    let opt_str = |o: &Option<String>| o.as_deref().map_or("null".into(), json_str);
    let utc = |ts: i64| json_str(&cal::fmt_utc(ts));
    format!(
        r#"{{"id":{},"title":{},"project":{},"priority":{},"done":{},"due":{},"due_in":{},"notes":{},"created_at":{},"updated_at":{}}}"#,
        t.id,
        json_str(&t.title),
        json_str(&t.project),
        t.priority,
        t.done,
        opt_str(&t.due),
        t.due_in.map_or("null".into(), |n| n.to_string()),
        json_str(&t.notes),
        utc(t.created_at),
        utc(t.updated_at),
    )
}

/// JSON string literal (RFC 8259 escaping).
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// `rtask` is both the binary and a function here, so call the binary via `command`.
const ZSH_INIT: &str = r#"# rtask shell integration: add `eval "$(rtask init zsh)"` to ~/.zshrc
rtask() {
  if (( $# == 0 )); then
    command rtask                    # no args: open the TUI
  elif [[ $1 == <-> ]]; then
    command rtask show "$@"          # rtask 12 [13 ...]: show by id
  else
    command rtask "$@"               # rtask add/list/done/mod/note/...: pass through
  fi
}
ta() { command rtask add "$@"; }     # ta Fix deploy '#work' -P 1 -d fri
tm() { command rtask mod "$@"; }     # tm 12 --title "New title" -d +3d
tl() { command rtask list "$@"; }    # tl --all -p work
tn() { command rtask note "$@"; }    # tn 12
tu() { command rtask undo; }         # undo the last change
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escapes_and_shapes() {
        assert_eq!(json_str("a\"b\\c\nd\u{1}é"), r#""a\"b\\c\nd\u0001é""#);
        let db = db::test_db();
        let id = db
            .add("t \"q\"", "work", 1, "line1\nline2", Some("2030-01-02"))
            .unwrap();
        let j = task_json(&db.require(id).unwrap());
        assert!(j.starts_with(r#"{"id":1,"title":"t \"q\"","project":"work","priority":1,"done":false,"due":"2030-01-02","due_in":"#), "{j}");
        assert!(j.contains(r#""notes":"line1\nline2""#), "{j}");
        assert!(
            j.contains(r#""created_at":"20"#) && j.contains(r#"Z","updated_at""#),
            "{j}"
        );
        assert_eq!(json_array(&[]), "[]");
    }

    #[test]
    fn cell_pads_and_truncates() {
        let p = Painter { color: false };
        assert_eq!(p.cell(mocha::TEXT, "abc", 5, false), "abc  ");
        assert_eq!(p.cell(mocha::TEXT, "abcdefgh", 5, false), "abcd\u{2026}");
        assert_eq!(p.cell(mocha::TEXT, "héllo", 5, false), "héllo");
    }
}
