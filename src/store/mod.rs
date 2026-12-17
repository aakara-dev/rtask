//! Storage backends behind `db::Db`: a plain-text file (default) or, with the
//! `sqlite` cargo feature, an SQLite database. The `storage` marker file in
//! the data directory says which one holds the tasks.

pub mod file;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::db::{Reverted, Task};

/// How many undo groups (one CLI command, or one TUI keypress) to keep.
pub const UNDO_KEEP: i64 = 200;
/// Name of the marker file that records the backend.
pub const MARKER: &str = "storage";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    File,
    Sqlite,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Sqlite => "sqlite",
        }
    }

    /// Files that hold this backend's data, main file first.
    pub fn files(self) -> &'static [&'static str] {
        match self {
            Self::File => &["tasks.tsv", "undo.log"],
            Self::Sqlite => &["tasks.sqlite3"],
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A task's state before a change, or just its id when the change created it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoRow {
    pub batch: i64,
    pub task_id: i64,
    pub before: Option<Task>,
}

/// Everything a backend stores, for moving between backends.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))] // only `migrate` uses it
#[derive(Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub next_id: i64,
    pub last_batch: i64,
    /// Ordered by id.
    pub tasks: Vec<Task>,
    /// Oldest first.
    pub undo: Vec<UndoRow>,
}

pub fn read_marker(dir: &Path) -> Result<Option<Backend>> {
    let path = dir.join(MARKER);
    match fs::read_to_string(&path) {
        Ok(s) => match s.trim() {
            "file" => Ok(Some(Backend::File)),
            "sqlite" => Ok(Some(Backend::Sqlite)),
            other => bail!(
                "{}: unknown storage {other:?} (expected file or sqlite)",
                path.display()
            ),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn write_marker(dir: &Path, b: Backend) -> Result<()> {
    replace(dir, MARKER, &format!("{b}\n"))
}

/// Fails when the marker names another backend: the data was moved by
/// `rtask storage` after this handle was opened (an open TUI, say).
pub fn check_marker(dir: &Path, mine: Backend) -> Result<()> {
    match read_marker(dir)? {
        Some(b) if b != mine => bail!("storage changed to {b}; restart rtask"),
        _ => Ok(()),
    }
}

/// Writes `contents` to `name` atomically: temp file, fsync, rename.
pub fn replace(dir: &Path, name: &str, contents: &str) -> Result<()> {
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    let mut f = File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(contents.as_bytes())?;
    fsync(&f).with_context(|| format!("syncing {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Plain fsync, as SQLite does by default. Rust's sync_data/sync_all use
/// F_FULLFSYNC on macOS, which also flushes the drive's cache and cost ~3ms
/// per write here (vs ~0.1ms).
fn fsync(f: &File) -> std::io::Result<()> {
    if unsafe { libc::fsync(std::os::fd::AsRawFd::as_raw_fd(f)) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Exclusive lock on `dir/lock` for a read-modify-write or a migration;
/// released when dropped.
pub fn lock(dir: &Path) -> Result<File> {
    let path = dir.join("lock");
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

/// What undoing a group did, one entry per task, oldest change first.
/// `rows` is the group's `(task_id, existed_before)` in the order logged.
pub fn reverted(rows: impl IntoIterator<Item = (i64, bool)>) -> Vec<Reverted> {
    let mut out: Vec<Reverted> = Vec::new();
    for (id, existed) in rows {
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
    out
}
