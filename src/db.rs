//! Task storage: one tab-separated text file plus an append-only undo log.
//!
//! ```text
//! ~/.local/share/rtask/
//!   tasks.tsv   header, then one task per line (rewritten atomically)
//!   undo.log    one line per changed task, grouped by batch (appended)
//!   lock        held (flock) while a change is read-modified-written
//! ```
//!
//! A whole list of tasks is a few dozen KB, so reading and parsing it is
//! cheaper than opening SQLite. Writes go to a temp file that is synced and
//! renamed over the old one, so readers never take the lock and never see a
//! half-written file.

use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::cal;

const FORMAT: &str = "rtask-tasks 1";
/// How many undo groups (one CLI command, or one TUI keypress) to keep.
const UNDO_KEEP: i64 = 200;
/// The undo log is pruned to `UNDO_KEEP` groups every this many groups.
const UNDO_PRUNE_EVERY: i64 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub title: String,
    pub notes: String,
    pub project: String,
    pub priority: i64,
    pub done: bool,
    /// Unix seconds (UTC).
    pub created_at: i64,
    pub updated_at: i64,
    /// Local calendar date `YYYY-MM-DD`, or none.
    pub due: Option<String>,
    /// Days from today (local) until `due`; negative when overdue.
    /// Display-only, computed when the file is read.
    pub due_in: Option<i64>,
}

impl Task {
    fn new(
        id: i64,
        title: &str,
        project: &str,
        priority: i64,
        notes: &str,
        due: Option<&str>,
    ) -> Self {
        let now = cal::now();
        Self {
            id,
            title: title.into(),
            notes: notes.into(),
            project: project.into(),
            priority,
            done: false,
            created_at: now,
            updated_at: now,
            due: due.map(Into::into),
            due_in: None,
        }
    }

    /// `created_at` in local time, `YYYY-MM-DD HH:MM`. Computed on demand:
    /// most reads (JSON, the TUI list) never show it.
    pub fn created_local(&self) -> String {
        cal::fmt_local(self.created_at)
    }

    pub fn updated_local(&self) -> String {
        cal::fmt_local(self.updated_at)
    }

    /// Fills the display-only fields.
    fn derive(&mut self, today: i64) {
        self.due_in = self
            .due
            .as_deref()
            .and_then(cal::parse_date)
            .map(|d| d - today);
    }

    fn touch(&mut self) {
        self.updated_at = cal::now();
    }

    /// `id done priority created updated due project title notes`, tab-separated.
    fn encode(&self, out: &mut String) {
        use std::fmt::Write as _;
        let _ = write!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t",
            self.id,
            u8::from(self.done),
            self.priority,
            self.created_at,
            self.updated_at,
            self.due.as_deref().unwrap_or(""),
        );
        escape(&self.project, out);
        out.push('\t');
        escape(&self.title, out);
        out.push('\t');
        escape(&self.notes, out);
    }

    fn decode(line: &str) -> Option<Self> {
        let mut f = line.splitn(9, '\t');
        let mut next = || f.next();
        let id = next()?.parse().ok()?;
        let done = next()? == "1";
        let priority = next()?.parse().ok()?;
        let created_at = next()?.parse().ok()?;
        let updated_at = next()?.parse().ok()?;
        let due = Some(next()?).filter(|d| !d.is_empty()).map(Into::into);
        let project = unescape(next()?);
        let title = unescape(next()?);
        let notes = unescape(next()?);
        Some(Self {
            id,
            title,
            notes,
            project,
            priority,
            done,
            created_at,
            updated_at,
            due,
            due_in: None,
        })
    }
}

fn escape(s: &str, out: &mut String) {
    if !s.contains(['\\', '\t', '\n', '\r']) {
        out.push_str(s);
        return;
    }
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
}

fn unescape(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(o) => out.push(o),
            None => out.push('\\'),
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct Filter<'a> {
    pub include_done: bool,
    pub project: Option<&'a str>,
}

/// Fields to change in `update`; `None` leaves a field as is.
/// `due: Some(None)` clears the due date.
#[derive(Debug, Default)]
pub struct Changes<'a> {
    pub title: Option<&'a str>,
    pub project: Option<&'a str>,
    pub priority: Option<i64>,
    pub due: Option<Option<String>>,
}

