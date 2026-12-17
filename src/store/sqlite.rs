//! SQLite backend (`--features sqlite`): `tasks.sqlite3` in the data dir.
//!
//! Reads touch only the rows they return and writes only the rows they
//! change, so the cost stays flat as the list grows, unlike the file backend
//! that reads and rewrites every task. Same model as the file backend: ids
//! and undo groups come from a `meta` table, `undo_log` keeps each changed
//! task's previous state, and every write takes the shared `lock` file so a
//! `rtask storage` migration never races a change.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::{Backend, Snapshot, UNDO_KEEP, UndoRow};
use crate::cal;
use crate::db::{Filter, Reverted, Task};

pub const FILE: &str = "tasks.sqlite3";
const SCHEMA_VERSION: i64 = 1;
const COLS: &str = "id, title, notes, project, priority, done, created_at, updated_at, due";

pub struct SqliteStore {
    dir: PathBuf,
    conn: Connection,
    /// Undo group that changes made through this handle go into; allocated
    /// on the first change and cleared by `end_batch`.
    batch: Cell<Option<i64>>,
}

/// A task from `COLS` starting at column `at`.
fn task_at(r: &Row, at: usize) -> rusqlite::Result<Task> {
    Ok(Task {
        id: r.get(at)?,
        title: r.get(at + 1)?,
        notes: r.get(at + 2)?,
        project: r.get(at + 3)?,
        priority: r.get(at + 4)?,
        done: r.get::<_, i64>(at + 5)? != 0,
        created_at: r.get(at + 6)?,
        updated_at: r.get(at + 7)?,
        due: r.get(at + 8)?,
        due_in: None,
    })
}

fn get_task(conn: &Connection, id: i64) -> Result<Option<Task>> {
    Ok(conn
        .prepare_cached(&format!("SELECT {COLS} FROM tasks WHERE id = ?1"))?
        .query_row([id], |r| task_at(r, 0))
        .optional()?)
}

fn put_task(conn: &Connection, t: &Task) -> Result<()> {
    conn.prepare_cached(&format!(
        "INSERT OR REPLACE INTO tasks ({COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
    ))?
    .execute(params![
        t.id,
        t.title,
        t.notes,
        t.project,
        t.priority,
        t.done,
        t.created_at,
        t.updated_at,
        t.due
    ])?;
    Ok(())
}

fn put_undo(conn: &Connection, r: &UndoRow) -> Result<()> {
    match &r.before {
        Some(t) => conn
            .prepare_cached(&format!(
                "INSERT INTO undo_log (batch, existed, task_id, {}) \
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                &COLS[4..]
            ))?
            .execute(params![
                r.batch,
                t.id,
                t.title,
                t.notes,
                t.project,
                t.priority,
                t.done,
                t.created_at,
                t.updated_at,
                t.due
            ])?,
        None => conn
            .prepare_cached("INSERT INTO undo_log (batch, existed, task_id) VALUES (?1, 0, ?2)")?
            .execute(params![r.batch, r.task_id])?,
    };
    Ok(())
}

fn get_meta(conn: &Connection, key: &str) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row([key], |r| r.get(0))?)
}

fn set_meta(conn: &Connection, key: &str, value: i64) -> Result<()> {
    conn.prepare_cached("UPDATE meta SET value = ?2 WHERE key = ?1")?
        .execute(params![key, value])?;
    Ok(())
}

