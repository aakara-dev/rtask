use std::io::{ErrorKind, stdout};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use ratatui::DefaultTerminal;
use ratatui::widgets::ListState;

use crate::db::{Changes, Db, Filter, Reverted, Task, parse_quick_add, undo_summary};
use crate::ui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Search,
    Add,
    Modify,
    ConfirmDelete,
    Projects,
    Help,
}

pub const MODIFY_FIELDS: [&str; 4] = ["Title", "Project", "Priority", "Due"];

pub struct App {
    db: Db,
    /// Every task in the DB; filters are applied in memory so search is live.
    all: Vec<Task>,
    /// Tasks currently visible, after project / done / search filters.
    pub tasks: Vec<Task>,
    pub list_state: ListState,
    pub mode: Mode,
    pub show_done: bool,
    pub projects: Vec<String>,
    pub project_filter: Option<String>,
    /// Highlighted row in the project picker.
    pub project_cursor: usize,
    pub search: String,
    pub input: String,
    pub modify: [String; 4],
    pub modify_field: usize,
    pub status: Option<String>,
    /// Inner height of the task list, set by the renderer, used for Ctrl-d/u.
    pub list_height: usize,
    pending_d: bool,
    quit: bool,
}

impl App {
    pub fn new(db: Db) -> Result<Self> {
        let mut app = Self {
            db,
            all: Vec::new(),
            tasks: Vec::new(),
            list_state: ListState::default(),
            mode: Mode::Normal,
            show_done: true,
            projects: Vec::new(),
            project_filter: None,
            project_cursor: 0,
            search: String::new(),
            input: String::new(),
            modify: Default::default(),
            modify_field: 0,
            status: None,
            list_height: 10,
            pending_d: false,
            quit: false,
        };
        app.reload()?;
        Ok(app)
    }

    pub fn counts(&self) -> (usize, usize) {
        let done = self.all.iter().filter(|t| t.done).count();
        (self.all.len() - done, done)
    }

    /// Resolved date for a due expression, for live previews in the modals.
    pub fn preview_due(&self, raw: &str) -> Result<Option<String>> {
        self.db.resolve_due(raw)
    }

    pub fn selected(&self) -> Option<&Task> {
        self.list_state.selected().and_then(|i| self.tasks.get(i))
    }

    fn selected_id(&self) -> Option<i64> {
        self.selected().map(|t| t.id)
    }

    fn reload(&mut self) -> Result<()> {
        self.all = self.db.list(&Filter {
            include_done: true,
            project: None,
        })?;
        self.projects = self.db.projects()?;
        if let Some(p) = &self.project_filter
            && !self.projects.contains(p)
        {
            self.project_filter = None;
        }
        self.apply_filter();
        Ok(())
    }

