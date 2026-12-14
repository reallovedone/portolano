//! Connection history, kept in `history.jsonl` inside the data directory: one JSON line each time
//! the user opens a connection, so they can rebuild their day (time sheets) and the Home screen can
//! list the recent connections.
//!
//! A line is a snapshot taken when the connection is opened: time, id, name, host, kind and folder
//! path. Never a credential. Lines are appended (a crash can only truncate the last one, which is
//! then skipped); lines older than [`RETENTION_MS`] are dropped at start-up. The file is local
//! only: it is not part of exports or shared folders.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use portolano_core_model::private_fs::write_private_atomic;
use portolano_core_model::{ConnectionOptions, Document, Node};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{poisoned, AppError, ErrorCode};

const FILE_NAME: &str = "history.jsonl";

/// How long a line is kept: one year.
pub const RETENTION_MS: i64 = 365 * 24 * 60 * 60 * 1000;

/// One opening of a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    /// Milliseconds since the Unix epoch (UTC).
    pub at: i64,
    pub connection_id: Uuid,
    pub name: String,
    pub host: String,
    /// The connection kind as in the document (`ssh`, `rdp`, `vnc`, `web`, `localShell`).
    pub kind: String,
    /// Folder names from the root, joined with " / "; empty at the root.
    pub folder: String,
}

impl HistoryEntry {
    /// The snapshot of connection `id` in `doc` at time `at`; `None` for an unknown id or a folder.
    pub fn snapshot(doc: &Document, id: Uuid, at: i64) -> Option<Self> {
        let Some(Node::Connection(c)) = doc.node(id) else {
            return None;
        };
        let kind = match c.options {
            ConnectionOptions::LocalShell { .. } => "localShell",
            ConnectionOptions::Ssh { .. } => "ssh",
            ConnectionOptions::Rdp { .. } => "rdp",
            ConnectionOptions::Vnc { .. } => "vnc",
            ConnectionOptions::Web { .. } => "web",
        };
        let mut folders = Vec::new();
        let mut parent = c.parent_id;
        // Bounded by the node count, so a corrupt cycle cannot loop forever.
        while let Some(node) = parent.and_then(|p| doc.node(p)) {
            if folders.len() > doc.nodes.len() {
                break;
            }
            folders.push(node.name());
            parent = node.parent_id();
        }
        folders.reverse();
        Some(Self {
            at,
            connection_id: c.id,
            name: c.name.clone(),
            host: c.host.clone(),
            kind: kind.to_owned(),
            folder: folders.join(" / "),
        })
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The history file. The lock serialises appends, reads and the start-up pruning.
pub struct HistoryStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl HistoryStore {
    /// Binds to the file and drops the lines older than a year. A failure is logged only: the
    /// history must never stop the app.
    pub fn load(data_dir: &Path) -> Self {
        let store = Self {
            path: data_dir.join(FILE_NAME),
            lock: Mutex::new(()),
        };
        if let Err(e) = store.prune(now_ms() - RETENTION_MS) {
            tracing::warn!(error = %e, "could not prune the connection history");
        }
        store
    }

    fn read_all(&self) -> io::Result<Vec<HistoryEntry>> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut entries = Vec::new();
        for line in BufReader::new(file).lines() {
            // A truncated or damaged line (crash during a write) is skipped.
            if let Ok(entry) = serde_json::from_str::<HistoryEntry>(&line?) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    /// Rewrites the file without the lines before `cutoff`, only when there is any.
    fn prune(&self, cutoff: i64) -> Result<(), AppError> {
        let _guard = self.lock.lock().map_err(poisoned)?;
        let entries = self.read_all().map_err(io_error)?;
        if entries.iter().all(|e| e.at >= cutoff) {
            return Ok(());
        }
        let mut bytes = Vec::new();
        for entry in entries.iter().filter(|e| e.at >= cutoff) {
            bytes.extend(encode(entry)?);
        }
        write_private_atomic(&self.path, &bytes).map_err(io_error)
    }

    pub fn append(&self, entry: &HistoryEntry) -> Result<(), AppError> {
        let line = encode(entry)?;
        let _guard = self.lock.lock().map_err(poisoned)?;
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(portolano_core_model::private_fs::FILE_MODE);
        }
        let mut file = options.open(&self.path).map_err(io_error)?;
        file.write_all(&line).map_err(io_error)
    }

    /// The entries with `from <= at < to`, newest first.
    pub fn list(&self, from: i64, to: i64) -> Result<Vec<HistoryEntry>, AppError> {
        let _guard = self.lock.lock().map_err(poisoned)?;
        let mut entries: Vec<_> = self
            .read_all()
            .map_err(io_error)?
            .into_iter()
            .filter(|e| e.at >= from && e.at < to)
            .collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.at));
        Ok(entries)
    }
}

