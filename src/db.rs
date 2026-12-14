use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};

const SCHEMA_VERSION: i64 = 2;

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

/// Stored columns, in the order `restore` writes them.
const COLS: &str = "id, title, notes, project, priority, done, created_at, updated_at, due";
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
        // Every command is a short-lived process; checkpointing (and deleting)
        // the WAL on each close cost ~2ms per exit and ~2ms to recreate it on
        // the next open. WAL is durable as is, and auto-checkpoint still runs.
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        let db = Self { conn };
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
        self.conn.execute(
            "INSERT INTO tasks (title, project, priority, notes, due) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![title, project, priority, notes, due],
        )?;
        Ok(self.conn.last_insert_rowid())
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
        let n = self.conn.execute(
            "UPDATE tasks SET done = 1 - done, updated_at = datetime('now') WHERE id = ?1",
            [id],
        )?;
        if n == 0 {
            return Err(anyhow!("no task with id {id}"));
        }
        Ok(self.require(id)?.done)
    }

    pub fn delete(&self, id: i64) -> Result<Task> {
        let t = self.require(id)?;
        self.conn.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        Ok(t)
    }

    /// Re-inserts a deleted task with its original id (undo).
    pub fn restore(&self, t: &Task) -> Result<()> {
        self.conn.execute(
            &format!("INSERT INTO tasks ({COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"),
            params![
                t.id,
                t.title,
                t.notes,
                t.project,
                t.priority,
                t.done,
                t.created_at,
                t.updated_at,
                t.due
            ],
        )?;
        Ok(())
    }

    pub fn update(&self, id: i64, c: &Changes) -> Result<()> {
        let (set_due, due) = match &c.due {
            Some(d) => (true, d.as_deref()),
            None => (false, None),
        };
        let n = self.conn.execute(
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
        Ok(())
    }

    pub fn set_notes(&self, id: i64, notes: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET notes = ?2, updated_at = datetime('now') WHERE id = ?1",
            params![id, notes],
        )?;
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

        let t = db.delete(id).unwrap();
        assert!(db.get(id).unwrap().is_none());
        db.restore(&t).unwrap();
        assert_eq!(db.get(id).unwrap().unwrap(), t);
        assert!(db.delete(999).is_err());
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