impl Changes<'_> {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.project.is_none()
            && self.priority.is_none()
            && self.due.is_none()
    }
}

/// What `undo` did to one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reverted {
    /// The task was added by the undone change, so it was removed.
    Removed(i64),
    /// The task was put back as it was before the change.
    Restored(i64),
}

/// `restored #3, removed #7`, or `nothing to undo`.
pub fn undo_summary(r: &[Reverted]) -> String {
    if r.is_empty() {
        return "nothing to undo".into();
    }
    r.iter()
        .map(|x| match x {
            Reverted::Removed(id) => format!("removed #{id}"),
            Reverted::Restored(id) => format!("restored #{id}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Everything in `tasks.tsv`.
struct Data {
    next_id: i64,
    /// Last undo group handed out; the next one is `last_batch + 1`.
    last_batch: i64,
    tasks: Vec<Task>,
}

impl Data {
    fn find(&mut self, id: i64) -> Result<&mut Task> {
        self.tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("no task with id {id}"))
    }

    fn encode(&self) -> String {
        let mut out = String::with_capacity(64 + self.tasks.len() * 96);
        out.push_str(&format!(
            "{FORMAT}\tnext_id={}\tlast_batch={}\n",
            self.next_id, self.last_batch
        ));
        for t in &self.tasks {
            t.encode(&mut out);
            out.push('\n');
        }
        out
    }

    fn decode(text: &str, path: &Path) -> Result<Self> {
        let mut lines = text.lines();
        let header = lines.next().unwrap_or_default();
        let mut parts = header.split('\t');
        if parts.next() != Some(FORMAT) {
            bail!("{}: not an rtask file (header {header:?})", path.display());
        }
        let mut data = Self {
            next_id: 1,
            last_batch: 0,
            tasks: Vec::new(),
        };
        for kv in parts {
            match kv.split_once('=') {
                Some(("next_id", v)) => data.next_id = v.parse()?,
                Some(("last_batch", v)) => data.last_batch = v.parse()?,
                _ => {}
            }
        }
        for (n, line) in lines.enumerate().filter(|(_, l)| !l.is_empty()) {
            let t = Task::decode(line)
                .with_context(|| format!("{}: bad task on line {}", path.display(), n + 2))?;
            data.tasks.push(t);
        }
        Ok(data)
    }
}

/// One undo-log line: a task's state before a change, or just its id when
/// the change created it.
struct UndoRow {
    batch: i64,
    task_id: i64,
    before: Option<Task>,
}

impl UndoRow {
    fn encode(&self, out: &mut String) {
        match &self.before {
            Some(t) => {
                out.push_str(&format!("{}\t1\t", self.batch));
                t.encode(out);
            }
            None => out.push_str(&format!("{}\t0\t{}", self.batch, self.task_id)),
        }
        out.push('\n');
    }

    fn decode(line: &str) -> Option<Self> {
        let (batch, rest) = line.split_once('\t')?;
        let (existed, rest) = rest.split_once('\t')?;
        let batch = batch.parse().ok()?;
        Some(if existed == "1" {
            let t = Task::decode(rest)?;
            Self {
                batch,
                task_id: t.id,
                before: Some(t),
            }
        } else {
            Self {
                batch,
                task_id: rest.parse().ok()?,
                before: None,
            }
        })
    }
}

pub struct Db {
    dir: PathBuf,
    /// Undo group that changes made through this handle go into; allocated
    /// on the first change and cleared by `end_batch`.
    batch: Cell<Option<i64>>,
}

pub fn default_dir() -> Result<PathBuf> {
    // Fixed XDG-style path on every OS (not dirs::data_dir, which is
    // ~/Library/Application Support on macOS).
    let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot determine home directory"))?;
    Ok(home.join(".local/share/rtask"))
}

impl Db {
    pub fn open() -> Result<Self> {
        let db = Self::open_at(&default_dir()?)?;
        db.import_sqlite()?;
        Ok(db)
    }

    /// Uses `dir` for the data files, creating it if needed.
    pub fn open_at(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            batch: Cell::new(None),
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn load(&self) -> Result<Data> {
        let path = self.path("tasks.tsv");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(Data {
                    next_id: 1,
                    last_batch: 0,
                    tasks: Vec::new(),
                });
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut data = Data::decode(&text, &path)?;
        let today = cal::today();
        for t in &mut data.tasks {
            t.derive(today);
        }
        Ok(data)
    }

    /// Writes `contents` to `name` atomically: temp file, fsync, rename.
    fn replace(&self, name: &str, contents: &str) -> Result<()> {
        let path = self.path(name);
        let tmp = self.path(&format!("{name}.tmp"));
        let mut f = File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(contents.as_bytes())?;
        // Plain fsync, as SQLite does by default. Rust's sync_data/sync_all
        // use F_FULLFSYNC on macOS, which also flushes the drive's cache and
        // cost ~3ms per write here (vs ~0.1ms).
        if unsafe { libc::fsync(std::os::fd::AsRawFd::as_raw_fd(&f)) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("syncing {}", tmp.display()));
        }
        fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }

    /// Exclusive lock for a read-modify-write; released when dropped.
    fn lock(&self) -> Result<File> {
        let path = self.path("lock");
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        f.lock()
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(f)
    }

    /// Runs `f` on the current data under the lock. `f` pushes the previous
    /// state of each task it changes onto the undo list; if it pushed
    /// anything, the undo rows are appended and the data saved.
    fn change<T>(&self, f: impl FnOnce(&mut Data, &mut Vec<UndoRow>) -> Result<T>) -> Result<T> {
        let _lock = self.lock()?;
        let mut data = self.load()?;
        let mut undo = Vec::new();
        let out = f(&mut data, &mut undo)?;
        if undo.is_empty() {
            return Ok(out);
        }
        let batch = match self.batch.get() {
            Some(b) => b,
            None => {
                data.last_batch += 1;
                self.batch.set(Some(data.last_batch));
                data.last_batch
            }
        };
        // Undo rows first: if the save then fails, undoing restores the state
        // the task is still in, which is harmless.
        let mut log = String::new();
        for mut row in undo {
            row.batch = batch;
            row.encode(&mut log);
        }
        let path = self.path("undo.log");
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(log.as_bytes()))
            .with_context(|| format!("appending to {}", path.display()))?;
        self.replace("tasks.tsv", &data.encode())?;
        if batch % UNDO_PRUNE_EVERY == 0 {
            let keep: Vec<UndoRow> = self
                .read_undo()?
                .into_iter()
                .filter(|r| r.batch > batch - UNDO_KEEP)
                .collect();
            self.write_undo(&keep)?;
        }
        Ok(out)
    }

    fn read_undo(&self) -> Result<Vec<UndoRow>> {
        let path = self.path("undo.log");
        match fs::read_to_string(&path) {
            // Only newline-terminated lines: a crash mid-append can leave a
            // cut-off last line that would still parse, with truncated notes.
            Ok(text) => Ok(text
                .split_inclusive('\n')
                .filter_map(|l| l.strip_suffix('\n'))
                .filter_map(UndoRow::decode)
                .collect()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn write_undo(&self, rows: &[UndoRow]) -> Result<()> {
        let mut out = String::new();
        for r in rows {
            r.encode(&mut out);
        }
        self.replace("undo.log", &out)
    }

    pub fn add(
        &self,
        title: &str,
        project: &str,
        priority: i64,
        notes: &str,
        due: Option<&str>,
    ) -> Result<i64> {
        self.change(|data, undo| {
            let id = data.next_id;
            data.next_id += 1;
            data.tasks
                .push(Task::new(id, title, project, priority, notes, due));
            undo.push(UndoRow {
                batch: 0,
                task_id: id,
                before: None,
            });
            Ok(id)
        })
    }

    /// Makes the next change start a new undo group. The TUI calls this per
    /// keypress; a CLI command is one group because it is one process.
    pub fn end_batch(&self) {
        self.batch.set(None);
    }

    /// Changes task `id` with `f`, saving its previous state for undo.
    fn edit<T>(&self, id: i64, f: impl FnOnce(&mut Task) -> T) -> Result<T> {
        self.change(|data, undo| {
            let t = data.find(id)?;
            undo.push(UndoRow {
                batch: 0,
                task_id: id,
                before: Some(t.clone()),
            });
            let out = f(t);
            t.touch();
            Ok(out)
        })
    }

    /// Reverts the most recent undo group and returns what it did per task.
    pub fn undo(&self) -> Result<Vec<Reverted>> {
        let _lock = self.lock()?;
        let rows = self.read_undo()?;
        let Some(batch) = rows.iter().map(|r| r.batch).max() else {
            return Ok(Vec::new());
        };
        let (mine, rest): (Vec<UndoRow>, Vec<UndoRow>) =
            rows.into_iter().partition(|r| r.batch == batch);
        let mut data = self.load()?;
        // Newest first, so a task changed twice ends at its oldest state.
        for row in mine.iter().rev() {
            data.tasks.retain(|t| t.id != row.task_id);
            if let Some(t) = &row.before {
                data.tasks.push(t.clone());
            }
        }
        data.tasks.sort_by_key(|t| t.id);
        self.replace("tasks.tsv", &data.encode())?;
        self.write_undo(&rest)?;
        self.batch.set(None);
        // One entry per task, oldest change first.
        let mut out: Vec<Reverted> = Vec::new();
        for row in &mine {
            if out.iter().all(|r| match r {
                Reverted::Removed(x) | Reverted::Restored(x) => *x != row.task_id,
            }) {
                out.push(match row.before {
                    Some(_) => Reverted::Restored(row.task_id),
                    None => Reverted::Removed(row.task_id),
                });
            }
        }
        Ok(out)
    }

    pub fn list(&self, f: &Filter) -> Result<Vec<Task>> {
        let mut tasks = self.load()?.tasks;
        tasks.retain(|t| (f.include_done || !t.done) && f.project.is_none_or(|p| t.project == p));
        // Pending first, then priority, then soonest due (undated last), then id.
        tasks.sort_by(|a, b| {
            (a.done, a.priority, a.due.is_none(), &a.due, a.id).cmp(&(
                b.done,
                b.priority,
                b.due.is_none(),
                &b.due,
                b.id,
            ))
        });
        Ok(tasks)
    }

    pub fn get(&self, id: i64) -> Result<Option<Task>> {
        Ok(self.load()?.tasks.into_iter().find(|t| t.id == id))
    }

    pub fn require(&self, id: i64) -> Result<Task> {
        self.get(id)?.ok_or_else(|| anyhow!("no task with id {id}"))
    }

    /// Flips completion and returns the new state.
    pub fn toggle_done(&self, id: i64) -> Result<bool> {
        self.edit(id, |t| {
            t.done = !t.done;
            t.done
        })
    }

    /// Marks a task done or not done. Returns false, and changes nothing,
    /// when it already was.
    pub fn set_done(&self, id: i64, done: bool) -> Result<bool> {
        if self.require(id)?.done == done {
            return Ok(false);
        }
        self.edit(id, |t| t.done = done)?;
        Ok(true)
    }

    pub fn delete(&self, id: i64) -> Result<Task> {
        self.change(|data, undo| {
            let i = data
                .tasks
                .iter()
                .position(|t| t.id == id)
                .ok_or_else(|| anyhow!("no task with id {id}"))?;
            let t = data.tasks.remove(i);
            undo.push(UndoRow {
                batch: 0,
                task_id: id,
                before: Some(t.clone()),
            });
            Ok(t)
        })
    }

    pub fn update(&self, id: i64, c: &Changes) -> Result<()> {
        self.edit(id, |t| {
            if let Some(v) = c.title {
                t.title = v.into();
            }
            if let Some(v) = c.project {
                t.project = v.into();
            }
            if let Some(v) = c.priority {
                t.priority = v;
            }
            if let Some(v) = &c.due {
                t.due.clone_from(v);
            }
        })
    }

    pub fn set_notes(&self, id: i64, notes: &str) -> Result<()> {
        self.edit(id, |t| t.notes = notes.into())
    }

    pub fn projects(&self) -> Result<Vec<String>> {
        let mut p: Vec<String> = self.load()?.tasks.into_iter().map(|t| t.project).collect();
        p.sort_unstable();
        p.dedup();
        Ok(p)
    }

    /// Turns a due-date expression into a local `YYYY-MM-DD`.
    /// `none` / `-` / empty clears it (returns `Ok(None)`).
    pub fn resolve_due(&self, input: &str) -> Result<Option<String>> {
        resolve_due_at(input, cal::today())
    }

    /// One-time move from the SQLite database used before v0.2. Runs only
    /// when `tasks.tsv` does not exist yet and `tasks.db` does; reads it with
    /// the `sqlite3` CLI and leaves it in place. Undo history is not carried
    /// over.
    fn import_sqlite(&self) -> Result<()> {
        let old = self.path("tasks.db");
        if self.path("tasks.tsv").exists() || !old.exists() {
            return Ok(());
        }
        // Re-check under the lock: two first runs at once import only once.
        let _lock = self.lock()?;
        if self.path("tasks.tsv").exists() {
            return Ok(());
        }
        // hex() keeps text with tabs/newlines intact through the CLI's output.
        const SQL: &str =
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'tasks'), 0);
            SELECT id, hex(title), hex(notes), hex(project), priority, done,
                   CAST(strftime('%s', created_at) AS INTEGER),
                   CAST(strftime('%s', updated_at) AS INTEGER), COALESCE(due, '')
            FROM tasks ORDER BY id;";
        let out = std::process::Command::new("sqlite3")
            // Not -readonly: that cannot open a WAL database whose -shm file is
            // gone (the normal state after a clean close). The SQL only reads.
            // -init /dev/null keeps a ~/.sqliterc from changing the output.
            .args(["-batch", "-init", "/dev/null", "-separator", "\t"])
            .arg(&old)
            .arg(SQL)
            .output()
            .context("running `sqlite3` to import the old tasks.db (is it installed?)")?;
        if !out.status.success() {
            bail!(
                "importing {}: {}",
                old.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let text = String::from_utf8(out.stdout)?;
        let mut lines = text.lines();
        let seq: i64 = lines.next().unwrap_or("0").trim().parse()?;
        let mut data = Data {
            next_id: seq + 1,
            last_batch: 0,
            tasks: Vec::new(),
        };
        for line in lines {
            let f: Vec<&str> = line.split('\t').collect();
            let [
                id,
                title,
                notes,
                project,
                priority,
                done,
                created,
                updated,
                due,
            ] = f[..]
            else {
                bail!("importing {}: unexpected row {line:?}", old.display());
            };
            let id: i64 = id.parse()?;
            data.next_id = data.next_id.max(id + 1);
            data.tasks.push(Task {
                id,
                title: unhex(title)?,
                notes: unhex(notes)?,
                project: unhex(project)?,
                priority: priority.parse()?,
                done: done == "1",
                created_at: created.parse()?,
                updated_at: updated.parse()?,
                due: Some(due).filter(|d| !d.is_empty()).map(Into::into),
                due_in: None,
            });
        }
        self.replace("tasks.tsv", &data.encode())?;
        eprintln!(
            "rtask: imported {} tasks from {} (left in place; safe to delete)",
            data.tasks.len(),
            old.display()
        );
        Ok(())
    }
}

fn unhex(s: &str) -> Result<String> {
    let bytes = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2).unwrap_or("?"), 16))
        .collect::<Result<Vec<u8>, _>>()?;
    Ok(String::from_utf8(bytes)?)
}

/// `resolve_due` with "today" given, for tests.
fn resolve_due_at(input: &str, today: i64) -> Result<Option<String>> {
    let s = input.trim().trim_start_matches('@').to_lowercase();
    if matches!(s.as_str(), "" | "none" | "-" | "clear") {
        return Ok(None);
    }
    let days = match due_spec(&s) {
        Some(DueSpec::Iso(d)) => {
            cal::parse_date(&d).ok_or_else(|| anyhow!("invalid due date '{input}'"))?
        }
        Some(DueSpec::Days(n)) => today + n,
        Some(DueSpec::Months(n)) => cal::add_months(today, n),
        Some(DueSpec::NextWeekday(w)) => {
            // Strictly after today, like SQLite's '+1 days', 'weekday N'.
            let from = today + 1;
            from + (w - cal::weekday(from)).rem_euclid(7)
        }
        None => bail!(
            "invalid due date '{input}': use YYYY-MM-DD, today, tomorrow, +3d, +2w, +1m or mon..sun"
        ),
    };
    Ok(Some(cal::fmt_date(days)))
}

enum DueSpec {
    Iso(String),
    Days(i64),
    Months(i64),
    /// Sunday = 0.
    NextWeekday(i64),
}

/// Sunday = 0. Any prefix of 3+ letters matches.
const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

/// Syntax-only classification of a due expression (lowercase, no `@`).
fn due_spec(s: &str) -> Option<DueSpec> {
    match s {
        "today" | "tod" => return Some(DueSpec::Days(0)),
        "tomorrow" | "tom" | "tmr" => return Some(DueSpec::Days(1)),
        _ => {}
    }
    let b = s.as_bytes();
    if b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return Some(DueSpec::Iso(s.to_string()));
    }
    // Next occurrence of a weekday, strictly after today: "fri", "friday".
    if s.len() >= 3
        && let Some(n) = WEEKDAYS.iter().position(|d| d.starts_with(s))
    {
        return Some(DueSpec::NextWeekday(n as i64));
    }
    // Relative: +3, +3d, +2w, +1m
    let rest = s.strip_prefix('+')?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let n: i64 = rest[..digits].parse().ok()?;
    match &rest[digits..] {
        "" | "d" => Some(DueSpec::Days(n)),
        "w" => Some(DueSpec::Days(n.checked_mul(7)?)),
        "m" => Some(DueSpec::Months(n)),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct QuickAdd {
    pub title: String,
    pub project: Option<String>,
    pub priority: Option<i64>,
    /// Raw due expression from `@...`; resolve with `Db::resolve_due`.
    pub due: Option<String>,
}

/// Parses `Fix deploy #work !1 @fri` into title / project / priority / due.
/// Tokens that are not a bare `#name`, `!1`..`!3` or a due-date-shaped `@...`
/// stay in the title (so `@bob` is kept); if a tag repeats, the last one wins.
pub fn parse_quick_add(input: &str) -> QuickAdd {
    let mut words = Vec::new();
    let mut project = None;
    let mut priority = None;
    let mut due = None;
    for w in input.split_whitespace() {
        if let Some(p) = w.strip_prefix('#').filter(|p| !p.is_empty()) {
            project = Some(p.to_string());
        } else if let Some(n) = w
            .strip_prefix('!')
            .and_then(|n| n.parse::<i64>().ok())
            .filter(|n| (1..=3).contains(n))
        {
            priority = Some(n);
        } else if let Some(d) = w
            .strip_prefix('@')
            .filter(|d| d.eq_ignore_ascii_case("none") || due_spec(&d.to_lowercase()).is_some())
        {
            due = Some(d.to_string());
        } else {
            words.push(w);
        }
    }
    QuickAdd {
        title: words.join(" "),
        project,
        priority,
        due,
    }
}

/// A database in a fresh temporary directory, for tests.
#[cfg(test)]
pub fn test_db() -> Db {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rtask-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    Db::open_at(&dir).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_full() {
        let q = parse_quick_add("Fix deploy #work !1 @fri");
        assert_eq!(q.title, "Fix deploy");
        assert_eq!(q.project.as_deref(), Some("work"));
        assert_eq!(q.priority, Some(1));
        assert_eq!(q.due.as_deref(), Some("fri"));
    }

    #[test]
    fn parse_plain_and_edge_cases() {
        assert_eq!(
            parse_quick_add("  just a title "),
            QuickAdd {
                title: "just a title".into(),
                project: None,
                priority: None,
                due: None
            }
        );
        let q = parse_quick_add("a #x #y !4 # b @bob @2026-12-20");
        assert_eq!(q.title, "a !4 # b @bob");
        assert_eq!(q.project.as_deref(), Some("y"));
        assert_eq!(q.priority, None);
        assert_eq!(q.due.as_deref(), Some("2026-12-20"));
    }

    /// Expected dates are what SQLite's `date('now', ...)` gave for the same
    /// input when "now" was Monday 2026-12-14.
    #[test]
    fn due_resolution() {
        let mon = cal::parse_date("2026-12-14").unwrap();
        let r = |s: &str| resolve_due_at(s, mon).unwrap();
        let d = |s: &str| Some(s.to_string());
        assert_eq!(r("today"), d("2026-12-14"));
        assert_eq!(r("tomorrow"), d("2026-12-15"));
        assert_eq!(r("+3d"), d("2026-12-17"));
        assert_eq!(r("+3"), r("+3d"));
        assert_eq!(r("+2w"), d("2026-12-28"));
        assert_eq!(r("+1m"), d("2027-01-14"));
        assert_eq!(r("@2026-12-20"), d("2026-12-20"));
        assert_eq!(r("none"), None);
        assert_eq!(r("fri"), d("2026-12-18"));
        assert_eq!(r("Friday"), r("fri"));
        assert_eq!(r("mon"), d("2026-12-21"), "strictly after today");
        let fri = cal::parse_date("2026-12-18").unwrap();
        assert_eq!(resolve_due_at("fri", fri).unwrap(), d("2026-12-25"));
        let jan31 = cal::parse_date("2026-01-31").unwrap();
        assert_eq!(resolve_due_at("+1m", jan31).unwrap(), d("2026-03-03"));
        for bad in ["2026-02-30", "2026-13-01", "soon", "+3x", "frx"] {
            assert!(
                resolve_due_at(bad, mon).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    #[test]
    fn escaping_roundtrip() {
        let db = test_db();
        let nasty = "tab\there\nnew\\line\r\\t literal";
        let id = db.add(nasty, "p\tq", 1, nasty, None).unwrap();
        let t = db.require(id).unwrap();
        assert_eq!((t.title.as_str(), t.project.as_str()), (nasty, "p\tq"));
        assert_eq!(t.notes, nasty);
        let raw = fs::read_to_string(db.path("tasks.tsv")).unwrap();
        assert_eq!(raw.lines().count(), 2, "header + one line per task");
    }

    #[test]
    fn crud_roundtrip() {
        let db = test_db();
        let id = db.add("t", "inbox", 2, "", Some("2026-12-20")).unwrap();
        assert!(db.toggle_done(id).unwrap());
        assert!(db.list(&Filter::default()).unwrap().is_empty());
        assert_eq!(
            db.list(&Filter {
                include_done: true,
                project: None
            })
            .unwrap()
            .len(),
            1
        );
        assert!(!db.toggle_done(id).unwrap());

        assert_eq!(db.delete(id).unwrap().id, id);
        assert!(db.get(id).unwrap().is_none());
        assert!(db.delete(999).is_err());
        // Ids are never reused, as with SQLite AUTOINCREMENT.
        assert_eq!(db.add("u", "inbox", 2, "", None).unwrap(), id + 1);
    }

    #[test]
    fn list_order() {
        let db = test_db();
        let a = db.add("low", "x", 3, "", None).unwrap();
        let b = db.add("high late", "x", 1, "", Some("2030-01-02")).unwrap();
        let c = db.add("high soon", "x", 1, "", Some("2030-01-01")).unwrap();
        let d = db.add("high undated", "x", 1, "", None).unwrap();
        let e = db.add("done", "x", 1, "", None).unwrap();
        db.set_done(e, true).unwrap();
        let all = db
            .list(&Filter {
                include_done: true,
                project: None,
            })
            .unwrap();
        let ids: Vec<i64> = all.iter().map(|t| t.id).collect();
        assert_eq!(ids, [c, b, d, a, e]);
    }

    #[test]
    fn undo_reverts_each_group() {
        let db = test_db();
        assert!(db.undo().unwrap().is_empty());

        // Group 1: add.
        let id = db.add("t", "inbox", 2, "", None).unwrap();
        let original = db.require(id).unwrap();
        // Group 2: modify, notes, done (one CLI command or keypress each in
        // real use; grouped here to check multi-step rollback).
        db.end_batch();
        db.update(
            id,
            &Changes {
                title: Some("renamed"),
                priority: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        db.set_notes(id, "note").unwrap();
        assert!(db.set_done(id, true).unwrap());
        assert!(!db.set_done(id, true).unwrap(), "already done: no-op");
        // Group 3: delete.
        db.end_batch();
        db.delete(id).unwrap();

        assert_eq!(db.undo().unwrap(), vec![Reverted::Restored(id)]);
        let t = db.require(id).unwrap();
        assert_eq!(
            (t.title.as_str(), t.done, t.notes.as_str()),
            ("renamed", true, "note")
        );

        assert_eq!(db.undo().unwrap(), vec![Reverted::Restored(id)]);
        assert_eq!(
            db.require(id).unwrap(),
            original,
            "back to the state after add"
        );

        assert_eq!(db.undo().unwrap(), vec![Reverted::Removed(id)]);
        assert!(db.get(id).unwrap().is_none());
        assert!(db.undo().unwrap().is_empty());

        // A failed change leaves nothing to undo.
        assert!(db.set_notes(999, "x").is_err());
        assert!(db.undo().unwrap().is_empty());
    }

    #[test]
    fn undo_shared_between_handles() {
        // Two handles on one directory stand in for the TUI and a CLI command.
        let tui = test_db();
        let cli = Db::open_at(&tui.dir).unwrap();
        let id = tui.add("t", "inbox", 2, "", None).unwrap();
        cli.set_done(id, true).unwrap();
        assert_eq!(tui.undo().unwrap(), vec![Reverted::Restored(id)]);
        assert!(!cli.require(id).unwrap().done);
        assert_eq!(cli.undo().unwrap(), vec![Reverted::Removed(id)]);
    }

    #[test]
    fn undo_log_is_capped() {
        let db = test_db();
        for _ in 0..UNDO_KEEP + 60 {
            db.end_batch();
            db.add("t", "inbox", 2, "", None).unwrap();
        }
        let mut batches: Vec<i64> = db.read_undo().unwrap().iter().map(|r| r.batch).collect();
        batches.dedup();
        let n = batches.len() as i64;
        assert!(
            (UNDO_KEEP..UNDO_KEEP + UNDO_PRUNE_EVERY).contains(&n),
            "{n} groups kept"
        );
    }

    #[test]
    fn partial_update_and_due() {
        let db = test_db();
        let id = db.add("old", "inbox", 2, "n", None).unwrap();
        db.update(
            id,
            &Changes {
                project: Some("work"),
                priority: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        let t = db.require(id).unwrap();
        assert_eq!(
            (t.title.as_str(), t.project.as_str(), t.priority),
            ("old", "work", 1)
        );
        assert_eq!((t.due, t.due_in), (None, None));

        let today = cal::fmt_date(cal::today());
        db.update(
            id,
            &Changes {
                due: Some(Some(today.clone())),
                ..Default::default()
            },
        )
        .unwrap();
        let t = db.require(id).unwrap();
        assert_eq!(
            (t.due.as_deref(), t.due_in),
            (Some(today.as_str()), Some(0))
        );
        assert_eq!(t.created_local().len(), "YYYY-MM-DD HH:MM".len());

        // Changing something else keeps the due date; Some(None) clears it.
        db.update(
            id,
            &Changes {
                title: Some("new"),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(db.require(id).unwrap().due.is_some());
        db.update(
            id,
            &Changes {
                due: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(db.require(id).unwrap().due.is_none());

        db.set_notes(id, "# hi").unwrap();
        assert_eq!(db.require(id).unwrap().notes, "# hi");
        assert_eq!(db.projects().unwrap(), vec!["work".to_string()]);
        let only = db
            .list(&Filter {
                include_done: false,
                project: Some("inbox"),
            })
            .unwrap();
        assert!(only.is_empty());
    }

    #[test]
    fn torn_undo_line_is_ignored() {
        let db = test_db();
        let id = db.add("t", "inbox", 2, "", None).unwrap();
        db.end_batch();
        db.set_notes(id, "long note").unwrap();
        // Simulate a crash mid-append: a later snapshot cut off, no newline.
        let mut log = fs::read_to_string(db.path("undo.log")).unwrap();
        let last = log.lines().last().unwrap().to_string();
        log.push_str(&last.replacen("2\t", "3\t", 1)[..last.len() - 4]);
        fs::write(db.path("undo.log"), log).unwrap();
        assert_eq!(db.read_undo().unwrap().len(), 2);
        db.undo().unwrap();
        assert_eq!(db.require(id).unwrap().notes, "");
    }

    #[test]
    fn rejects_foreign_file() {
        let db = test_db();
        fs::write(db.path("tasks.tsv"), "something else\n").unwrap();
        assert!(db.list(&Filter::default()).is_err());
    }
}
