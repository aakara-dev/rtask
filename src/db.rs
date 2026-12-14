use std::cell::Cell;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};

const SCHEMA_VERSION: i64 = 3;
/// How many undo groups (one CLI command, or one TUI keypress) to keep.
const UNDO_KEEP: i64 = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub title: String,
    pub notes: String,
    pub project: String,
    pub priority: i64,
    pub done: bool,
    /// Stored as UTC `YYYY-MM-DD HH:MM:SS` (SQLite `datetime('now')`).
    pub created_at: String,
    pub updated_at: String,
    /// Local calendar date `YYYY-MM-DD`, or none.
    pub due: Option<String>,
    // Display-only, computed by SQLite at read time:
    /// `created_at` in local time, `YYYY-MM-DD HH:MM`.
    pub created_local: String,
    /// `updated_at` in local time, `YYYY-MM-DD HH:MM`.
    pub updated_local: String,
    /// Days from today (local) until `due`; negative when overdue.
    pub due_in: Option<i64>,
}

impl Task {
    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            title: r.get(1)?,
            notes: r.get(2)?,
            project: r.get(3)?,
            priority: r.get(4)?,
            done: r.get::<_, i64>(5)? != 0,
            created_at: r.get(6)?,
            updated_at: r.get(7)?,
            due: r.get(8)?,
            created_local: r.get(9)?,
            updated_local: r.get(10)?,
            due_in: r.get(11)?,
        })
    }
}

/// Stored columns besides `id`; `undo_log` keeps a copy of each.
const SNAP: &str = "title, notes, project, priority, done, created_at, updated_at, due";
/// Stored columns plus local-time and days-until-due helpers for display.
const SELECT: &str =
    "SELECT id, title, notes, project, priority, done, created_at, updated_at, due,
    strftime('%Y-%m-%d %H:%M', created_at, 'localtime'),
    strftime('%Y-%m-%d %H:%M', updated_at, 'localtime'),
    CAST(julianday(due) - julianday(date('now', 'localtime')) AS INTEGER)
    FROM tasks";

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

pub struct Db {
    conn: Connection,
    /// Undo group that changes made through this handle go into; allocated
    /// on the first change and cleared by `end_batch`.
    batch: Cell<Option<i64>>,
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

pub fn default_path() -> Result<PathBuf> {
    // Fixed XDG-style path on every OS (not dirs::data_dir, which is
    // ~/Library/Application Support on macOS) so the DB is where the spec says.
    let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot determine home directory"))?;
    Ok(home.join(".local/share/rtask/tasks.db"))
}

impl Db {
    pub fn open() -> Result<Self> {
        let path = default_path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Self::open_at(&path)
    }

    pub fn open_at(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 2000;",
        )?;
        // Keep SQLite's default checkpoint-on-close. Skipping it looks faster
        // at first, but the WAL then outlives each process and every open has
        // to replay it: after ~1500 writes, commands took ~11ms instead of ~3.
        let db = Self {
            conn,
            batch: Cell::new(None),
        };
        db.migrate()?;
        Ok(db)
    }

