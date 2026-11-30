use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemStatusEvent {
    pub item_id: String,
    pub path: String,
    pub kind: String,
    pub status: String,
    pub message: Option<String>,
    pub sa_email: Option<String>,
    /// Why a failed item stopped, when the UI treats it differently: `limit`
    /// means every service account hit Google's daily upload limit.
    #[serde(default)]
    pub reason: Option<String>,
}

/// `ItemStatusEvent::reason` for an item stopped by the daily upload limit.
pub const REASON_LIMIT: &str = "limit";

/// A preparing item waiting for an account to come off its daily limit; it
/// carries on by itself.
pub const REASON_LIMIT_WAIT: &str = "limit_wait";

/// An uploading item being compared with Drive by checksum.
pub const REASON_VERIFYING: &str = "verifying";

/// A done item whose every file matched Drive's checksum.
pub const REASON_VERIFIED: &str = "verified";

/// A done item the check could not vouch for; the message says why.
pub const REASON_UNVERIFIED: &str = "unverified";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEvent {
    pub item_id: String,
    pub path: String,
    pub bytes_sent: u64,
    pub total_bytes: u64,
    /// rclone's own measurement (sum of the per-file moving averages). None
    /// when progress came from a source that does not report speed, in which
    /// case the frontend falls back to computing it from byte deltas.
    pub speed_bytes_per_sec: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileProgressEvent {
    pub item_id: String,
    pub file_path: String,
    pub bytes_sent: u64,
    pub total_bytes: u64,
    /// rclone's moving-average speed for this file, when reported.
    pub speed_bytes_per_sec: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileListEntry {
    pub file_path: String,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileListEvent {
    pub item_id: String,
    pub files: Vec<FileListEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletedEvent {
    pub summary: Summary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub total: u32,
    pub succeeded: u32,
    pub failed: u32,
    /// Items stopped by a cancel. Counted apart from `failed` so the summary
    /// adds up and cancelling does not look like an error.
    pub canceled: u32,
    /// Items stopped because every service account hit the daily upload
    /// limit. Counted apart from `failed`: nothing is wrong with them, and a
    /// retry once a limit lifts carries on where they stopped.
    #[serde(default)]
    pub limited: u32,
}

/// The last thing the backend said about an item, so a reloaded window can
/// show the uploads that kept running while it reloaded. Events alone are
/// fire-and-forget: a webview that reloads mid-upload used to come back with
/// an empty list while rclone carried on unseen and could not be paused.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ItemSnapshot {
    pub item_id: String,
    pub path: String,
    pub kind: String,
    pub status: String,
    pub message: Option<String>,
    pub sa_email: Option<String>,
    pub reason: Option<String>,
    pub bytes_sent: u64,
    pub total_bytes: u64,
}

fn registry() -> MutexGuard<'static, HashMap<String, ItemSnapshot>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, ItemSnapshot>>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn record_status(event: &ItemStatusEvent) {
    let mut items = registry();
    let entry = items
        .entry(event.item_id.clone())
        .or_insert_with(|| ItemSnapshot {
            item_id: event.item_id.clone(),
            path: event.path.clone(),
            kind: event.kind.clone(),
            status: String::new(),
            message: None,
            sa_email: None,
            reason: None,
            bytes_sent: 0,
            total_bytes: 0,
        });
    // A fresh run of the item starts its counters again.
    if event.status == "preparing" && matches!(entry.status.as_str(), "done" | "failed" | "queued")
    {
        entry.bytes_sent = 0;
        entry.total_bytes = 0;
    }
    entry.status = event.status.clone();
    entry.message = event.message.clone();
    entry.reason = event.reason.clone();
    // Not every status carries the account (pause events do not), so the
    // last known one is kept, the same way the UI keeps it.
    if event.sa_email.is_some() {
        entry.sa_email = event.sa_email.clone();
    }
}

/// Emits an item's status and remembers it for `snapshot`.
pub fn emit_status(app: &AppHandle, event: ItemStatusEvent) {
    record_status(&event);
    let _ = app.emit("upload:item_status", event);
}

/// Emits an item's progress and remembers it for `snapshot`.
pub fn emit_progress(app: &AppHandle, event: ProgressEvent) {
    if let Some(entry) = registry().get_mut(&event.item_id) {
        entry.bytes_sent = event.bytes_sent;
        entry.total_bytes = event.total_bytes;
    }
    let _ = app.emit("upload:progress", event);
}

/// Every item the backend has handled since the app started, as last reported.
pub fn snapshot() -> Vec<ItemSnapshot> {
    let mut items: Vec<ItemSnapshot> = registry().values().cloned().collect();
    items.sort_by(|a, b| a.item_id.cmp(&b.item_id));
    items
}

/// Forgets items the UI has removed, so a reload does not bring them back.
pub fn forget(item_ids: &[String]) {
    let mut items = registry();
    for id in item_ids {
        items.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(id: &str, status: &str, sa: Option<&str>) -> ItemStatusEvent {
        ItemStatusEvent {
            item_id: id.to_string(),
            path: format!("/x/{id}"),
            kind: "file".to_string(),
            status: status.to_string(),
            message: None,
            sa_email: sa.map(str::to_string),
            reason: None,
        }
    }

    #[test]
    fn the_registry_keeps_the_last_status_and_account() {
        let id = "events-test-item";
        record_status(&status(id, "uploading", Some("a@x")));
        record_status(&status(id, "paused", None));
        let item = snapshot().into_iter().find(|i| i.item_id == id).unwrap();
        assert_eq!(item.status, "paused");
        assert_eq!(item.sa_email.as_deref(), Some("a@x"), "kept across pause");
        forget(&[id.to_string()]);
        assert!(snapshot().iter().all(|i| i.item_id != id));
    }
}
