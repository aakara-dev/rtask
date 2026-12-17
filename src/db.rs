//! Tasks, the storage handle `Db`, quick-add and due-date parsing.
//!
//! `Db` hands each call to the backend named by the `storage` marker in the
//! data directory: the plain-text file backend (default) or SQLite (`sqlite`
//! cargo feature). See `crate::store`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::cal;
pub use crate::store::Backend;
#[cfg(feature = "sqlite")]
use crate::store::sqlite::SqliteStore;
use crate::store::{self, Snapshot, file::FileStore};

/// Above this many tasks, `rtask storage` suggests SQLite. Measured with
/// scripts/bench-storage.sh; see the README's Storage section.
pub const SQLITE_HINT_AT: usize = 2000;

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
    pub(crate) fn new(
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
    pub(crate) fn derive(&mut self, today: i64) {
        self.due_in = self
            .due
            .as_deref()
            .and_then(cal::parse_date)
            .map(|d| d - today);
    }

    pub(crate) fn touch(&mut self) {
        self.updated_at = cal::now();
    }

    /// `id done priority created updated due project title notes`, tab-separated.
    pub(crate) fn encode(&self, out: &mut String) {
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

    pub(crate) fn decode(line: &str) -> Option<Self> {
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

enum Store {
    File(FileStore),
    #[cfg(feature = "sqlite")]
    Sqlite(SqliteStore),
}

/// Runs `$e` with `$s` bound to whichever backend is open.
macro_rules! with_store {
    ($self:expr, $s:ident => $e:expr) => {
        match &$self.store {
            Store::File($s) => $e,
            #[cfg(feature = "sqlite")]
            Store::Sqlite($s) => $e,
        }
    };
}

pub struct Db {
    dir: PathBuf,
    store: Store,
}

/// What `Db::migrate` did.
pub struct Migrated {
    pub tasks: usize,
    pub undo_steps: usize,
    /// The previous backend's files, renamed to `*.bak`.
    pub backups: Vec<PathBuf>,
}

pub fn default_dir() -> Result<PathBuf> {
    // Fixed XDG-style path on every OS (not dirs::data_dir, which is
    // ~/Library/Application Support on macOS).
    let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot determine home directory"))?;
    Ok(home.join(".local/share/rtask"))
}

#[cfg(not(feature = "sqlite"))]
fn no_sqlite() -> anyhow::Error {
    anyhow!(
        "this rtask was built without SQLite storage; use a release binary or \
         `cargo install --path . --locked --features sqlite`"
    )
}

/// Asks on the terminal which backend a brand-new data directory gets.
/// File, without asking, when there is no terminal or no SQLite support.
fn ask_backend() -> Result<Backend> {
    #[cfg(feature = "sqlite")]
    {
        use std::io::{BufRead, IsTerminal, Write};
        if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
            eprint!(
                "rtask: first run. Where should tasks be stored?\n  \
                 [f] file    plain text, fastest for up to ~{SQLITE_HINT_AT} tasks (default)\n  \
                 [s] sqlite  stays fast with many more tasks\n\
                 Change it any time with `rtask storage file|sqlite`.\n\
                 Storage [F/s]: "
            );
            std::io::stderr().flush()?;
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            return Ok(match line.trim().to_ascii_lowercase().as_str() {
                "s" | "sqlite" => Backend::Sqlite,
                _ => Backend::File,
            });
        }
    }
    Ok(Backend::File)
}

impl Db {
    /// Opens the default data directory, asking for a backend on first run.
    pub fn open() -> Result<Self> {
        Self::open_in(&default_dir()?, ask_backend)
    }

    /// Opens `dir` with the backend its marker names. Without a marker,
    /// existing data keeps the file backend; an empty directory gets what
    /// `ask` returns. Writes the marker in both cases.
    fn open_in(dir: &Path, ask: impl FnOnce() -> Result<Backend>) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let backend = match store::read_marker(dir)? {
            Some(b) => b,
            None => {
                let b = if dir.join("tasks.tsv").exists() {
                    Backend::File
                } else if dir.join("tasks.db").exists() {
                    // Pre-v0.2 SQLite database: import it into tasks.tsv.
                    FileStore::new(dir).import_legacy_sqlite()?;
                    Backend::File
                } else {
                    ask()?
                };
                store::write_marker(dir, b)?;
                b
            }
        };
        Self::open_with(dir, backend)
    }

    /// File backend in `dir`, creating it if needed; reads no marker.
    #[cfg(test)]
    pub fn open_at(dir: &Path) -> Result<Self> {
        Self::open_with(dir, Backend::File)
    }

    /// `backend` in `dir`, creating the directory if needed.
    pub fn open_with(dir: &Path, backend: Backend) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let store = match backend {
            Backend::File => Store::File(FileStore::new(dir)),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite => Store::Sqlite(SqliteStore::open(dir)?),
            #[cfg(not(feature = "sqlite"))]
            Backend::Sqlite => {
                return Err(no_sqlite()).with_context(|| {
                    format!(
                        "{} says this data uses SQLite storage",
                        dir.join(store::MARKER).display()
                    )
                });
            }
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            store,
        })
    }

    pub fn backend(&self) -> Backend {
        match self.store {
            Store::File(_) => Backend::File,
            #[cfg(feature = "sqlite")]
            Store::Sqlite(_) => Backend::Sqlite,
        }
    }

    /// The file that holds the tasks.
    pub fn data_path(&self) -> PathBuf {
        self.dir.join(self.backend().files()[0])
    }

    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))] // only `migrate` uses it
    fn dump(&self) -> Result<Snapshot> {
        with_store!(self, s => s.dump())
    }

    /// Moves every task and the undo history to backend `to`. Returns
    /// `None` when `to` is already in use. The `storage` marker is the commit
    /// point: it is written only after the new store was read back and
    /// matched; the old files are then renamed to `*.bak`, not deleted.
    pub fn migrate(&mut self, to: Backend) -> Result<Option<Migrated>> {
        let from = self.backend();
        if from == to {
            return Ok(None);
        }
        #[cfg(not(feature = "sqlite"))]
        return Err(no_sqlite());
        #[cfg(feature = "sqlite")]
        {
            let _lock = store::lock(&self.dir)?;
            store::check_marker(&self.dir, from)?;
            let snap = self.dump()?;
            let target = self.dir.join(to.files()[0]);
            if target.exists() {
                bail!(
                    "{} already exists (left by an interrupted move, or copied in?); \
                     move it aside and run this again",
                    target.display()
                );
            }
            let new = match to {
                Backend::File => Store::File(FileStore::create(&self.dir, &snap)?),
                Backend::Sqlite => Store::Sqlite(SqliteStore::create(&self.dir, &snap)?),
            };
            let new = Self {
                dir: self.dir.clone(),
                store: new,
            };
            if new.dump()? != snap {
                drop(new);
                for f in to.files() {
                    let _ = fs::remove_file(self.dir.join(f));
                }
                bail!("the {to} copy did not read back the same; nothing changed");
            }
            store::write_marker(&self.dir, to)?;
            // Close the old store (SQLite checkpoints its WAL) before moving
            // its files.
            *self = new;
            let mut backups = Vec::new();
            for f in from.files() {
                let path = self.dir.join(f);
                if path.exists() {
                    let bak = self.dir.join(format!("{f}.bak"));
                    fs::rename(&path, &bak)
                        .with_context(|| format!("renaming {}", path.display()))?;
                    backups.push(bak);
                }
            }
            Ok(Some(Migrated {
                tasks: snap.tasks.len(),
                undo_steps: {
                    let mut b: Vec<i64> = snap.undo.iter().map(|r| r.batch).collect();
                    b.dedup();
                    b.len()
                },
                backups,
            }))
        }
    }

    pub fn add(
        &self,
        title: &str,
        project: &str,
        priority: i64,
        notes: &str,
        due: Option<&str>,
    ) -> Result<i64> {
        with_store!(self, s => s.add(title, project, priority, notes, due))
    }

    /// Makes the next change start a new undo group. The TUI calls this per
    /// keypress; a CLI command is one group because it is one process.
    pub fn end_batch(&self) {
        with_store!(self, s => s.end_batch())
    }

    /// Changes task `id` with `f`, saving its previous state for undo.
    fn edit<T>(&self, id: i64, f: impl FnOnce(&mut Task) -> T) -> Result<T> {
        with_store!(self, s => s.edit(id, f))
    }

    /// Reverts the most recent undo group and returns what it did per task.
    pub fn undo(&self) -> Result<Vec<Reverted>> {
        with_store!(self, s => s.undo())
    }

    /// Pending first, then priority, then soonest due (undated last), then id.
    pub fn list(&self, f: &Filter) -> Result<Vec<Task>> {
        with_store!(self, s => s.list(f))
    }

    pub fn get(&self, id: i64) -> Result<Option<Task>> {
        with_store!(self, s => s.get(id))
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
        with_store!(self, s => s.delete(id))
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
        with_store!(self, s => s.projects())
    }

    /// Turns a due-date expression into a local `YYYY-MM-DD`.
    /// `none` / `-` / empty clears it (returns `Ok(None)`).
    pub fn resolve_due(&self, input: &str) -> Result<Option<String>> {
        resolve_due_at(input, cal::today())
    }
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