/// Undo rows of the newest group (`batch = MAX`), or of every group, oldest
/// first.
fn read_undo(conn: &Connection, newest_only: bool) -> Result<Vec<UndoRow>> {
    let filter = if newest_only {
        "WHERE batch = (SELECT MAX(batch) FROM undo_log)"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT batch, existed, task_id, {} FROM undo_log {filter} ORDER BY seq",
        &COLS[4..]
    ))?;
    let rows = stmt.query_map([], |r| {
        let existed: bool = r.get(1)?;
        Ok(UndoRow {
            batch: r.get(0)?,
            task_id: r.get(2)?,
            before: if existed { Some(task_at(r, 2)?) } else { None },
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl SqliteStore {
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_file(dir, &dir.join(FILE))
    }

    fn open_file(dir: &Path, path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        // Keep SQLite's default checkpoint-on-close: if the WAL outlives each
        // process, every open has to replay it and commands slow down.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 2000;",
        )?;
        let s = Self {
            dir: dir.to_path_buf(),
            conn,
            batch: Cell::new(None),
        };
        s.migrate()?;
        Ok(s)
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
            // Timestamps are Unix seconds (UTC), as in the file backend.
            // undo_log: a task's previous state (existed = 1), or just its id
            // when the change created it (existed = 0).
            tx.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) WITHOUT ROWID;
                INSERT INTO meta VALUES ('next_id', 1), ('last_batch', 0);
                CREATE TABLE tasks (
                    id         INTEGER PRIMARY KEY,
                    title      TEXT    NOT NULL,
                    notes      TEXT    NOT NULL,
                    project    TEXT    NOT NULL,
                    priority   INTEGER NOT NULL,
                    done       INTEGER NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    due        TEXT
                );
                CREATE TABLE undo_log (
                    seq        INTEGER PRIMARY KEY,
                    batch      INTEGER NOT NULL,
                    existed    INTEGER NOT NULL,
                    task_id    INTEGER NOT NULL,
                    title      TEXT,
                    notes      TEXT,
                    project    TEXT,
                    priority   INTEGER,
                    done       INTEGER,
                    created_at INTEGER,
                    updated_at INTEGER,
                    due        TEXT
                );
                CREATE INDEX undo_log_batch ON undo_log (batch);",
            )?;
        }
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        tx.commit()?;
        Ok(())
    }

    /// Runs `f` in a transaction under the lock. `f` pushes the previous
    /// state of each task it changes onto the undo list; if it pushed
    /// anything, the rows are logged and the transaction committed.
    fn change<T>(&self, f: impl FnOnce(&Transaction, &mut Vec<UndoRow>) -> Result<T>) -> Result<T> {
        let _lock = super::lock(&self.dir)?;
        super::check_marker(&self.dir, Backend::Sqlite)?;
        let tx = self.conn.unchecked_transaction()?;
        let mut undo = Vec::new();
        let out = f(&tx, &mut undo)?;
        if undo.is_empty() {
            return Ok(out);
        }
        let batch = match self.batch.get() {
            Some(b) => b,
            None => {
                let b = get_meta(&tx, "last_batch")? + 1;
                set_meta(&tx, "last_batch", b)?;
                tx.execute("DELETE FROM undo_log WHERE batch <= ?1", [b - UNDO_KEEP])?;
                b
            }
        };
        for mut row in undo {
            row.batch = batch;
            put_undo(&tx, &row)?;
        }
        tx.commit()?;
        // Only after the commit: a failed change must not leave a group id
        // that the database never recorded.
        self.batch.set(Some(batch));
        Ok(out)
    }

    pub fn add(
        &self,
        title: &str,
        project: &str,
        priority: i64,
        notes: &str,
        due: Option<&str>,
    ) -> Result<i64> {
        self.change(|tx, undo| {
            let id = get_meta(tx, "next_id")?;
            set_meta(tx, "next_id", id + 1)?;
            put_task(tx, &Task::new(id, title, project, priority, notes, due))?;
            undo.push(UndoRow {
                batch: 0,
                task_id: id,
                before: None,
            });
            Ok(id)
        })
    }

    pub fn end_batch(&self) {
        self.batch.set(None);
    }

    pub fn edit<T>(&self, id: i64, f: impl FnOnce(&mut Task) -> T) -> Result<T> {
        self.change(|tx, undo| {
            let mut t = get_task(tx, id)?.ok_or_else(|| anyhow!("no task with id {id}"))?;
            undo.push(UndoRow {
                batch: 0,
                task_id: id,
                before: Some(t.clone()),
            });
            t.derive(cal::today());
            let out = f(&mut t);
            t.touch();
            put_task(tx, &t)?;
            Ok(out)
        })
    }

    pub fn delete(&self, id: i64) -> Result<Task> {
        self.change(|tx, undo| {
            let mut t = get_task(tx, id)?.ok_or_else(|| anyhow!("no task with id {id}"))?;
            tx.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
            undo.push(UndoRow {
                batch: 0,
                task_id: id,
                before: Some(t.clone()),
            });
            t.derive(cal::today());
            Ok(t)
        })
    }

    pub fn undo(&self) -> Result<Vec<Reverted>> {
        let _lock = super::lock(&self.dir)?;
        super::check_marker(&self.dir, Backend::Sqlite)?;
        let tx = self.conn.unchecked_transaction()?;
        let rows = read_undo(&tx, true)?;
        let Some(batch) = rows.first().map(|r| r.batch) else {
            return Ok(Vec::new());
        };
        // Newest first, so a task changed twice ends at its oldest state.
        for row in rows.iter().rev() {
            tx.execute("DELETE FROM tasks WHERE id = ?1", [row.task_id])?;
            if let Some(t) = &row.before {
                put_task(&tx, t)?;
            }
        }
        tx.execute("DELETE FROM undo_log WHERE batch = ?1", [batch])?;
        tx.commit()?;
        self.batch.set(None);
        Ok(super::reverted(
            rows.iter().map(|r| (r.task_id, r.before.is_some())),
        ))
    }

    fn query(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Task>> {
        let today = cal::today();
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_map(p, |r| {
            let mut t = task_at(r, 0)?;
            t.derive(today);
            Ok(t)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list(&self, f: &Filter) -> Result<Vec<Task>> {
        // Same order as the file backend; TEXT compares bytewise, like str.
        self.query(
            &format!(
                "SELECT {COLS} FROM tasks
                 WHERE (?1 OR done = 0) AND (?2 IS NULL OR project = ?2)
                 ORDER BY done, priority, due IS NULL, due, id"
            ),
            params![f.include_done, f.project],
        )
    }

    pub fn get(&self, id: i64) -> Result<Option<Task>> {
        Ok(self
            .query(&format!("SELECT {COLS} FROM tasks WHERE id = ?1"), [id])?
            .pop())
    }

    pub fn projects(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT project FROM tasks ORDER BY project")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn dump(&self) -> Result<Snapshot> {
        let tx = self.conn.unchecked_transaction()?;
        let snap = Snapshot {
            next_id: get_meta(&tx, "next_id")?,
            last_batch: get_meta(&tx, "last_batch")?,
            tasks: self.query(&format!("SELECT {COLS} FROM tasks ORDER BY id"), [])?,
            undo: read_undo(&tx, false)?,
        };
        Ok(snap)
    }

    /// Writes `snap` as a new database: built under a temp name, closed (so
    /// the WAL is checkpointed and removed), then renamed into place. The
    /// caller holds the lock and has checked that no `tasks.sqlite3` exists.
    pub fn create(dir: &Path, snap: &Snapshot) -> Result<Self> {
        let tmp = dir.join(format!("{FILE}.tmp"));
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{suffix}", tmp.display()));
        }
        {
            let s = Self::open_file(dir, &tmp)?;
            let tx = s.conn.unchecked_transaction()?;
            set_meta(&tx, "next_id", snap.next_id)?;
            set_meta(&tx, "last_batch", snap.last_batch)?;
            for t in &snap.tasks {
                put_task(&tx, t)?;
            }
            for r in &snap.undo {
                put_undo(&tx, r)?;
            }
            tx.commit()?;
            s.conn
                .close()
                .map_err(|(_, e)| e)
                .with_context(|| format!("closing {}", tmp.display()))?;
        }
        let path = dir.join(FILE);
        fs::rename(&tmp, &path).with_context(|| format!("creating {}", path.display()))?;
        Self::open(dir)
    }
}