    fn apply_filter(&mut self) {
        let keep = self.selected_id();
        let idx = self.list_state.selected().unwrap_or(0);
        let q = self.search.to_lowercase();
        self.tasks = self
            .all
            .iter()
            .filter(|t| self.show_done || !t.done)
            .filter(|t| self.project_filter.as_ref().is_none_or(|p| &t.project == p))
            .filter(|t| {
                q.is_empty()
                    || t.title.to_lowercase().contains(&q)
                    || t.project.to_lowercase().contains(&q)
                    || t.notes.to_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        // Follow the same task if it is still visible, else keep the row index.
        let sel = keep
            .and_then(|id| self.tasks.iter().position(|t| t.id == id))
            .or_else(|| (!self.tasks.is_empty()).then(|| idx.min(self.tasks.len() - 1)));
        self.list_state.select(sel);
    }

    fn select_id(&mut self, id: i64) {
        if let Some(i) = self.tasks.iter().position(|t| t.id == id) {
            self.list_state.select(Some(i));
        }
    }

    fn move_by(&mut self, delta: isize) {
        if self.tasks.is_empty() {
            return;
        }
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let max = self.tasks.len() as isize - 1;
        self.list_state
            .select(Some((cur + delta).clamp(0, max) as usize));
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        while !self.quit {
            terminal.draw(|f| ui::draw(f, self))?;
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
                && let Err(e) = self.on_key(key, terminal)
            {
                self.status = Some(format!("error: {e:#}"));
            }
        }
        Ok(())
    }

    fn on_key(&mut self, key: KeyEvent, terminal: &mut DefaultTerminal) -> Result<()> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return Ok(());
        }
        self.status = None;
        // Each keypress is one undo step.
        self.db.end_batch();
        match self.mode {
            Mode::Normal => self.on_normal(key, terminal)?,
            Mode::Search => self.on_search(key),
            Mode::Add => self.on_add(key)?,
            Mode::Modify => self.on_modify(key)?,
            Mode::ConfirmDelete => self.on_confirm(key)?,
            Mode::Projects => self.on_projects(key),
            Mode::Help => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('?' | 'q')) {
                    self.mode = Mode::Normal;
                }
            }
        }
        Ok(())
    }

    fn on_normal(&mut self, key: KeyEvent, terminal: &mut DefaultTerminal) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let was_d = std::mem::take(&mut self.pending_d);
        let half = (self.list_height / 2).max(1) as isize;
        match key.code {
            KeyCode::Char('d') if ctrl => self.move_by(half),
            KeyCode::Char('u') if ctrl => self.move_by(-half),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::PageDown => self.move_by(half),
            KeyCode::PageUp => self.move_by(-half),
            KeyCode::Char('g') | KeyCode::Home => self.move_by(isize::MIN / 2),
            KeyCode::Char('G') | KeyCode::End => self.move_by(isize::MAX / 2),
            KeyCode::Char('a') => {
                self.input.clear();
                self.mode = Mode::Add;
            }
            KeyCode::Char('m') => {
                if let Some(t) = self.selected() {
                    self.modify = [
                        t.title.clone(),
                        t.project.clone(),
                        t.priority.to_string(),
                        t.due.clone().unwrap_or_default(),
                    ];
                    self.modify_field = 0;
                    self.mode = Mode::Modify;
                }
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                if let Some(id) = self.selected_id() {
                    let done = self.db.toggle_done(id)?;
                    self.reload()?;
                    self.status = Some(if done { "completed" } else { "reopened" }.into());
                }
            }
            KeyCode::Char('d') => {
                if was_d {
                    self.ask_delete();
                } else {
                    self.pending_d = true;
                }
            }
            KeyCode::Char('x') | KeyCode::Delete => self.ask_delete(),
            KeyCode::Char(c @ '1'..='3') => {
                if let Some(id) = self.selected_id() {
                    let p = i64::from(c as u8 - b'0');
                    self.db.update(
                        id,
                        &Changes {
                            priority: Some(p),
                            ..Default::default()
                        },
                    )?;
                    self.reload()?;
                }
            }
            KeyCode::Char('u') => self.undo()?,
            KeyCode::Char('e' | 'i') => {
                if let Some(id) = self.selected_id() {
                    self.suspend_and_edit(terminal, id)?;
                }
            }
            KeyCode::Char('/') => self.mode = Mode::Search,
            KeyCode::Esc => {
                if !self.search.is_empty() {
                    self.search.clear();
                    self.apply_filter();
                }
            }
            KeyCode::Char('p') => {
                self.project_cursor = self
                    .project_options()
                    .iter()
                    .position(|(p, _)| *p == self.project_filter)
                    .unwrap_or(0);
                self.mode = Mode::Projects;
            }
            KeyCode::Tab => self.cycle_project(1),
            KeyCode::BackTab => self.cycle_project(-1),
            KeyCode::Char('H') => {
                self.show_done = !self.show_done;
                self.apply_filter();
                let s = if self.show_done { "showing" } else { "hiding" };
                self.status = Some(format!("{s} completed tasks"));
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            _ => {}
        }
        Ok(())
    }

    fn ask_delete(&mut self) {
        if self.selected().is_some() {
            self.mode = Mode::ConfirmDelete;
        }
    }

    /// Project filter choices: All, inbox, then the other projects, each with
    /// its pending-task count. Shared by Tab cycling and the `p` picker.
    pub fn project_options(&self) -> Vec<(Option<String>, usize)> {
        let pending = |p: Option<&str>| {
            self.all
                .iter()
                .filter(|t| !t.done && p.is_none_or(|p| t.project == p))
                .count()
        };
        let mut opts = vec![
            (None, pending(None)),
            (Some("inbox".into()), pending(Some("inbox"))),
        ];
        opts.extend(
            self.projects
                .iter()
                .filter(|p| *p != "inbox")
                .map(|p| (Some(p.clone()), pending(Some(p)))),
        );
        opts
    }

    fn cycle_project(&mut self, dir: isize) {
        let opts = self.project_options();
        let cur = opts
            .iter()
            .position(|(p, _)| *p == self.project_filter)
            .unwrap_or(0) as isize;
        let n = opts.len() as isize;
        self.project_filter = opts[((cur + dir).rem_euclid(n)) as usize].0.clone();
        self.apply_filter();
    }

    fn on_projects(&mut self, key: KeyEvent) {
        let n = self.project_options().len();
        let c = &mut self.project_cursor;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'p') => self.mode = Mode::Normal,
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => *c = (*c + 1) % n,
            KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => *c = (*c + n - 1) % n,
            KeyCode::Char('g') | KeyCode::Home => *c = 0,
            KeyCode::Char('G') | KeyCode::End => *c = n - 1,
            KeyCode::Enter | KeyCode::Char('l' | ' ') => {
                let i = *c;
                self.project_filter = self.project_options().swap_remove(i).0;
                self.mode = Mode::Normal;
                self.apply_filter();
            }
            _ => {}
        }
    }

    /// Reverts the last change, made here or by the CLI (the log is shared).
    fn undo(&mut self) -> Result<()> {
        let reverted = self.db.undo()?;
        self.reload()?;
        if let Some(Reverted::Restored(id)) = reverted.first() {
            self.select_id(*id);
        }
        self.status = Some(if reverted.is_empty() {
            undo_summary(&reverted)
        } else {
            format!("undo: {}", undo_summary(&reverted))
        });
        Ok(())
    }

    fn on_search(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.search.clear();
                self.mode = Mode::Normal;
            }
            KeyCode::Enter => self.mode = Mode::Normal,
            KeyCode::Backspace => {
                self.search.pop();
            }
            KeyCode::Char(c) => self.search.push(c),
            _ => return,
        }
        self.apply_filter();
    }

    fn on_add(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(c) => self.input.push(c),
            KeyCode::Enter => {
                let q = parse_quick_add(&self.input);
                if q.title.is_empty() {
                    self.status = Some("title is empty".into());
                    return Ok(());
                }
                let project = q
                    .project
                    .or_else(|| self.project_filter.clone())
                    .unwrap_or_else(|| "inbox".into());
                let due = match q.due.as_deref().map(|d| self.db.resolve_due(d)).transpose() {
                    Ok(d) => d.flatten(),
                    Err(e) => {
                        self.status = Some(format!("error: {e}"));
                        return Ok(());
                    }
                };
                let id = self.db.add(
                    &q.title,
                    &project,
                    q.priority.unwrap_or(2),
                    "",
                    due.as_deref(),
                )?;
                self.mode = Mode::Normal;
                self.reload()?;
                self.select_id(id);
                self.status = Some(format!("added #{id}"));
            }
            _ => {}
        }
        Ok(())
    }

    fn on_modify(&mut self, key: KeyEvent) -> Result<()> {
        let f = &mut self.modify_field;
        match key.code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Tab | KeyCode::Down => *f = (*f + 1) % MODIFY_FIELDS.len(),
            KeyCode::BackTab | KeyCode::Up => {
                *f = (*f + MODIFY_FIELDS.len() - 1) % MODIFY_FIELDS.len();
            }
            KeyCode::Backspace => {
                self.modify[*f].pop();
            }
            KeyCode::Char(c) => self.modify[*f].push(c),
            KeyCode::Enter => {
                let Some(id) = self.selected_id() else {
                    self.mode = Mode::Normal;
                    return Ok(());
                };
                let [title, project, prio, due] = &self.modify;
                let (title, project) = (title.trim(), project.trim());
                let prio: i64 = match prio.trim().parse() {
                    Ok(p @ 1..=3) => p,
                    _ => {
                        self.status = Some("priority must be 1, 2 or 3".into());
                        return Ok(());
                    }
                };
                if title.is_empty() {
                    self.status = Some("title is empty".into());
                    return Ok(());
                }
                let due = match self.db.resolve_due(due) {
                    Ok(d) => d,
                    Err(e) => {
                        self.status = Some(format!("error: {e}"));
                        return Ok(());
                    }
                };
                let project = if project.is_empty() { "inbox" } else { project };
                self.db.update(
                    id,
                    &Changes {
                        title: Some(title),
                        project: Some(project),
                        priority: Some(prio),
                        due: Some(due),
                    },
                )?;
                self.mode = Mode::Normal;
                self.reload()?;
                self.select_id(id);
                self.status = Some(format!("updated #{id}"));
            }
            _ => {}
        }
        Ok(())
    }

    fn on_confirm(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('y' | 'Y') => {
                self.mode = Mode::Normal;
                if let Some(id) = self.selected_id() {
                    let t = self.db.delete(id)?;
                    self.status = Some(format!("deleted #{} (u to undo)", t.id));
                    self.reload()?;
                }
            }
            KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => self.mode = Mode::Normal,
            _ => {}
        }
        Ok(())
    }

    fn suspend_and_edit(&mut self, terminal: &mut DefaultTerminal, id: i64) -> Result<()> {
        ratatui::restore();
        let res = edit_note(&self.db, id);
        // Always bring the TUI back, even if the editor failed.
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen)?;
        terminal.clear()?;
        let changed = res?;
        self.reload()?;
        self.select_id(id);
        self.status = Some(
            if changed {
                "note saved"
            } else {
                "note unchanged"
            }
            .into(),
        );
        Ok(())
    }
}

