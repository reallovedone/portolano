//! IPC commands of the connection history (`history.jsonl`, see `crate::history`). Not part of the
//! §4.3 table: they are additive.

use std::sync::Arc;

use tauri::State;
use uuid::Uuid;

use crate::error::AppError;
use crate::history::{now_ms, HistoryEntry, HistoryStore};
use crate::state::AppState;

/// Records that the user opened `connection_id` now. The snapshot comes from the document (local
/// nodes and shared folders), not from the UI. An unknown id records nothing.
fn record(state: &AppState, history: &HistoryStore, connection_id: Uuid) -> Result<(), AppError> {
    let entry = crate::commands::model::with_document(state, |doc| {
        Ok(HistoryEntry::snapshot(doc, connection_id, now_ms()))
    })?;
    match entry {
        Some(entry) => history.append(&entry),
        None => Ok(()),
    }
}

#[tauri::command]
pub async fn history_record(
    state: State<'_, AppState>,
    history: State<'_, Arc<HistoryStore>>,
    connection_id: Uuid,
) -> Result<(), AppError> {
    record(&state, &history, connection_id)
}

/// The openings with `from_ms <= at < to_ms`, newest first.
#[tauri::command]
pub async fn history_list(
    history: State<'_, Arc<HistoryStore>>,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<HistoryEntry>, AppError> {
    history.list(from_ms, to_ms)
}