    /// Forward-only migrations keyed on `PRAGMA user_version`.
    fn migrate(&self) -> Result<()> {
        let v: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v >= SCHEMA_VERSION {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        if v < 1 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS tasks (
                    id         INTEGER PRIMARY KEY AUTOINCREMENT,
                    title      TEXT    NOT NULL,
                    notes      TEXT    NOT NULL DEFAULT '',
                    project    TEXT    NOT NULL DEFAULT 'inbox',
                    priority   INTEGER NOT NULL DEFAULT 2,
                    done       INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT    NOT NULL DEFAULT (datetime('now')),
                    updated_at TEXT    NOT NULL DEFAULT (datetime('now'))
                );",
            )?;
        }
        if v < 2 {
            tx.execute_batch("ALTER TABLE tasks ADD COLUMN due TEXT;")?;
        }
        if v < 3 {
            // One row per changed task: its previous state (existed = 1), or
            // just its id when the change created it (existed = 0).
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS undo_log (
                    seq        INTEGER PRIMARY KEY,
                    batch      INTEGER NOT NULL,
                    task_id    INTEGER NOT NULL,
                    existed    INTEGER NOT NULL,
                    title      TEXT,
                    notes      TEXT,
                    project    TEXT,
                    priority   INTEGER,
                    done       INTEGER,
                    created_at TEXT,
                    updated_at TEXT,
                    due        TEXT
                );
                CREATE INDEX IF NOT EXISTS undo_log_batch ON undo_log (batch);",
            )?;
        }
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        tx.commit()?;
        Ok(())
    }

    pub fn add(
        &self,
        title: &str,
        project: &str,
        priority: i64,
        notes: &str,
        due: Option<&str>,
    ) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO tasks (title, project, priority, notes, due) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![title, project, priority, notes, due],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO undo_log (batch, task_id, existed) VALUES (?1, ?2, 0)",
            params![self.batch()?, id],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Makes the next change start a new undo group. The TUI calls this per
    /// keypress; a CLI command is one group because it is one process.
    pub fn end_batch(&self) {
        self.batch.set(None);
    }

    fn batch(&self) -> Result<i64> {
        if let Some(b) = self.batch.get() {
            return Ok(b);
        }
        let b: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(batch), 0) + 1 FROM undo_log",
            [],
            |r| r.get(0),
        )?;
        self.conn
            .execute("DELETE FROM undo_log WHERE batch <= ?1", [b - UNDO_KEEP])?;
        self.batch.set(Some(b));
        Ok(b)
    }

    /// Saves task `id` as it is now, so `undo` can put it back. Call inside
    /// the transaction that changes it.
    fn snapshot(&self, id: i64) -> Result<()> {
        let n = self.conn.execute(
            &format!(
                "INSERT INTO undo_log (batch, task_id, existed, {SNAP})
                 SELECT ?1, id, 1, {SNAP} FROM tasks WHERE id = ?2"
            ),
            params![self.batch()?, id],
        )?;
        if n == 0 {
            bail!("no task with id {id}");
        }
        Ok(())
    }

    /// Reverts the most recent undo group and returns what it did per task.
    pub fn undo(&self) -> Result<Vec<Reverted>> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(b): Option<i64> =
            tx.query_row("SELECT MAX(batch) FROM undo_log", [], |r| r.get(0))?
        else {
            return Ok(Vec::new());
        };
        let rows: Vec<(i64, i64, bool)> = tx
            .prepare(
                "SELECT seq, task_id, existed FROM undo_log WHERE batch = ?1 ORDER BY seq DESC",
            )?
            .query_map([b], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        // Newest first, so a task changed twice ends at its oldest state.
        for &(seq, task_id, existed) in &rows {
            if existed {
                tx.execute(
                    &format!(
                        "INSERT OR REPLACE INTO tasks (id, {SNAP})
                         SELECT task_id, {SNAP} FROM undo_log WHERE seq = ?1"
                    ),
                    [seq],
                )?;
            } else {
                tx.execute("DELETE FROM tasks WHERE id = ?1", [task_id])?;
            }
        }
        tx.execute("DELETE FROM undo_log WHERE batch = ?1", [b])?;
        tx.commit()?;
        self.batch.set(None);
        // One entry per task, oldest change first.
        let mut out: Vec<Reverted> = Vec::new();
        for &(_, id, existed) in rows.iter().rev() {
            if out.iter().all(|r| match r {
                Reverted::Removed(x) | Reverted::Restored(x) => *x != id,
            }) {
                out.push(if existed {
                    Reverted::Restored(id)
                } else {
                    Reverted::Removed(id)
                });
            }
        }
        Ok(out)
    }

    pub fn list(&self, f: &Filter) -> Result<Vec<Task>> {
        let sql = format!(
            "{SELECT}
             WHERE (?1 OR done = 0) AND (?2 IS NULL OR project = ?2)
             ORDER BY done ASC, priority ASC, due IS NULL, due ASC, id ASC"
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![f.include_done, f.project], Task::from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Task>> {
        let sql = format!("{SELECT} WHERE id = ?1");
        Ok(self.conn.query_row(&sql, [id], Task::from_row).optional()?)
    }

    pub fn require(&self, id: i64) -> Result<Task> {
        self.get(id)?.ok_or_else(|| anyhow!("no task with id {id}"))
    }

    /// Flips completion and returns the new state.
    pub fn toggle_done(&self, id: i64) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        self.snapshot(id)?;
        tx.execute(
            "UPDATE tasks SET done = 1 - done, updated_at = datetime('now') WHERE id = ?1",
            [id],
        )?;
        tx.commit()?;
        Ok(self.require(id)?.done)
    }

    /// Marks a task done or not done. Returns false, and changes nothing,
    /// when it already was.
    pub fn set_done(&self, id: i64, done: bool) -> Result<bool> {
        if self.require(id)?.done == done {
            return Ok(false);
        }
        let tx = self.conn.unchecked_transaction()?;
        self.snapshot(id)?;
        tx.execute(
            "UPDATE tasks SET done = ?2, updated_at = datetime('now') WHERE id = ?1",
            params![id, done],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn delete(&self, id: i64) -> Result<Task> {
        let t = self.require(id)?;
        let tx = self.conn.unchecked_transaction()?;
        self.snapshot(id)?;
        tx.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(t)
    }

    pub fn update(&self, id: i64, c: &Changes) -> Result<()> {
        let (set_due, due) = match &c.due {
            Some(d) => (true, d.as_deref()),
            None => (false, None),
        };
        let tx = self.conn.unchecked_transaction()?;
        self.snapshot(id)?;
        let n = tx.execute(
            "UPDATE tasks SET
                title    = COALESCE(?2, title),
                project  = COALESCE(?3, project),
                priority = COALESCE(?4, priority),
                due      = CASE WHEN ?5 THEN ?6 ELSE due END,
                updated_at = datetime('now')
             WHERE id = ?1",
            params![id, c.title, c.project, c.priority, set_due, due],
        )?;
        if n == 0 {
            return Err(anyhow!("no task with id {id}"));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_notes(&self, id: i64, notes: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.snapshot(id)?;
        tx.execute(
            "UPDATE tasks SET notes = ?2, updated_at = datetime('now') WHERE id = ?1",
            params![id, notes],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn projects(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT project FROM tasks ORDER BY project")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Turns a due-date expression into a local `YYYY-MM-DD`.
    /// `none` / `-` / empty clears it (returns `Ok(None)`).
    /// SQLite does the date arithmetic, so no date crate is needed.
    pub fn resolve_due(&self, input: &str) -> Result<Option<String>> {
        let s = input.trim().trim_start_matches('@').to_lowercase();
        if matches!(s.as_str(), "" | "none" | "-" | "clear") {
            return Ok(None);
        }
        let Some(spec) = due_spec(&s) else {
            bail!(
                "invalid due date '{input}': use YYYY-MM-DD, today, tomorrow, +3d, +2w, +1m or mon..sun"
            );
        };
        let date: Option<String> = match spec {
            DueSpec::Iso(d) => self
                .conn
                .query_row("SELECT date(?1)", [&d], |r| r.get::<_, Option<String>>(0))?
                // date('2026-02-30') normalises to March; reject instead.
                .filter(|out: &String| *out == d),
            DueSpec::Modifiers(m) => self.conn.query_row(
                "SELECT date('now', 'localtime', ?1, ?2)",
                params![m[0], m[1]],
                |r| r.get(0),
            )?,
        };
        date.map(Some)
            .ok_or_else(|| anyhow!("invalid due date '{input}'"))
    }
}

enum DueSpec {
    Iso(String),
    /// Two SQLite date modifiers applied to today's local date.
    Modifiers([String; 2]),
}

/// SQLite `weekday N` numbering: Sunday = 0. Any prefix of 3+ letters matches.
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
    let m = |a: &str, b: &str| Some(DueSpec::Modifiers([a.into(), b.into()]));
    match s {
        "today" | "tod" => return m("+0 days", "+0 days"),
        "tomorrow" | "tom" | "tmr" => return m("+1 days", "+0 days"),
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
        return m("+1 days", &format!("weekday {n}"));
    }
    // Relative: +3, +3d, +2w, +1m
    let rest = s.strip_prefix('+')?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let n: i64 = rest[..digits].parse().ok()?;
    match &rest[digits..] {
        "" | "d" => m(&format!("+{n} days"), "+0 days"),
        "w" => m(&format!("+{} days", n * 7), "+0 days"),
        "m" => m(&format!("+{n} months"), "+0 days"),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Db {
        Db::open_at(Path::new(":memory:")).unwrap()
    }

    fn sql_date(db: &Db, modifier: &str) -> String {
        db.conn
            .query_row("SELECT date('now', 'localtime', ?1)", [modifier], |r| {
                r.get(0)
            })
            .unwrap()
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

    #[test]
    fn due_resolution() {
        let db = mem();
        let r = |s: &str| db.resolve_due(s).unwrap();
        assert_eq!(r("today"), Some(sql_date(&db, "+0 days")));
        assert_eq!(r("tomorrow"), Some(sql_date(&db, "+1 days")));
        assert_eq!(r("+3d"), r("+3"));
        assert_eq!(r("+2w"), Some(sql_date(&db, "+14 days")));
        assert_eq!(r("@2026-12-20"), Some("2026-12-20".into()));
        assert_eq!(r("none"), None);
        assert_eq!(r("Friday"), r("fri"));
        let fri = r("fri").unwrap();
        let (dow, ahead): (i64, i64) = db
            .conn
            .query_row(
                "SELECT strftime('%w', ?1), julianday(?1) - julianday(date('now','localtime'))",
                [&fri],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?.parse().unwrap(),
                        row.get::<_, f64>(1)? as i64,
                    ))
                },
            )
            .unwrap();
        assert_eq!(dow, 5);
        assert!(
            (1..=7).contains(&ahead),
            "weekday is strictly in the future"
        );
        for bad in ["2026-02-30", "2026-13-01", "soon", "+3x", "frx"] {
            assert!(db.resolve_due(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn crud_roundtrip() {
        let db = mem();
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
    }

    #[test]
    fn undo_reverts_each_group() {
        let db = mem();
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
    fn undo_log_is_capped() {
        let db = mem();
        for _ in 0..UNDO_KEEP + 10 {
            db.end_batch();
            db.add("t", "inbox", 2, "", None).unwrap();
        }
        let groups: i64 = db
            .conn
            .query_row("SELECT COUNT(DISTINCT batch) FROM undo_log", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(groups, UNDO_KEEP);
    }

    #[test]
    fn partial_update_and_due() {
        let db = mem();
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
        let t = db.get(id).unwrap().unwrap();
        assert_eq!(
            (t.title.as_str(), t.project.as_str(), t.priority),
            ("old", "work", 1)
        );
        assert_eq!((t.due, t.due_in), (None, None));

        let today = sql_date(&db, "+0 days");
        db.update(
            id,
            &Changes {
                due: Some(Some(today.clone())),
                ..Default::default()
            },
        )
        .unwrap();
        let t = db.get(id).unwrap().unwrap();
        assert_eq!(
            (t.due.as_deref(), t.due_in),
            (Some(today.as_str()), Some(0))
        );
        assert_eq!(t.created_local.len(), "YYYY-MM-DD HH:MM".len());

        // Changing something else keeps the due date; Some(None) clears it.
        db.update(
            id,
            &Changes {
                title: Some("new"),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(db.get(id).unwrap().unwrap().due.is_some());
        db.update(
            id,
            &Changes {
                due: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(db.get(id).unwrap().unwrap().due.is_none());

        db.set_notes(id, "# hi").unwrap();
        assert_eq!(db.get(id).unwrap().unwrap().notes, "# hi");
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
    fn migrates_v1_database() {
        let dir = std::env::temp_dir().join(format!("rtask-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.db");
        let _ = std::fs::remove_file(&path);
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE tasks (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL,
                    notes TEXT NOT NULL DEFAULT '', project TEXT NOT NULL DEFAULT 'inbox',
                    priority INTEGER NOT NULL DEFAULT 2, done INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL DEFAULT (datetime('now')),
                    updated_at TEXT NOT NULL DEFAULT (datetime('now')));
                 INSERT INTO tasks (title) VALUES ('old task');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let t = db.require(1).unwrap();
        assert_eq!((t.title.as_str(), t.due), ("old task", None));
        let v: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        drop(db);
        Db::open_at(&path).unwrap(); // reopening is a no-op
        let _ = std::fs::remove_dir_all(&dir);
    }
}