/// Opens a task's notes in `$EDITOR` and saves them back. Returns whether they changed.
/// Shared by the TUI (`e`) and the CLI (`t note <id>`).
pub fn edit_note(db: &Db, id: i64) -> Result<bool> {
    let task = db.require(id)?;
    // $TMPDIR on macOS is per-user (0700), unlike /tmp.
    let path = std::env::temp_dir().join(format!("rtask_note_{id}.md"));
    std::fs::write(&path, &task.notes).with_context(|| format!("writing {}", path.display()))?;
    let result = run_editor(&path).and_then(|()| {
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    });
    let _ = std::fs::remove_file(&path);
    let notes = result?;
    let notes = notes.trim_end();
    if notes == task.notes {
        return Ok(false);
    }
    db.set_notes(id, notes)?;
    Ok(true)
}

fn run_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("EDITOR")
        .ok()
        .filter(|e| !e.trim().is_empty())
        .unwrap_or_else(|| "nvim".into());
    // $EDITOR may carry arguments, e.g. "code -w".
    let mut parts = editor.split_whitespace();
    let prog = parts.next().unwrap_or("nvim");
    let args: Vec<&str> = parts.collect();
    let status = match Command::new(prog).args(&args).arg(path).status() {
        Err(e) if e.kind() == ErrorKind::NotFound => Command::new("vi")
            .arg(path)
            .status()
            .with_context(|| format!("neither `{prog}` nor `vi` could be started"))?,
        other => other.with_context(|| format!("starting `{prog}`"))?,
    };
    if !status.success() {
        // e.g. `:cq` in vim: treat as "discard changes".
        bail!("editor exited with {status}; note not saved");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn press(app: &mut App, code: KeyCode) {
        app.on_projects(KeyEvent::from(code));
    }

    #[test]
    fn tui_undo_reverts_one_action_at_a_time() {
        let db = Db::open_at(Path::new(":memory:")).unwrap();
        let mut app = App::new(db).unwrap();
        let typed = |app: &mut App, text: &str| {
            app.db.end_batch(); // what on_key does per keypress
            app.mode = Mode::Add;
            for c in text.chars() {
                app.on_add(KeyEvent::from(KeyCode::Char(c))).unwrap();
            }
            app.on_add(KeyEvent::from(KeyCode::Enter)).unwrap();
        };
        typed(&mut app, "first #work !1");
        typed(&mut app, "second");
        assert_eq!(app.tasks.len(), 2);

        // Modify the first task's title through the dialog.
        app.db.end_batch();
        let id = app.tasks.iter().find(|t| t.title == "first").unwrap().id;
        app.select_id(id);
        app.modify = ["changed".into(), "work".into(), "1".into(), String::new()];
        app.on_modify(KeyEvent::from(KeyCode::Enter)).unwrap();
        assert_eq!(app.db.require(id).unwrap().title, "changed");

        app.db.end_batch();
        app.undo().unwrap();
        assert_eq!(app.db.require(id).unwrap().title, "first");
        assert_eq!(
            app.status.as_deref(),
            Some(format!("undo: restored #{id}").as_str())
        );
        app.undo().unwrap();
        assert_eq!(app.tasks.len(), 1, "second add undone");
        app.undo().unwrap();
        app.undo().unwrap();
        assert!(app.tasks.is_empty());
        assert_eq!(app.status.as_deref(), Some("nothing to undo"));
    }

    #[test]
    fn project_picker_filters_list() {
        let db = Db::open_at(Path::new(":memory:")).unwrap();
        db.add("a", "work", 2, "", None).unwrap();
        db.add("b", "work", 2, "", None).unwrap();
        db.add("c", "inbox", 2, "", None).unwrap();
        let mut app = App::new(db).unwrap();
        let opts = app.project_options();
        assert_eq!(
            opts,
            vec![
                (None, 3),
                (Some("inbox".into()), 1),
                (Some("work".into()), 2)
            ]
        );

        app.mode = Mode::Projects;
        press(&mut app, KeyCode::Char('G'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.project_filter.as_deref(), Some("work"));
        assert_eq!(app.tasks.len(), 2);

        // Esc leaves the filter alone; wrapping up from the top lands on the last.
        app.mode = Mode::Projects;
        app.project_cursor = 0;
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.project_cursor, 2);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.project_filter.as_deref(), Some("work"));
    }
}