/// A fresh temporary directory, for tests.
#[cfg(test)]
pub fn test_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rtask-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

/// A file-backed database in a fresh temporary directory, for tests.
#[cfg(test)]
pub fn test_db() -> Db {
    Db::open_at(&test_dir()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::UNDO_KEEP;
    use crate::store::file::UNDO_PRUNE_EVERY;

    /// One fresh database per compiled-in backend.
    fn stores() -> Vec<Db> {
        let mut v = vec![Backend::File];
        if cfg!(feature = "sqlite") {
            v.push(Backend::Sqlite);
        }
        v.into_iter()
            .map(|b| Db::open_with(&test_dir(), b).unwrap())
            .collect()
    }

    fn undo_groups(db: &Db) -> i64 {
        let mut b: Vec<i64> = db.dump().unwrap().undo.iter().map(|r| r.batch).collect();
        b.dedup();
        b.len() as i64
    }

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
        for db in stores() {
            let nasty = "tab\there\nnew\\line\r\\t literal";
            let id = db.add(nasty, "p\tq", 1, nasty, None).unwrap();
            let t = db.require(id).unwrap();
            assert_eq!((t.title.as_str(), t.project.as_str()), (nasty, "p\tq"));
            assert_eq!(t.notes, nasty);
            if db.backend() == Backend::File {
                let raw = fs::read_to_string(db.data_path()).unwrap();
                assert_eq!(raw.lines().count(), 2, "header + one line per task");
            }
        }
    }

    #[test]
    fn crud_roundtrip() {
        for db in stores() {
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
    }

    #[test]
    fn list_order() {
        for db in stores() {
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
            assert_eq!(ids, [c, b, d, a, e], "{}", db.backend());
        }
    }

    #[test]
    fn undo_reverts_each_group() {
        for db in stores() {
            assert!(db.undo().unwrap().is_empty());

            // Group 1: add.
            let id = db.add("t", "inbox", 2, "", None).unwrap();
            let original = db.require(id).unwrap();
            // Group 2: modify, notes, done (one CLI command or keypress each
            // in real use; grouped here to check multi-step rollback).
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
    }

    #[test]
    fn undo_shared_between_handles() {
        // Two handles on one directory stand in for the TUI and a CLI command.
        for tui in stores() {
            let cli = Db::open_with(&tui.dir, tui.backend()).unwrap();
            let id = tui.add("t", "inbox", 2, "", None).unwrap();
            cli.set_done(id, true).unwrap();
            assert_eq!(tui.undo().unwrap(), vec![Reverted::Restored(id)]);
            assert!(!cli.require(id).unwrap().done);
            assert_eq!(cli.undo().unwrap(), vec![Reverted::Removed(id)]);
        }
    }

    #[test]
    fn undo_log_is_capped() {
        for db in stores() {
            for _ in 0..UNDO_KEEP + 60 {
                db.end_batch();
                db.add("t", "inbox", 2, "", None).unwrap();
            }
            let n = undo_groups(&db);
            assert!(
                (UNDO_KEEP..UNDO_KEEP + UNDO_PRUNE_EVERY).contains(&n),
                "{}: {n} groups kept",
                db.backend()
            );
        }
    }

    #[test]
    fn partial_update_and_due() {
        for db in stores() {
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
    }

    #[test]
    fn torn_undo_line_is_ignored() {
        let db = test_db();
        let id = db.add("t", "inbox", 2, "", None).unwrap();
        db.end_batch();
        db.set_notes(id, "long note").unwrap();
        // Simulate a crash mid-append: a later snapshot cut off, no newline.
        let path = db.dir.join("undo.log");
        let mut log = fs::read_to_string(&path).unwrap();
        let last = log.lines().last().unwrap().to_string();
        log.push_str(&last.replacen("2\t", "3\t", 1)[..last.len() - 4]);
        fs::write(&path, log).unwrap();
        assert_eq!(db.dump().unwrap().undo.len(), 2);
        db.undo().unwrap();
        assert_eq!(db.require(id).unwrap().notes, "");
    }

    #[test]
    fn rejects_foreign_file() {
        let db = test_db();
        fs::write(db.data_path(), "something else\n").unwrap();
        assert!(db.list(&Filter::default()).is_err());
    }

    #[test]
    fn first_run_asks_only_for_an_empty_dir() {
        let dir = test_dir();
        let db = Db::open_in(&dir, || Ok(Backend::File)).unwrap();
        assert_eq!(store::read_marker(&dir).unwrap(), Some(Backend::File));
        db.add("t", "inbox", 2, "", None).unwrap();
        // The marker decides from now on; `ask` is not called again.
        Db::open_in(&dir, || panic!("asked twice")).unwrap();

        // Data from before the marker existed keeps the file backend.
        let old = test_dir();
        Db::open_at(&old)
            .unwrap()
            .add("t", "inbox", 2, "", None)
            .unwrap();
        let db = Db::open_in(&old, || panic!("asked with data present")).unwrap();
        assert_eq!(db.backend(), Backend::File);
        assert_eq!(store::read_marker(&old).unwrap(), Some(Backend::File));
    }

    #[cfg(not(feature = "sqlite"))]
    #[test]
    fn sqlite_marker_without_feature_is_a_clear_error() {
        let dir = test_dir();
        fs::create_dir_all(&dir).unwrap();
        store::write_marker(&dir, Backend::Sqlite).unwrap();
        let err = format!(
            "{:#}",
            Db::open_in(&dir, || Ok(Backend::File)).err().unwrap()
        );
        assert!(err.contains("built without SQLite"), "{err}");
        let mut db = test_db();
        assert!(db.migrate(Backend::Sqlite).is_err());
        assert!(db.migrate(Backend::File).unwrap().is_none());
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn first_run_can_pick_sqlite() {
        let dir = test_dir();
        let db = Db::open_in(&dir, || Ok(Backend::Sqlite)).unwrap();
        assert_eq!(db.backend(), Backend::Sqlite);
        assert!(dir.join("tasks.sqlite3").exists());
        assert!(!dir.join("tasks.tsv").exists());
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn migrate_roundtrip_keeps_tasks_and_undo() {
        let mut db = Db::open_in(&test_dir(), || Ok(Backend::File)).unwrap();
        let a = db
            .add("a\tb", "work", 1, "line1\nline2", Some("2030-01-01"))
            .unwrap();
        db.end_batch();
        let b = db.add("b", "home", 3, "", None).unwrap();
        db.end_batch();
        db.delete(a).unwrap();
        db.end_batch();
        db.set_notes(b, "changed").unwrap();
        let before = db.dump().unwrap();

        let m = db.migrate(Backend::Sqlite).unwrap().unwrap();
        assert_eq!((m.tasks, m.undo_steps), (1, 4));
        assert_eq!(db.backend(), Backend::Sqlite);
        assert_eq!(store::read_marker(&db.dir).unwrap(), Some(Backend::Sqlite));
        assert!(db.dir.join("tasks.tsv.bak").exists() && !db.dir.join("tasks.tsv").exists());
        assert_eq!(db.dump().unwrap(), before);
        assert!(db.migrate(Backend::Sqlite).unwrap().is_none(), "no-op");

        // Undo goes on where the file backend left off.
        assert_eq!(db.undo().unwrap(), vec![Reverted::Restored(b)]);
        assert_eq!(db.require(b).unwrap().notes, "");
        assert_eq!(db.undo().unwrap(), vec![Reverted::Restored(a)]);
        assert_eq!(db.require(a).unwrap().title, "a\tb");
        assert_eq!(db.add("c", "x", 2, "", None).unwrap(), b + 1);
        let mid = db.dump().unwrap();

        let m = db.migrate(Backend::File).unwrap().unwrap();
        assert_eq!(m.backups, vec![db.dir.join("tasks.sqlite3.bak")]);
        assert_eq!(db.backend(), Backend::File);
        assert_eq!(db.dump().unwrap(), mid);
        // Reopening follows the marker.
        let again = Db::open_in(&db.dir, || panic!("asked")).unwrap();
        assert_eq!(again.backend(), Backend::File);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn stale_handle_refuses_to_write_after_migrate() {
        let dir = test_dir();
        let mut cli = Db::open_in(&dir, || Ok(Backend::File)).unwrap();
        let tui = Db::open_in(&dir, || panic!("asked")).unwrap();
        let id = cli.add("t", "inbox", 2, "", None).unwrap();
        cli.migrate(Backend::Sqlite).unwrap();
        let err = tui
            .add("lost", "inbox", 2, "", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("storage changed to sqlite"), "{err}");
        assert!(
            tui.list(&Filter::default()).is_err(),
            "no silent empty list"
        );
        assert!(!dir.join("tasks.tsv").exists(), "file store not recreated");

        let stale = Db::open_with(&dir, Backend::Sqlite).unwrap();
        cli.migrate(Backend::File).unwrap();
        assert!(stale.set_done(id, true).is_err());
        assert!(!cli.require(id).unwrap().done);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn migrate_refuses_to_overwrite() {
        let mut db = Db::open_in(&test_dir(), || Ok(Backend::File)).unwrap();
        db.add("t", "inbox", 2, "", None).unwrap();
        fs::write(db.dir.join("tasks.sqlite3"), "not mine").unwrap();
        assert!(db.migrate(Backend::Sqlite).is_err());
        assert_eq!(db.backend(), Backend::File);
        assert_eq!(db.list(&Filter::default()).unwrap().len(), 1);
    }
}