fn encode(entry: &HistoryEntry) -> Result<Vec<u8>, AppError> {
    let mut line = serde_json::to_vec(entry)
        .map_err(|e| AppError::internal(format!("could not encode a history line: {e}")))?;
    line.push(b'\n');
    Ok(line)
}

fn io_error(e: io::Error) -> AppError {
    AppError::new(
        ErrorCode::Io,
        format!("could not access the connection history ({FILE_NAME}): {e}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder under `<repo>/.tmp/history-tests/`, never the user's data directory.
    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp/history-tests")
            .join(name);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
        }
        std::fs::create_dir_all(&dir).expect("create the scratch folder");
        dir
    }

    fn entry(at: i64) -> HistoryEntry {
        HistoryEntry {
            at,
            connection_id: Uuid::from_u128(1),
            name: "web01".into(),
            host: "10.0.0.1".into(),
            kind: "ssh".into(),
            folder: String::new(),
        }
    }

    #[test]
    fn lists_a_range_newest_first_and_skips_damaged_lines() {
        let dir = scratch("range");
        let store = HistoryStore::load(&dir);
        let now = now_ms();
        for at in [now - 30, now - 10, now - 20] {
            store.append(&entry(at)).expect("append");
        }
        // A line cut by a crash.
        let mut file = OpenOptions::new()
            .append(true)
            .open(dir.join(FILE_NAME))
            .expect("open");
        file.write_all(b"{\"at\":12").expect("write");
        drop(file);
        store.append(&entry(now - 5)).expect("append after damage");

        let got: Vec<_> = store
            .list(now - 25, now - 5)
            .expect("list")
            .iter()
            .map(|e| e.at)
            .collect();
        assert_eq!(got, vec![now - 10, now - 20]);
    }

    #[test]
    fn lines_older_than_a_year_are_dropped_on_load() {
        let dir = scratch("prune");
        let now = now_ms();
        let store = HistoryStore::load(&dir);
        store.append(&entry(now - RETENTION_MS - 1)).expect("old");
        store.append(&entry(now - 1)).expect("new");
        let reloaded = HistoryStore::load(&dir);
        let got = reloaded.list(0, i64::MAX).expect("list");
        assert_eq!(got, vec![entry(now - 1)]);
    }

    #[test]
    fn snapshot_takes_name_host_kind_and_folder_path_but_not_folders() {
        let doc: Document = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "nodes": [
                {"type": "folder", "id": Uuid::from_u128(10), "name": "Clients",
                 "credential": {"type": "none"}},
                {"type": "folder", "id": Uuid::from_u128(11), "parentId": Uuid::from_u128(10),
                 "name": "Rossi", "credential": {"type": "none"}},
                {"type": "connection", "id": Uuid::from_u128(1), "parentId": Uuid::from_u128(11),
                 "name": "web01", "host": "10.0.0.1", "credential": {"type": "inherit"},
                 "options": {"type": "ssh"}}
            ]
        }))
        .expect("document");
        let snap = HistoryEntry::snapshot(&doc, Uuid::from_u128(1), 7).expect("snapshot");
        assert_eq!(snap.folder, "Clients / Rossi");
        assert_eq!(snap.kind, "ssh");
        assert_eq!(snap.host, "10.0.0.1");
        assert!(HistoryEntry::snapshot(&doc, Uuid::from_u128(10), 7).is_none());
        assert!(HistoryEntry::snapshot(&doc, Uuid::from_u128(99), 7).is_none());
    }
}
