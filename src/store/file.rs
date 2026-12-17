//! File backend: one tab-separated text file plus an append-only undo log.
//!
//! ```text
//! ~/.local/share/rtask/
//!   tasks.tsv   header, then one task per line (rewritten atomically)
//!   undo.log    one line per changed task, grouped by batch (appended)
//!   lock        held (flock) while a change is read-modified-written
//! ```
//!
//! A list of a few hundred tasks is a few dozen KB, so reading and parsing it
//! is cheaper than opening SQLite. Writes go to a temp file that is synced and
//! renamed over the old one, so readers never take the lock and never see a
//! half-written file.

use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use super::{Backend, Snapshot, UNDO_KEEP, UndoRow};
use crate::cal;
use crate::db::{Filter, Reverted, Task};

const FORMAT: &str = "rtask-tasks 1";
/// The undo log is pruned to `UNDO_KEEP` groups every this many groups.
pub const UNDO_PRUNE_EVERY: i64 = 50;

/// Everything in `tasks.tsv`.
struct Data {
    next_id: i64,
    /// Last undo group handed out; the next one is `last_batch + 1`.
    last_batch: i64,
    tasks: Vec<Task>,
}

impl Data {
    fn empty() -> Self {
        Self {
            next_id: 1,
            last_batch: 0,
            tasks: Vec::new(),
        }
    }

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
        let mut data = Self::empty();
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

/// One undo-log line: `batch 1 <task>` or `batch 0 <id>`.
fn encode_undo(r: &UndoRow, out: &mut String) {
    match &r.before {
        Some(t) => {
            out.push_str(&format!("{}\t1\t", r.batch));
            t.encode(out);
        }
        None => out.push_str(&format!("{}\t0\t{}", r.batch, r.task_id)),
    }
    out.push('\n');
}

fn decode_undo(line: &str) -> Option<UndoRow> {
    let (batch, rest) = line.split_once('\t')?;
    let (existed, rest) = rest.split_once('\t')?;
    let batch = batch.parse().ok()?;
    Some(if existed == "1" {
        let t = Task::decode(rest)?;
        UndoRow {
            batch,
            task_id: t.id,
            before: Some(t),
        }
    } else {
        UndoRow {
            batch,
            task_id: rest.parse().ok()?,
            before: None,
        }
    })
}

pub struct FileStore {
    dir: PathBuf,
    /// Undo group that changes made through this handle go into; allocated
    /// on the first change and cleared by `end_batch`.
    batch: Cell<Option<i64>>,
}

impl FileStore {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            batch: Cell::new(None),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn replace(&self, name: &str, contents: &str) -> Result<()> {
        super::replace(&self.dir, name, contents)
    }

    fn load(&self) -> Result<Data> {
        let path = self.path("tasks.tsv");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Moved to SQLite while this handle was open: an empty list
                // here would be wrong, and saving it would fork the data.
                super::check_marker(&self.dir, Backend::File)?;
                return Ok(Data::empty());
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

    /// Runs `f` on the current data under the lock. `f` pushes the previous
    /// state of each task it changes onto the undo list; if it pushed
    /// anything, the undo rows are appended and the data saved.
    fn change<T>(&self, f: impl FnOnce(&mut Data, &mut Vec<UndoRow>) -> Result<T>) -> Result<T> {
        let _lock = super::lock(&self.dir)?;
        super::check_marker(&self.dir, Backend::File)?;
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
            encode_undo(&row, &mut log);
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

    pub fn read_undo(&self) -> Result<Vec<UndoRow>> {
        let path = self.path("undo.log");
        match fs::read_to_string(&path) {
            // Only newline-terminated lines: a crash mid-append can leave a
            // cut-off last line that would still parse, with truncated notes.
            Ok(text) => Ok(text
                .split_inclusive('\n')
                .filter_map(|l| l.strip_suffix('\n'))
                .filter_map(decode_undo)
                .collect()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn write_undo(&self, rows: &[UndoRow]) -> Result<()> {
        let mut out = String::new();
        for r in rows {
            encode_undo(r, &mut out);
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

    pub fn end_batch(&self) {
        self.batch.set(None);
    }

    /// Changes task `id` with `f`, saving its previous state for undo.
    pub fn edit<T>(&self, id: i64, f: impl FnOnce(&mut Task) -> T) -> Result<T> {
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

    pub fn undo(&self) -> Result<Vec<Reverted>> {
        let _lock = super::lock(&self.dir)?;
        super::check_marker(&self.dir, Backend::File)?;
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
        Ok(super::reverted(
            mine.iter().map(|r| (r.task_id, r.before.is_some())),
        ))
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

    pub fn projects(&self) -> Result<Vec<String>> {
        let mut p: Vec<String> = self.load()?.tasks.into_iter().map(|t| t.project).collect();
        p.sort_unstable();
        p.dedup();
        Ok(p)
    }

    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))] // only `migrate` uses it
    pub fn dump(&self) -> Result<Snapshot> {
        let mut data = self.load()?;
        data.tasks.sort_by_key(|t| t.id);
        Ok(Snapshot {
            next_id: data.next_id,
            last_batch: data.last_batch,
            tasks: data.tasks,
            undo: self.read_undo()?,
        })
    }

    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))] // only `migrate` uses it
    /// Writes `snap` as a new file store in `dir`; the caller holds the lock
    /// and has checked that no `tasks.tsv` exists.
    pub fn create(dir: &Path, snap: &Snapshot) -> Result<Self> {
        let s = Self::new(dir);
        s.write_undo(&snap.undo)?;
        let data = Data {
            next_id: snap.next_id,
            last_batch: snap.last_batch,
            tasks: snap.tasks.clone(),
        };
        s.replace("tasks.tsv", &data.encode())?;
        Ok(s)
    }

    /// One-time move from the SQLite database used before v0.2. Runs only
    /// when `tasks.tsv` does not exist yet and `tasks.db` does; reads it with
    /// the `sqlite3` CLI and leaves it in place. Undo history is not carried
    /// over.
    pub fn import_legacy_sqlite(&self) -> Result<()> {
        let old = self.path("tasks.db");
        if self.path("tasks.tsv").exists() || !old.exists() {
            return Ok(());
        }
        // Re-check under the lock: two first runs at once import only once.
        let _lock = super::lock(&self.dir)?;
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
