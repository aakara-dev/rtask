mod app;
mod db;
mod ui;

use std::io::IsTerminal;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

use crate::db::{Changes, Db, Filter, Task, parse_quick_add};
use crate::ui::{icon, mocha};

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
    },
    /// Toggle completion of one or more tasks.
    Done {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Show one or more tasks with their details and notes.
    Show {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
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
    /// Print shell integration: eval "$(rtask init zsh)"
    Init { shell: Shell },
}

#[derive(Clone, Copy, ValueEnum)]
enum Shell {
    Zsh,
}

fn main() -> Result<()> {
    let Some(cmd) = Cli::parse().command else {
        return tui();
    };
    if let Cmd::Init { shell: Shell::Zsh } = cmd {
        print!("{ZSH_INIT}");
        return Ok(());
    }
    let db = Db::open()?;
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
            println!(
                "{} {}",
                p.paint(mocha::GREEN, "added"),
                p.task(&db.require(id)?)
            );
        }
        Cmd::List { all, project } => {
            let tasks = db.list(&Filter {
                include_done: all,
                project: project.as_deref(),
            })?;
            if tasks.is_empty() {
                println!("{}", p.paint(mocha::OVERLAY0, "No tasks."));
            } else {
                p.table(&tasks);
            }
        }
        Cmd::Done { ids } => {
            for id in ids {
                let done = db.toggle_done(id)?;
                let verb = if done { "completed" } else { "reopened" };
                println!(
                    "{} {}",
                    p.paint(mocha::GREEN, verb),
                    p.task(&db.require(id)?)
                );
            }
        }
        Cmd::Show { ids } => {
            for (i, id) in ids.into_iter().enumerate() {
                if i > 0 {
                    println!();
                }
                p.show(&db.require(id)?);
            }
        }
        Cmd::Del { ids } => {
            for id in ids {
                let t = db.delete(id)?;
                println!("{} {}", p.paint(mocha::RED, "deleted"), p.task(&t));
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
            println!(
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
            println!(
                "{} {}",
                p.paint(mocha::GREEN, msg),
                p.task(&db.require(id)?)
            );
        }
        Cmd::Init { .. } => unreachable!(),
    }
    Ok(())
}

fn tui() -> Result<()> {
    let app = app::App::new(Db::open()?)?;
    // ratatui::init installs a panic hook that restores the terminal first.
    let mut terminal = ratatui::init();
    let res = app.run(&mut terminal);
    ratatui::restore();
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
        println!(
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
            println!(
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
                self.cell(mocha::SUBTEXT0, &t.created_local, TS, false),
                self.paint(mocha::SUBTEXT0, &t.updated_local),
            );
        }
    }

    /// Task line, then priority / timestamps, then the raw Markdown notes.
    fn show(&self, t: &Task) {
        println!("{}", self.task(t));
        let dim = |s: &str| self.paint(mocha::OVERLAY1, s);
        println!(
            "  {} {}   {} {}   {} {}",
            dim("priority"),
            self.paint(
                ui::priority_color(t.priority),
                ui::priority_name(t.priority)
            ),
            dim("created"),
            self.paint(mocha::SUBTEXT0, &t.created_local),
            dim("modified"),
            self.paint(mocha::SUBTEXT0, &t.updated_local),
        );
        if let Some(d) = &t.due {
            println!("  {} {}", dim("due"), self.paint(mocha::PEACH, d));
        }
        if !t.notes.is_empty() {
            println!();
            for line in t.notes.lines() {
                println!("  {line}");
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
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_pads_and_truncates() {
        let p = Painter { color: false };
        assert_eq!(p.cell(mocha::TEXT, "abc", 5, false), "abc  ");
        assert_eq!(p.cell(mocha::TEXT, "abcdefgh", 5, false), "abcd\u{2026}");
        assert_eq!(p.cell(mocha::TEXT, "héllo", 5, false), "héllo");
    }
}
