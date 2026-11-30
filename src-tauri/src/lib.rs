use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
use tauri::{AppHandle, Emitter, Manager, State};

mod data_migration;
mod logbuf;
mod preflight;
mod rclone_tools;
pub mod remote_status;
mod send_buffer;
mod service;
mod tray;
mod upload;

use upload::events::ItemStatusEvent;
#[derive(Default)]
struct UploadControlState(tokio::sync::Mutex<Option<UploadControl>>);

#[derive(Clone)]
struct UploadControl {
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pause_tx: tokio::sync::watch::Sender<bool>,
    paused_items_tx: tokio::sync::watch::Sender<HashSet<String>>,
    /// Items are pushed here rather than handed to the job as a fixed list, so
    /// a running upload can be extended instead of cancelled and restarted.
    queue_tx: tokio::sync::mpsc::UnboundedSender<upload::scheduler::QueueItemInput>,
    tallies: std::sync::Arc<upload::scheduler::JobTallies>,
    /// True while the remote switch or the access password locks the app.
    service_rx: tokio::sync::watch::Receiver<bool>,
    /// Item id -> restarts on another account requested so far.
    restart_tx: tokio::sync::watch::Sender<HashMap<String, u64>>,
}

impl UploadControl {
    fn new(
        service_rx: tokio::sync::watch::Receiver<bool>,
    ) -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<upload::scheduler::QueueItemInput>,
    ) {
        let (pause_tx, _pause_rx) = tokio::sync::watch::channel(false);
        let (paused_items_tx, _paused_items_rx) = tokio::sync::watch::channel(HashSet::new());
        let (queue_tx, queue_rx) = tokio::sync::mpsc::unbounded_channel();
        let (restart_tx, _restart_rx) = tokio::sync::watch::channel(HashMap::new());
        (
            Self {
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                pause_tx,
                paused_items_tx,
                queue_tx,
                tallies: std::sync::Arc::new(upload::scheduler::JobTallies::default()),
                service_rx,
                restart_tx,
            },
            queue_rx,
        )
    }

    /// Asks every running process of these items to stop and start again on
    /// another service account.
    fn restart_items(&self, item_ids: &[String]) {
        if item_ids.is_empty() {
            return;
        }
        self.restart_tx.send_modify(|generations| {
            for id in item_ids {
                *generations.entry(id.clone()).or_default() += 1;
            }
        });
    }

    fn cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // Ensure any paused workers can wake up and observe cancellation.
        let _ = self.pause_tx.send(false);
    }

    fn is_canceled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// True while the worker pool is still reading from the queue.
    fn accepts_items(&self) -> bool {
        !self.is_canceled() && !self.queue_tx.is_closed()
    }

    fn set_paused(&self, paused: bool) {
        let _ = self.pause_tx.send(paused);
    }

    fn set_items_paused(&self, item_ids: &[String], paused: bool) {
        if item_ids.is_empty() {
            return;
        }
        let mut next = self.paused_items_tx.borrow().clone();
        if paused {
            for id in item_ids {
                next.insert(id.clone());
            }
        } else {
            for id in item_ids {
                next.remove(id);
            }
        }
        let _ = self.paused_items_tx.send(next);
    }

    /// Accept items onto the queue, marking each as preparing so the row does
    /// not sit on its previous state until a worker picks it up.
    fn enqueue(
        &self,
        app: &AppHandle,
        items: Vec<upload::scheduler::QueueItemInput>,
    ) -> Result<(), String> {
        for item in items {
            log::debug!(
                target: "rclone",
                "queue.enqueued id={} kind={} path={} dest={}",
                item.id,
                item.kind,
                item.path,
                item.destination_folder_id
            );
            self.tallies.record_enqueued();
            upload::events::emit_status(
                app,
                ItemStatusEvent {
                    item_id: item.id.clone(),
                    path: item.path.clone(),
                    kind: item.kind.clone(),
                    status: "preparing".to_string(),
                    message: None,
                    sa_email: None,
                    reason: None,
                },
            );
            self.queue_tx
                .send(item)
                .map_err(|e| format!("Failed to enqueue upload task: {e}"))?;
        }
        Ok(())
    }

    fn handle(&self) -> upload::scheduler::UploadControlHandle {
        upload::scheduler::UploadControlHandle {
            cancel: self.cancel.clone(),
            pause_rx: self.pause_tx.subscribe(),
            paused_items_rx: self.paused_items_tx.subscribe(),
            service_rx: self.service_rx.clone(),
            restart_rx: self.restart_tx.subscribe(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LocalPathKind {
    File,
    Folder,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClassifiedPath {
    path: String,
    kind: LocalPathKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileListEntry {
    file_path: String,
    total_bytes: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartUploadArgs {
    queue_items: Vec<upload::scheduler::QueueItemInput>,
    destination_folder_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PauseItemsArgs {
    item_ids: Vec<String>,
    paused: bool,
}

#[tauri::command]
async fn start_upload(
    window: tauri::Window,
    state: State<'_, UploadControlState>,
    args: StartUploadArgs,
) -> Result<(), String> {
    let app = window.app_handle();
    service::ensure_unlocked(app)?;
    let preferences = load_preferences(app.clone()).await?;

    let service_account_folder = preferences
        .service_account_folder_path
        .clone()
        .ok_or_else(|| "Service Account folder path is not set in Preferences.".to_string())?;

    let backup_service_account_folder = preferences.backup_service_account_folder_path.clone();
    let max_concurrent = preferences.max_concurrent_uploads;

    // Each item carries its own destination so one run can fan out to several
    // Drive folders. Anything that arrives without one falls back to the
    // job-level destination the sidebar supplies.
    let fallback_destination = args.destination_folder_id.trim().to_string();
    let mut queue_items = args.queue_items;
    for item in &mut queue_items {
        if item.destination_folder_id.trim().is_empty() {
            item.destination_folder_id = fallback_destination.clone();
        }
    }
    if let Some(missing) = queue_items
        .iter()
        .find(|item| item.destination_folder_id.trim().is_empty())
    {
        return Err(format!("No destination folder set for {}", missing.path));
    }

    // Appending to a job that is already running is the whole point of keeping
    // the queue in the control handle: starting a second batch used to cancel
    // the first one. One lock covers both the check and the new job, so two
    // Starts landing together cannot both find no job and cancel each other.
    let mut guard = state.0.lock().await;
    if let Some(existing) = guard.as_ref() {
        if existing.accepts_items() {
            log::debug!(
                target: "rclone",
                "queue.appended_to_running_job items={}",
                queue_items.len()
            );
            return existing.enqueue(app, queue_items);
        }
    }

    // No live job, so start one. Any stale handle is cancelled first.
    let service_rx = app
        .state::<std::sync::Arc<remote_status::ServiceCore>>()
        .subscribe();
    let (control, queue_rx) = UploadControl::new(service_rx);
    let control_handle = control.handle();
    let tallies = control.tallies.clone();
    if let Some(existing) = guard.take() {
        existing.cancel();
    }
    *guard = Some(control.clone());
    drop(guard);

    control.enqueue(app, queue_items)?;

    let app_for_task = app.clone();
    let prefs = rclone_preferences(&preferences);
    tokio::spawn(async move {
        let result = upload::rclone::run_rclone_job(
            app_for_task.clone(),
            control_handle,
            prefs,
            max_concurrent,
            service_account_folder,
            backup_service_account_folder,
            queue_rx,
            tallies,
        )
        .await;

        if let Err(e) = result {
            log::error!("Upload job failed: {e}");
        }

        // The pool has stopped, so this handle can no longer accept items.
        // Clearing it lets the next Start build a fresh job instead of pushing
        // into a queue nobody is reading.
        let state = app_for_task.state::<UploadControlState>();
        let mut guard = state.0.lock().await;
        if guard.as_ref().is_some_and(|c| !c.accepts_items()) {
            *guard = None;
        }
    });

    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerifyDestinationArgs {
    destination_folder_id: String,
}

/// The rclone-facing slice of the preferences, built in one place instead of
/// field by field in every command that shells out to rclone.
fn rclone_preferences(preferences: &AppPreferences) -> upload::rclone::RclonePreferences {
    upload::rclone::RclonePreferences {
        rclone_path: preferences.rclone_path.clone(),
        remote_name: preferences.rclone_remote_name.clone(),
        drive_chunk_size_mib: preferences.upload_chunk_size_mib,
        transfers: preferences.rclone_transfers,
        checkers: preferences.rclone_checkers,
        retries: preferences.rclone_retries,
        bandwidth_limit: preferences.rclone_bandwidth_limit.clone(),
        exclude_patterns: preferences.rclone_exclude_patterns.clone(),
        extra_args: preferences.rclone_extra_args.clone(),
        // Mbps (decimal megabits) to bytes per second.
        restart_slow_below_bytes_per_sec: f64::from(preferences.restart_slow_uploads_below_mbps)
            * 1_000_000.0
            / 8.0,
        auto_resume_after_limit: preferences.auto_resume_after_limit,
        verify_uploads: preferences.verify_uploads,
    }
}

/// Everything an rclone call needs: how to run it, and where the service
/// accounts live. Fails the same way for every command when the folder has not
/// been chosen yet.
async fn rclone_context(
    app: AppHandle,
) -> Result<(upload::rclone::RclonePreferences, String), String> {
    // Every Drive call goes through here, so this is where the remote switch
    // and the access password refuse them.
    service::ensure_unlocked(&app)?;
    let preferences = load_preferences(app).await?;
    let service_account_folder = preferences
        .service_account_folder_path
        .clone()
        .ok_or_else(|| "Service Account folder path is not set in Preferences.".to_string())?;

    Ok((rclone_preferences(&preferences), service_account_folder))
}

#[tauri::command]
async fn verify_destination(app: AppHandle, args: VerifyDestinationArgs) -> Result<(), String> {
    let (prefs, service_account_folder) = rclone_context(app).await?;

    upload::rclone::verify_destination(&prefs, &service_account_folder, &args.destination_folder_id)
        .await
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreflightArgs {
    /// Optional: the destination checks are skipped when nothing is set yet.
    destination_folder_id: Option<String>,
}

/// Verifies the whole setup - rclone, the remote, the service accounts and the
/// destination - before an upload rather than during one.
#[tauri::command]
async fn run_preflight(
    app: AppHandle,
    args: PreflightArgs,
) -> Result<Vec<preflight::PreflightCheck>, String> {
    service::ensure_unlocked(&app)?;
    let preferences = load_preferences(app).await?;
    let prefs = rclone_preferences(&preferences);

    Ok(preflight::run(
        &prefs,
        preferences.service_account_folder_path.clone(),
        args.destination_folder_id,
    )
    .await)
}

/// Raises Windows' default socket send buffer behind an elevation prompt and
/// returns the refreshed preflight check. See `send_buffer` for why this is
/// what stands between one file and the full link.
#[tauri::command]
async fn raise_send_buffer(app: AppHandle) -> Result<preflight::PreflightCheck, String> {
    service::ensure_unlocked(&app)?;
    // The elevation prompt blocks until the user answers it.
    let state = tokio::task::spawn_blocking(send_buffer::raise)
        .await
        .map_err(|e| format!("Could not apply the change: {e}"))?;
    Ok(preflight::send_buffer_check(state))
}

/// Shared drives the configured service accounts can see. The root of the
/// destination browser.
#[tauri::command]
async fn list_shared_drives(app: AppHandle) -> Result<Vec<upload::rclone::RemoteFolder>, String> {
    let (prefs, service_account_folder) = rclone_context(app).await?;
    upload::rclone::list_shared_drives(&prefs, &service_account_folder).await
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListRemoteFoldersArgs {
    folder_id: String,
}

/// Subfolders of one Drive folder, so the browser can descend a level at a time.
#[tauri::command]
async fn list_remote_folders(
    app: AppHandle,
    args: ListRemoteFoldersArgs,
) -> Result<Vec<upload::rclone::RemoteFolder>, String> {
    let folder_id = args.folder_id.trim();
    if folder_id.is_empty() {
        return Err("No folder to list.".to_string());
    }
    let (prefs, service_account_folder) = rclone_context(app).await?;
    upload::rclone::list_remote_folders(&prefs, &service_account_folder, folder_id).await
}

/// Contents of one Drive folder - folders and files - for the browser's
/// right-hand pane.
#[tauri::command]
async fn list_remote_entries(
    app: AppHandle,
    args: ListRemoteFoldersArgs,
) -> Result<Vec<upload::rclone::RemoteEntry>, String> {
    let folder_id = args.folder_id.trim();
    if folder_id.is_empty() {
        return Err("No folder to list.".to_string());
    }
    let (prefs, service_account_folder) = rclone_context(app).await?;
    upload::rclone::list_remote_entries(&prefs, &service_account_folder, folder_id).await
}

/// Human name for a folder the user pasted a link to. Returns null when it
/// cannot be resolved, which the sidebar renders as the bare ID.
#[tauri::command]
async fn resolve_folder_name(
    app: AppHandle,
    args: ListRemoteFoldersArgs,
) -> Result<Option<String>, String> {
    let folder_id = args.folder_id.trim();
    if folder_id.is_empty() {
        return Ok(None);
    }
    let (prefs, service_account_folder) = rclone_context(app).await?;
    Ok(upload::rclone::resolve_folder_name(&prefs, &service_account_folder, folder_id).await)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchRemoteFoldersArgs {
    drive_id: String,
    query: String,
}

/// Finds folders by name anywhere in one shared drive, so a destination deep in
/// a tree does not have to be clicked down to.
#[tauri::command]
async fn search_remote_folders(
    app: AppHandle,
    args: SearchRemoteFoldersArgs,
) -> Result<Vec<upload::rclone::RemoteFolder>, String> {
    let drive_id = args.drive_id.trim();
    if drive_id.is_empty() {
        return Err("No drive to search.".to_string());
    }
    let (prefs, service_account_folder) = rclone_context(app).await?;
    upload::rclone::search_remote_folders(&prefs, &service_account_folder, drive_id, &args.query)
        .await
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveItemLinksArgs {
    path: String,
    kind: String,
    destination_folder_id: String,
}

/// Looks up Drive IDs for an uploaded item so its share links can be copied.
/// Resolved on demand rather than tracked during upload, because rclone never
/// reports the IDs it creates.
#[tauri::command]
async fn resolve_item_links(
    app: AppHandle,
    args: ResolveItemLinksArgs,
) -> Result<upload::rclone::ItemLinks, String> {
    let (prefs, service_account_folder) = rclone_context(app).await?;

    upload::rclone::resolve_item_links(
        &prefs,
        &service_account_folder,
        &args.destination_folder_id,
        &args.path,
        &args.kind,
    )
    .await
}

#[tauri::command]
async fn pause_upload(state: State<'_, UploadControlState>, paused: bool) -> Result<(), String> {
    let guard = state.0.lock().await;
    // Returning Ok() with no control handle let the UI paint rows as paused
    // while rclone kept running. Report it instead so the caller can react.
    let Some(control) = guard.as_ref() else {
        return Err("No upload is running".to_string());
    };
    control.set_paused(paused);
    Ok(())
}

#[tauri::command]
async fn pause_items(
    state: State<'_, UploadControlState>,
    args: PauseItemsArgs,
) -> Result<(), String> {
    let guard = state.0.lock().await;
    let Some(control) = guard.as_ref() else {
        return Err("No upload is running".to_string());
    };
    log::debug!(
        target: "rclone",
        "upload.pause_request ids={:?} paused={}",
        args.item_ids,
        args.paused
    );
    control.set_items_paused(&args.item_ids, args.paused);
    Ok(())
}

#[tauri::command]
async fn cancel_upload(state: State<'_, UploadControlState>) -> Result<(), String> {
    let mut guard = state.0.lock().await;
    if let Some(control) = guard.take() {
        control.cancel();
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemIdsArgs {
    item_ids: Vec<String>,
}

/// Stops these uploads and starts them again straight away on another
/// service account. Files already in Drive are skipped.
#[tauri::command]
async fn restart_items(
    state: State<'_, UploadControlState>,
    args: ItemIdsArgs,
) -> Result<(), String> {
    let guard = state.0.lock().await;
    let Some(control) = guard.as_ref() else {
        return Err("No upload is running".to_string());
    };
    log::info!(target: "rclone", "upload.restart_request ids={:?}", args.item_ids);
    control.restart_items(&args.item_ids);
    Ok(())
}

/// Forgets which service accounts hit the daily upload limit, so the next
/// upload may use every account again. Returns how many were set aside.
#[tauri::command]
fn reset_account_limits(app: AppHandle) -> usize {
    upload::account_check::forget();
    upload::account_limits::clear(&app)
}

/// The last known state of every item the backend has handled this run, so a
/// reloaded window can pick up the uploads that kept going meanwhile.
#[tauri::command]
fn upload_snapshot() -> Vec<upload::events::ItemSnapshot> {
    upload::events::snapshot()
}

/// Forgets items the UI removed, so a reload does not bring them back.
#[tauri::command]
fn forget_upload_items(args: ItemIdsArgs) {
    upload::events::forget(&args.item_ids);
}

/// How much each service account has uploaded today, which are set aside and
/// why, and what the latest tests found.
#[tauri::command]
async fn account_usage(app: AppHandle) -> Result<upload::rclone::AccountsReport, String> {
    let preferences = load_preferences(app.clone()).await?;
    let folder = preferences
        .service_account_folder_path
        .ok_or_else(|| "Service Account folder path is not set in Preferences.".to_string())?;
    let backup = preferences.backup_service_account_folder_path;
    tokio::task::spawn_blocking(move || {
        upload::rclone::account_usage_report(&app, &folder, backup.as_deref())
    })
    .await
    .map_err(|e| format!("Could not read the accounts: {e}"))?
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckAccountsArgs {
    destination_folder_id: String,
}

/// Tests every service account with a tiny upload into the destination, to
/// tell an account's own daily limit from the project's request quota and
/// from a full destination. Returns how many accounts were tested.
#[tauri::command]
async fn check_accounts(app: AppHandle, args: CheckAccountsArgs) -> Result<usize, String> {
    let preferences = load_preferences(app.clone()).await?;
    service::ensure_unlocked(&app)?;
    let folder = preferences
        .service_account_folder_path
        .clone()
        .ok_or_else(|| "Service Account folder path is not set in Preferences.".to_string())?;
    upload::rclone::check_accounts(
        &app,
        &folder,
        preferences.backup_service_account_folder_path.as_deref(),
        args.destination_folder_id.trim(),
    )
    .await
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveDriveSourceArgs {
    link: String,
}

/// What a pasted Drive link points at, for "Copy from Drive link".
#[tauri::command]
async fn resolve_drive_source(
    app: AppHandle,
    args: ResolveDriveSourceArgs,
) -> Result<upload::rclone::DriveSource, String> {
    let (_, service_account_folder) = rclone_context(app).await?;
    upload::rclone::resolve_drive_source(&service_account_folder, &args.link).await
}

/// Walks the folder on a blocking thread: a big tree or a slow network drive
/// would otherwise hold an async worker - and the uploads' output readers on
/// it - for as long as the walk takes.
#[tauri::command]
async fn list_item_files(path: String, kind: LocalPathKind) -> Result<Vec<FileListEntry>, String> {
    tokio::task::spawn_blocking(move || list_item_files_blocking(path, kind))
        .await
        .map_err(|e| format!("Could not list the folder: {e}"))?
}

fn list_item_files_blocking(
    path: String,
    kind: LocalPathKind,
) -> Result<Vec<FileListEntry>, String> {
    let mut files = Vec::new();
    let path_buf = PathBuf::from(&path);

    match kind {
        LocalPathKind::File => {
            let metadata =
                std::fs::metadata(&path_buf).map_err(|e| format!("Failed to stat file: {e}"))?;
            files.push(FileListEntry {
                file_path: path_buf.to_string_lossy().to_string(),
                total_bytes: metadata.len(),
            });
        }
        LocalPathKind::Folder => {
            for entry in walkdir::WalkDir::new(&path_buf)
                .into_iter()
                .filter_map(Result::ok)
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                let file_path = entry.path().to_path_buf();
                // Skip files we cannot stat (broken symlinks, permission
                // denied) instead of failing the whole listing.
                let Ok(metadata) = std::fs::metadata(&file_path) else {
                    log::warn!("Skipping unreadable file while listing: {file_path:?}");
                    continue;
                };
                files.push(FileListEntry {
                    file_path: file_path.to_string_lossy().to_string(),
                    total_bytes: metadata.len(),
                });
            }
        }
    }

    files.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    Ok(files)
}
// Validation functions
fn validate_filename(filename: &str) -> Result<(), String> {
    // Regex pattern: only alphanumeric, dash, underscore, dot
    let filename_pattern = Regex::new(r"^[a-zA-Z0-9_-]+(\.[a-zA-Z0-9]+)?$")
        .map_err(|e| format!("Regex compilation error: {e}"))?;

    if filename.is_empty() {
        return Err("Filename cannot be empty".to_string());
    }

    if filename.len() > 100 {
        return Err("Filename too long (max 100 characters)".to_string());
    }

    if !filename_pattern.is_match(filename) {
        return Err(
            "Invalid filename: only alphanumeric characters, dashes, underscores, and dots allowed"
                .to_string(),
        );
    }

    Ok(())
}

fn validate_string_input(input: &str, max_len: usize, field_name: &str) -> Result<(), String> {
    if input.len() > max_len {
        return Err(format!("{field_name} too long (max {max_len} characters)"));
    }
    Ok(())
}

fn validate_theme(theme: &str) -> Result<(), String> {
    match theme {
        "light" | "dark" | "system" => Ok(()),
        _ => Err("Invalid theme: must be 'light', 'dark', or 'system'".to_string()),
    }
}

fn validate_speed_unit(unit: &str) -> Result<(), String> {
    match unit {
        "bytes" | "bits" => Ok(()),
        _ => Err("Invalid speed unit: must be 'bytes' or 'bits'".to_string()),
    }
}

fn validate_max_concurrent_uploads(value: u8) -> Result<(), String> {
    if (1..=10).contains(&value) {
        Ok(())
    } else {
        Err("Invalid maximum concurrent uploads: must be between 1 and 10".to_string())
    }
}

fn validate_upload_chunk_size_mib(value: u32) -> Result<(), String> {
    // rclone refuses any other size with "chunk size: 100Mi isn't a power of
    // two", so every upload would fail before sending a byte.
    if (1..=1024).contains(&value) && value.is_power_of_two() {
        Ok(())
    } else {
        Err(
            "Invalid upload chunk size: must be a power of two between 1 and 1024 MiB (8, 16, 32, 64, 128, 256, 512 or 1024)"
                .to_string(),
        )
    }
}

fn validate_restart_slow_uploads_below_mbps(value: u32) -> Result<(), String> {
    if value <= 10_000 {
        Ok(())
    } else {
        Err("Invalid slow-upload threshold: must be between 0 and 10000 Mbps".to_string())
    }
}

fn validate_rclone_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Invalid rclone path: must not be empty".to_string());
    }
    validate_string_input(path, 512, "Rclone path")?;
    Ok(())
}

fn validate_rclone_remote_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("Invalid rclone remote name: must not be empty".to_string());
    }
    validate_string_input(name, 64, "Rclone remote name")?;
    // The app adds the colon itself, so "gdrive:" became "gdrive::" and every
    // listing and upload failed with an obscure rclone error.
    let pattern = Regex::new(r"^[\p{L}\p{N}_.+@ -]+$")
        .map_err(|e| format!("Regex compilation error: {e}"))?;
    if !pattern.is_match(name) || name.starts_with(['-', ' ']) || name.ends_with(' ') {
        return Err(
            "Invalid rclone remote name: use letters, digits, spaces and _ . + @ - only (no colon)"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_rclone_transfers(value: u16) -> Result<(), String> {
    if (1..=64).contains(&value) {
        Ok(())
    } else {
        Err("Invalid rclone transfers: must be between 1 and 64".to_string())
    }
}

fn validate_rclone_checkers(value: u16) -> Result<(), String> {
    if (1..=64).contains(&value) {
        Ok(())
    } else {
        Err("Invalid rclone checkers: must be between 1 and 64".to_string())
    }
}

fn validate_rclone_retries(value: u16) -> Result<(), String> {
    if value <= 20 {
        Ok(())
    } else {
        Err("Invalid rclone retries: must be between 0 and 20".to_string())
    }
}

fn validate_rclone_bandwidth_limit(value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    validate_string_input(trimmed, 32, "Rclone bandwidth limit")?;
    // Accept rclone size suffixes, e.g. "512k", "10M", "1.5G".
    let pattern = Regex::new(r"(?i)^\d+(\.\d+)?[bkmgt]?$")
        .map_err(|e| format!("Regex compilation error: {e}"))?;
    if !pattern.is_match(trimmed) {
        return Err(
            "Invalid bandwidth limit: use a number with an optional B/K/M/G/T suffix, e.g. 10M"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_rclone_exclude_patterns(patterns: &[String]) -> Result<(), String> {
    if patterns.len() > 50 {
        return Err("Too many exclude patterns (max 50).".to_string());
    }
    for pattern in patterns {
        if pattern.trim().is_empty() {
            return Err("Exclude patterns cannot be empty.".to_string());
        }
        validate_string_input(pattern, 256, "Exclude pattern")?;
    }
    Ok(())
}

fn validate_rclone_extra_args(lines: &[String]) -> Result<(), String> {
    if lines.len() > 50 {
        return Err("Too many extra rclone flags (max 50).".to_string());
    }
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            return Err("Extra rclone flags cannot be empty.".to_string());
        }
        if !line.starts_with('-') {
            return Err(format!(
                "\"{line}\" is not a flag: each line must start with \"-\"."
            ));
        }
        validate_string_input(line, 256, "Extra rclone flag")?;
    }
    Ok(())
}

fn validate_service_account_json_path(path: &Option<String>) -> Result<(), String> {
    let Some(path) = path else {
        return Ok(());
    };

    validate_string_input(path, 1024, "Service account credentials folder path")?;
    Ok(())
}

fn validate_destination_presets(presets: &[DestinationPreset]) -> Result<(), String> {
    if presets.len() > 50 {
        return Err("Too many destination presets (max 50).".to_string());
    }
    for (i, p) in presets.iter().enumerate() {
        validate_string_input(&p.id, 64, "Destination preset id")?;
        validate_string_input(&p.name, 80, "Destination preset name")?;
        validate_string_input(&p.url, 1024, "Destination preset URL")?;
        if p.name.trim().is_empty() {
            return Err(format!(
                "Destination preset name cannot be empty (index {i})"
            ));
        }
        if p.url.trim().is_empty() {
            return Err(format!(
                "Destination preset URL cannot be empty (index {i})"
            ));
        }
    }
    Ok(())
}

// Preferences data structure
// Only contains settings that should be persisted to disk
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DestinationPreset {
    pub id: String,
    pub name: String,
    pub url: String,
    /// Pinned destinations are listed in the sidebar; the rest stay in its
    /// dropdown. Defaults to false so presets saved before this existed load.
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct AppPreferences {
    pub theme: String,
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// Post a system notification when a batch finishes. On by default because
    /// a long upload is something you leave running in the background.
    #[serde(default = "default_notify_on_completion")]
    pub notify_on_completion: bool,
    /// Play a sound with the completion notification.
    #[serde(default = "default_notification_sound")]
    pub notification_sound: bool,
    /// Show transfer rates in bytes ("bytes" -> MiB/s) or bits ("bits" -> Mbps).
    #[serde(default = "default_speed_unit")]
    pub speed_unit: String,
    /// Show the menu bar / tray icon with upload progress.
    #[serde(default = "default_show_tray_icon")]
    pub show_tray_icon: bool,
    /// Closing the window hides it instead of quitting, leaving the upload
    /// running. Off by default: a window that vanishes on close surprises
    /// people, so it is opt-in and only honoured while the tray icon is shown.
    #[serde(default)]
    pub close_to_tray: bool,
    #[serde(alias = "serviceAccountJsonPath")]
    pub service_account_folder_path: Option<String>,
    /// A second folder of service accounts, used for uploads only while no
    /// account of the main folder can take one - every one at its limit.
    #[serde(default)]
    pub backup_service_account_folder_path: Option<String>,
    pub max_concurrent_uploads: u8,
    pub upload_chunk_size_mib: u32,
    #[serde(default = "default_rclone_path")]
    pub rclone_path: String,
    #[serde(default = "default_rclone_remote_name")]
    pub rclone_remote_name: String,
    #[serde(default = "default_rclone_transfers")]
    pub rclone_transfers: u16,
    #[serde(default = "default_rclone_checkers")]
    pub rclone_checkers: u16,
    #[serde(default = "default_rclone_retries")]
    pub rclone_retries: u16,
    /// rclone `--bwlimit` value, e.g. "10M". Empty means unlimited.
    #[serde(default)]
    pub rclone_bandwidth_limit: String,
    /// Glob patterns passed to rclone as `--exclude`.
    #[serde(default)]
    pub rclone_exclude_patterns: Vec<String>,
    /// Extra flags appended to every upload command, one per line, for
    /// tuning that has no setting of its own - `--bind 0.0.0.0` to stay on
    /// IPv4, `--drive-disable-http2=false`, and the like.
    #[serde(default)]
    pub rclone_extra_args: Vec<String>,
    /// An upload moving slower than this (Mbps) may be restarted on a fresh
    /// connection or another service account; one at or above it never is.
    /// Zero turns those restarts off.
    #[serde(default = "default_restart_slow_uploads_below_mbps")]
    pub restart_slow_uploads_below_mbps: u32,
    /// When every service account is at its daily limit, wait for the first
    /// to free up and carry on, instead of stopping with "Limit reached".
    #[serde(default = "default_true")]
    pub auto_resume_after_limit: bool,
    /// Compare every finished upload with Drive by checksum.
    #[serde(default = "default_true")]
    pub verify_uploads: bool,
    /// Start uploads that a quit or restart interrupted as soon as the app
    /// opens again, instead of offering to.
    #[serde(default)]
    pub resume_interrupted_on_launch: bool,
    pub destination_presets: Vec<DestinationPreset>,
}

impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            theme: "system".to_string(),
            auto_check_updates: true,
            notify_on_completion: true,
            notification_sound: true,
            speed_unit: default_speed_unit(),
            show_tray_icon: true,
            close_to_tray: false,
            service_account_folder_path: None,
            backup_service_account_folder_path: None,
            max_concurrent_uploads: 3,
            // These are the values the app shipped with in January, which
            // measurably uploaded faster than every "tuned" set that followed.
            //
            // Raising --transfers looks like it should help, since throughput
            // is (files in flight) x (per-file speed). It does not: Drive
            // rate-limits per account, so past a handful of streams the extra
            // ones compete for the same quota, trigger 403 rateLimitExceeded,
            // and the resulting backoff loses more than the parallelism gains.
            // Four streams per rclone process, times max_concurrent_uploads
            // processes, is what actually saturated the link.
            upload_chunk_size_mib: 128,
            rclone_path: "rclone".to_string(),
            rclone_remote_name: "gdrive".to_string(),
            rclone_transfers: 4,
            rclone_checkers: 8,
            rclone_retries: default_rclone_retries(),
            rclone_bandwidth_limit: String::new(),
            rclone_exclude_patterns: Vec::new(),
            rclone_extra_args: Vec::new(),
            restart_slow_uploads_below_mbps: default_restart_slow_uploads_below_mbps(),
            auto_resume_after_limit: true,
            verify_uploads: true,
            resume_interrupted_on_launch: false,
            destination_presets: Vec::new(),
        }
    }
}

fn default_restart_slow_uploads_below_mbps() -> u32 {
    25
}

fn default_true() -> bool {
    true
}

fn default_rclone_retries() -> u16 {
    3
}

fn default_rclone_path() -> String {
    "rclone".to_string()
}

fn default_auto_check_updates() -> bool {
    true
}

fn default_notify_on_completion() -> bool {
    true
}

fn default_notification_sound() -> bool {
    true
}

fn default_speed_unit() -> String {
    "bytes".to_string()
}

fn default_show_tray_icon() -> bool {
    true
}

fn default_rclone_remote_name() -> String {
    "gdrive".to_string()
}

fn default_rclone_transfers() -> u16 {
    4
}

fn default_rclone_checkers() -> u16 {
    8
}

fn get_preferences_path(app: &AppHandle) -> Result<PathBuf, String> {
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data directory: {e}"))?;

    // Ensure the directory exists
    std::fs::create_dir_all(&app_data_dir)
        .map_err(|e| format!("Failed to create app data directory: {e}"))?;

    Ok(app_data_dir.join("preferences.json"))
}

/// Preferences read on the calling thread, falling back to defaults.
///
/// The tray setup and the window close handler are synchronous, so they cannot
/// await the command above; both only need a best-effort snapshot.
fn preferences_snapshot(app: &AppHandle) -> AppPreferences {
    get_preferences_path(app)
        .ok()
        .filter(|path| path.exists())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_default()
}

#[tauri::command]
async fn load_preferences(app: AppHandle) -> Result<AppPreferences, String> {
    log::debug!("Loading preferences from disk");
    let prefs_path = get_preferences_path(&app)?;

    if !prefs_path.exists() {
        log::info!("Preferences file not found, using defaults");
        return Ok(AppPreferences::default());
    }

    let contents = std::fs::read_to_string(&prefs_path).map_err(|e| {
        log::error!("Failed to read preferences file: {e}");
        format!("Failed to read preferences file: {e}")
    })?;

    let mut preferences: AppPreferences = serde_json::from_str(&contents).map_err(|e| {
        log::error!("Failed to parse preferences JSON: {e}");
        format!("Failed to parse preferences: {e}")
    })?;

    migrate_throughput_defaults(&mut preferences);
    migrate_chunk_size(&mut preferences);

    log::info!("Successfully loaded preferences");
    Ok(preferences)
}

/// Puts any of the "tuned" upload settings back onto the January values.
///
/// Two rounds of tuning (256 MiB/16 transfers, then 128 MiB/32) were both
/// slower in practice than the settings the app originally shipped with, and
/// both were written to disk - so restoring the defaults alone would leave
/// existing installs on the slow values.
///
/// Only the exact tuned combinations are recognised, so a deliberately
/// customised setting is left alone.
fn migrate_throughput_defaults(preferences: &mut AppPreferences) {
    let tuned = matches!(
        (
            preferences.upload_chunk_size_mib,
            preferences.rclone_transfers
        ),
        (256, 16) | (128, 32)
    );
    if !tuned {
        return;
    }

    log::info!(
        "Restoring January upload tuning (128MiB chunk, 4 transfers, 8 checkers) from {}MiB/{} transfers",
        preferences.upload_chunk_size_mib,
        preferences.rclone_transfers
    );
    preferences.upload_chunk_size_mib = 128;
    preferences.rclone_transfers = 4;
    if matches!(preferences.rclone_checkers, 16 | 32) {
        preferences.rclone_checkers = 8;
    }
}

/// Rounds a saved chunk size down to a power of two. Earlier versions let any
/// size through, and rclone fails every upload on one that is not.
fn migrate_chunk_size(preferences: &mut AppPreferences) {
    let size = preferences.upload_chunk_size_mib.clamp(1, 1024);
    let fixed = if size.is_power_of_two() {
        size
    } else {
        1 << (31 - size.leading_zeros())
    };
    if fixed != preferences.upload_chunk_size_mib {
        log::info!(
            "Upload chunk size {} MiB is not a power of two; using {fixed} MiB",
            preferences.upload_chunk_size_mib
        );
        preferences.upload_chunk_size_mib = fixed;
    }
}

#[tauri::command]
async fn save_preferences(app: AppHandle, preferences: AppPreferences) -> Result<(), String> {
    // Validate theme value
    validate_theme(&preferences.theme)?;
    validate_speed_unit(&preferences.speed_unit)?;
    validate_max_concurrent_uploads(preferences.max_concurrent_uploads)?;
    validate_upload_chunk_size_mib(preferences.upload_chunk_size_mib)?;
    validate_restart_slow_uploads_below_mbps(preferences.restart_slow_uploads_below_mbps)?;
    validate_rclone_path(&preferences.rclone_path)?;
    validate_rclone_remote_name(&preferences.rclone_remote_name)?;
    validate_rclone_transfers(preferences.rclone_transfers)?;
    validate_rclone_checkers(preferences.rclone_checkers)?;
    validate_rclone_retries(preferences.rclone_retries)?;
    validate_rclone_bandwidth_limit(&preferences.rclone_bandwidth_limit)?;
    validate_rclone_exclude_patterns(&preferences.rclone_exclude_patterns)?;
    validate_rclone_extra_args(&preferences.rclone_extra_args)?;
    validate_service_account_json_path(&preferences.service_account_folder_path)?;
    validate_service_account_json_path(&preferences.backup_service_account_folder_path)?;
    validate_destination_presets(&preferences.destination_presets)?;

    log::debug!("Saving preferences to disk: {preferences:?}");
    let prefs_path = get_preferences_path(&app)?;

    let json_content = serde_json::to_string_pretty(&preferences).map_err(|e| {
        log::error!("Failed to serialize preferences: {e}");
        format!("Failed to serialize preferences: {e}")
    })?;

    // Write to a temporary file first, flushed to disk, then rename: a
    // rename that reaches the disk before the data left an empty
    // preferences.json after a power cut, and every setting was lost.
    let temp_path = prefs_path.with_extension("tmp");

    write_durably(&temp_path, json_content.as_bytes()).map_err(|e| {
        log::error!("Failed to write preferences file: {e}");
        format!("Failed to write preferences file: {e}")
    })?;

    std::fs::rename(&temp_path, &prefs_path).map_err(|e| {
        log::error!("Failed to finalize preferences file: {e}");
        format!("Failed to finalize preferences file: {e}")
    })?;

    log::info!("Successfully saved preferences to {prefs_path:?}");
    Ok(())
}

/// Writes `bytes` to `path` and flushes them to the disk before returning.
fn write_durably(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The platform's default alert sound. Windows parses this name into its
/// `Sound` enum, where "Default" is the standard notification chime; macOS
/// takes an `NSSound` name, and "Ping" is the one always present in
/// /System/Library/Sounds.
#[cfg(target_os = "windows")]
const NOTIFICATION_SOUND_NAME: &str = "Default";
#[cfg(not(target_os = "windows"))]
const NOTIFICATION_SOUND_NAME: &str = "Ping";

#[tauri::command]
async fn send_native_notification(
    app: AppHandle,
    title: String,
    body: Option<String>,
    sound: Option<bool>,
) -> Result<(), String> {
    log::info!("Sending native notification: {title}");

    #[cfg(not(mobile))]
    {
        use tauri_plugin_notification::{NotificationExt, PermissionState};

        // Notifications need the user's consent before anything can be posted,
        // and the prompt only appears if we ask for it.
        match app.notification().permission_state() {
            Ok(PermissionState::Granted) => {}
            Ok(_) => match app.notification().request_permission() {
                Ok(PermissionState::Granted) => {}
                Ok(state) => {
                    log::info!("Notification permission not granted: {state:?}");
                    return Err("Notifications are not allowed for this app.".to_string());
                }
                Err(e) => {
                    log::warn!("Failed to request notification permission: {e}");
                    return Err(format!("Failed to request notification permission: {e}"));
                }
            },
            Err(e) => {
                // Not fatal: some platforms have no permission concept, so try
                // to show the notification anyway.
                log::warn!("Failed to read notification permission state: {e}");
            }
        }

        let mut notification = app.notification().builder().title(title);

        if let Some(body_text) = body {
            notification = notification.body(body_text);
        }

        // Silent unless asked: without a sound name the platform posts the
        // banner with no audio, which is why completions used to be quiet.
        if sound.unwrap_or(false) {
            notification = notification.sound(NOTIFICATION_SOUND_NAME);
        }

        match notification.show() {
            Ok(_) => {
                log::info!("Native notification sent successfully");
                Ok(())
            }
            Err(e) => {
                log::error!("Failed to send native notification: {e}");
                Err(format!("Failed to send notification: {e}"))
            }
        }
    }

    #[cfg(mobile)]
    {
        log::warn!("Native notifications not supported on mobile");
        Err("Native notifications not supported on mobile".to_string())
    }
}

/// Plays the OS alert sound.
///
/// A background completion already gets its sound from the notification itself;
/// this covers the case where the window is focused, since the system suppresses
/// banners (and their audio) for the frontmost app. Each platform's built-in
/// player is used rather than bundling an audio crate and a sound file.
#[tauri::command]
async fn play_notification_sound() -> Result<(), String> {
    let result = tokio::task::spawn_blocking(|| {
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
            use windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONASTERISK;
            // MessageBeep plays the user's configured notification sound. It
            // used to run through a hidden PowerShell, which antivirus
            // heuristics flag as malware.
            // SAFETY: MessageBeep takes no pointers.
            if unsafe { MessageBeep(MB_ICONASTERISK) } == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("afplay")
                .arg("/System/Library/Sounds/Ping.aiff")
                .status()
                .map(|_| ())
        }

        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            // canberra-gtk-play is part of libcanberra, present on most desktop
            // Linux installs; a missing binary just means no sound.
            std::process::Command::new("canberra-gtk-play")
                .args(["-i", "complete"])
                .status()
                .map(|_| ())
        }
    })
    .await;

    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            // Not fatal - the upload still finished and the UI already said so.
            log::warn!("Could not play the completion sound: {e}");
            Err(format!("Could not play the completion sound: {e}"))
        }
        Err(e) => {
            log::warn!("Completion sound task failed: {e}");
            Err(format!("Completion sound task failed: {e}"))
        }
    }
}

// Recovery functions - simple pattern for saving JSON data to disk
fn get_recovery_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data directory: {e}"))?;

    let recovery_dir = app_data_dir.join("recovery");

    // Ensure the recovery directory exists
    std::fs::create_dir_all(&recovery_dir)
        .map_err(|e| format!("Failed to create recovery directory: {e}"))?;

    Ok(recovery_dir)
}

#[tauri::command]
async fn save_emergency_data(app: AppHandle, filename: String, data: Value) -> Result<(), String> {
    log::info!("Saving emergency data to file: {filename}");

    // Validate filename with proper security checks
    validate_filename(&filename)?;

    // Validate data size (10MB limit)
    let data_str = serde_json::to_string(&data)
        .map_err(|e| format!("Failed to serialize data for size check: {e}"))?;
    if data_str.len() > 10_485_760 {
        return Err("Data too large (max 10MB)".to_string());
    }

    let recovery_dir = get_recovery_dir(&app)?;
    let file_path = recovery_dir.join(format!("{filename}.json"));

    let json_content = serde_json::to_string_pretty(&data).map_err(|e| {
        log::error!("Failed to serialize emergency data: {e}");
        format!("Failed to serialize data: {e}")
    })?;

    // Write to a temporary file first, then rename (atomic operation)
    let temp_path = file_path.with_extension("tmp");

    std::fs::write(&temp_path, json_content).map_err(|e| {
        log::error!("Failed to write emergency data file: {e}");
        format!("Failed to write data file: {e}")
    })?;

    std::fs::rename(&temp_path, &file_path).map_err(|e| {
        log::error!("Failed to finalize emergency data file: {e}");
        format!("Failed to finalize data file: {e}")
    })?;

    log::info!("Successfully saved emergency data to {file_path:?}");
    Ok(())
}

#[tauri::command]
async fn load_emergency_data(app: AppHandle, filename: String) -> Result<Value, String> {
    log::info!("Loading emergency data from file: {filename}");

    // Validate filename with proper security checks
    validate_filename(&filename)?;

    let recovery_dir = get_recovery_dir(&app)?;
    let file_path = recovery_dir.join(format!("{filename}.json"));

    if !file_path.exists() {
        log::info!("Recovery file not found: {file_path:?}");
        return Err("File not found".to_string());
    }

    let contents = std::fs::read_to_string(&file_path).map_err(|e| {
        log::error!("Failed to read recovery file: {e}");
        format!("Failed to read file: {e}")
    })?;

    let data: Value = serde_json::from_str(&contents).map_err(|e| {
        log::error!("Failed to parse recovery JSON: {e}");
        format!("Failed to parse data: {e}")
    })?;

    log::info!("Successfully loaded emergency data");
    Ok(data)
}

#[tauri::command]
async fn cleanup_old_recovery_files(app: AppHandle) -> Result<u32, String> {
    log::info!("Cleaning up old recovery files");

    let recovery_dir = get_recovery_dir(&app)?;
    let mut removed_count = 0;

    // Calculate cutoff time (7 days ago)
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("Failed to get current time: {e}"))?
        .as_secs();
    let seven_days_ago = now - (7 * 24 * 60 * 60);

    // Read directory and check each file
    let entries = std::fs::read_dir(&recovery_dir).map_err(|e| {
        log::error!("Failed to read recovery directory: {e}");
        format!("Failed to read directory: {e}")
    })?;

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                log::warn!("Failed to read directory entry: {e}");
                continue;
            }
        };

        let path = entry.path();

        // Only process JSON files
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }

        // Check file modification time
        let metadata = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                log::warn!("Failed to get file metadata: {e}");
                continue;
            }
        };

        let modified = match metadata.modified() {
            Ok(m) => m,
            Err(e) => {
                log::warn!("Failed to get file modification time: {e}");
                continue;
            }
        };

        let modified_secs = match modified.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_secs(),
            Err(e) => {
                log::warn!("Failed to convert modification time: {e}");
                continue;
            }
        };

        // Remove if older than 7 days
        if modified_secs < seven_days_ago {
            match std::fs::remove_file(&path) {
                Ok(_) => {
                    log::info!("Removed old recovery file: {path:?}");
                    removed_count += 1;
                }
                Err(e) => {
                    log::warn!("Failed to remove old recovery file: {e}");
                }
            }
        }
    }

    log::info!("Cleanup complete. Removed {removed_count} old recovery files");
    Ok(removed_count)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrayStatusArgs {
    /// Short text beside the menu bar icon, e.g. "42%". None clears it.
    title: Option<String>,
    tooltip: Option<String>,
}

/// Mirrors upload progress into the menu bar so a hidden window is not a blind
/// spot. No-op when the tray icon is turned off.
#[tauri::command]
fn update_tray_status(app: AppHandle, args: TrayStatusArgs) {
    tray::set_status(&app, args.title, args.tooltip);
}

/// Applies the "show tray icon" preference without a restart.
#[tauri::command]
fn set_tray_visible(app: AppHandle, visible: bool) -> Result<(), String> {
    tray::set_visible(&app, visible)
}

/// Feeds the log panel. The caller polls with the highest sequence it already
/// holds, so each line is only ever sent once.
#[tauri::command]
fn get_log_entries(after_seq: u64, limit: Option<usize>) -> logbuf::LogSnapshot {
    logbuf::snapshot(after_seq, limit.unwrap_or(1_000).clamp(1, 5_000))
}

#[tauri::command]
fn clear_log_entries() {
    logbuf::clear();
}

#[tauri::command]
async fn classify_paths(paths: Vec<String>) -> Vec<ClassifiedPath> {
    // A stat on a disconnected network drive can take seconds.
    tokio::task::spawn_blocking(move || classify_paths_blocking(paths))
        .await
        .unwrap_or_default()
}

fn classify_paths_blocking(paths: Vec<String>) -> Vec<ClassifiedPath> {
    paths
        .into_iter()
        .map(|path| {
            let kind = match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_dir() => LocalPathKind::Folder,
                Ok(_) => LocalPathKind::File,
                Err(e) => {
                    log::warn!("Failed to classify path {path:?}: {e}");
                    LocalPathKind::File
                }
            };

            ClassifiedPath { path, kind }
        })
        .collect()
}

// Create the native menu system
fn create_app_menu(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    log::info!("Setting up native menu system");

    // Build the main application submenu
    let app_submenu = SubmenuBuilder::new(app, "GDExplorer")
        .item(&MenuItemBuilder::with_id("about", "About GDExplorer").build(app)?)
        .separator()
        .item(&MenuItemBuilder::with_id("check-updates", "Check for Updates...").build(app)?)
        .separator()
        .item(
            &MenuItemBuilder::with_id("preferences", "Preferences...")
                .accelerator("CmdOrCtrl+,")
                .build(app)?,
        )
        .separator()
        .item(&PredefinedMenuItem::hide(app, Some("Hide GDExplorer"))?)
        .item(&PredefinedMenuItem::hide_others(app, None)?)
        .item(&PredefinedMenuItem::show_all(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::quit(app, Some("Quit GDExplorer"))?)
        .build()?;

    // Build the View submenu
    let view_submenu = SubmenuBuilder::new(app, "View")
        .item(
            &MenuItemBuilder::with_id("toggle-left-sidebar", "Toggle Left Sidebar")
                .accelerator("CmdOrCtrl+1")
                .build(app)?,
        )
        .item(
            &MenuItemBuilder::with_id("toggle-log-panel", "Toggle Log")
                .accelerator("CmdOrCtrl+2")
                .build(app)?,
        )
        .build()?;

    #[cfg(target_os = "macos")]
    let mut menu_builder = MenuBuilder::new(app).item(&app_submenu);
    #[cfg(not(target_os = "macos"))]
    let menu_builder = MenuBuilder::new(app).item(&app_submenu);

    #[cfg(target_os = "macos")]
    {
        // Build the Edit submenu to enable standard shortcuts (copy/paste/select all)
        let edit_submenu = SubmenuBuilder::new(app, "Edit")
            .item(&PredefinedMenuItem::undo(app, None)?)
            .item(&PredefinedMenuItem::redo(app, None)?)
            .separator()
            .item(&PredefinedMenuItem::cut(app, None)?)
            .item(&PredefinedMenuItem::copy(app, None)?)
            .item(&PredefinedMenuItem::paste(app, None)?)
            .item(&PredefinedMenuItem::select_all(app, None)?)
            .build()?;
        menu_builder = menu_builder.item(&edit_submenu);
    }

    // Build the main menu with submenus
    let menu = menu_builder.item(&view_submenu).build()?;

    // Set the menu for the app
    app.set_menu(menu)?;

    log::info!("Native menu system initialized successfully");
    Ok(())
}

/// Keeps rclone's per-second debug chatter out of the log file, stdout and the
/// webview console in a release build. The log panel is unaffected: its buffer
/// is a separate target with no filter.
fn skip_debug_in_release(metadata: &log::Metadata<'_>) -> bool {
    cfg!(debug_assertions) || metadata.level() <= log::Level::Info
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Before Tauri creates the new identifier's folders, or the webview its
    // storage in them: the user's data still lives under the old identifier.
    let carried_over = data_migration::carry_over();

    tauri::Builder::default()
        .manage(UploadControlState::default())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_log::Builder::new()
                // Use Debug level in development, Info in production
                .level(if cfg!(debug_assertions) {
                    log::LevelFilter::Debug
                } else {
                    log::LevelFilter::Info
                })
                // rclone's raw output is only ever logged at debug level. Without
                // this the log panel would be empty in a release build, which is
                // exactly where a user needs to see why a transfer failed.
                .level_for("rclone", log::LevelFilter::Debug)
                .targets([
                    // Always log to stdout for development
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout)
                        .filter(skip_debug_in_release),
                    // Log to webview console for development
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Webview)
                        .filter(skip_debug_in_release),
                    // Log to system logs on macOS (appears in Console.app)
                    #[cfg(target_os = "macos")]
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                        file_name: None,
                    })
                    .filter(skip_debug_in_release),
                    // Mirror every record into the in-memory buffer the log
                    // panel reads from.
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Dispatch(
                        fern::Dispatch::new()
                            .chain(Box::new(logbuf::BufferLogger) as Box<dyn log::Log>),
                    )),
                ])
                .build(),
        )
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_persisted_scope::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            log::info!("🚀 Application starting up");
            for line in &carried_over {
                log::info!("{line}");
            }
            log::debug!(
                "App handle initialized for package: {}",
                app.package_info().name
            );

            // Before anything else: a lock from the last run (maintenance, or
            // a password not yet entered) must hold from the first instant.
            let service = service::init(app.handle());
            app.manage(service);

            // Set up native menu system
            if let Err(e) = create_app_menu(app) {
                log::error!("Failed to create app menu: {e}");
                return Err(e);
            }

            // The tray is a user preference, so a failure to build it must not
            // stop the app from starting.
            if preferences_snapshot(app.handle()).show_tray_icon {
                if let Err(e) = tray::create(app.handle()) {
                    log::error!("Failed to create the tray icon: {e}");
                }
            }

            // Set up menu event handlers
            app.on_menu_event(move |app, event| {
                log::debug!("Menu event received: {:?}", event.id());

                match event.id().as_ref() {
                    "about" => {
                        log::info!("About menu item clicked");
                        // Emit event to React for handling
                        match app.emit("menu-about", ()) {
                            Ok(_) => log::debug!("Successfully emitted menu-about event"),
                            Err(e) => log::error!("Failed to emit menu-about event: {e}"),
                        }
                    }
                    "check-updates" => {
                        log::info!("Check for Updates menu item clicked");
                        // Emit event to React for handling
                        match app.emit("menu-check-updates", ()) {
                            Ok(_) => log::debug!("Successfully emitted menu-check-updates event"),
                            Err(e) => log::error!("Failed to emit menu-check-updates event: {e}"),
                        }
                    }
                    "preferences" => {
                        log::info!("Preferences menu item clicked");
                        // Emit event to React for handling
                        match app.emit("menu-preferences", ()) {
                            Ok(_) => log::debug!("Successfully emitted menu-preferences event"),
                            Err(e) => log::error!("Failed to emit menu-preferences event: {e}"),
                        }
                    }
                    "toggle-left-sidebar" => {
                        log::info!("Toggle Left Sidebar menu item clicked");
                        // Emit event to React for handling
                        match app.emit("menu-toggle-left-sidebar", ()) {
                            Ok(_) => {
                                log::debug!("Successfully emitted menu-toggle-left-sidebar event")
                            }
                            Err(e) => {
                                log::error!("Failed to emit menu-toggle-left-sidebar event: {e}")
                            }
                        }
                    }
                    "toggle-log-panel" => {
                        log::info!("Toggle Log menu item clicked");
                        // Emit event to React for handling
                        match app.emit("menu-toggle-log-panel", ()) {
                            Ok(_) => {
                                log::debug!("Successfully emitted menu-toggle-log-panel event")
                            }
                            Err(e) => {
                                log::error!("Failed to emit menu-toggle-log-panel event: {e}")
                            }
                        }
                    }
                    _ => {
                        log::debug!("Unhandled menu event: {:?}", event.id());
                    }
                }
            });

            // Example of different log levels
            log::trace!("This is a trace message (most verbose)");
            log::debug!("This is a debug message (development only)");
            log::info!("This is an info message (production)");
            log::warn!("This is a warning message");
            // log::error!("This is an error message");

            Ok(())
        })
        // Closing the window ends the app by default. With the tray icon
        // showing and the preference on, it hides instead so an upload keeps
        // running - the tray menu and the Dock icon bring it back.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let preferences = preferences_snapshot(app);
                if preferences.close_to_tray && app.tray_by_id(tray::TRAY_ID).is_some() {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            load_preferences,
            save_preferences,
            send_native_notification,
            play_notification_sound,
            save_emergency_data,
            load_emergency_data,
            cleanup_old_recovery_files,
            classify_paths,
            get_log_entries,
            clear_log_entries,
            update_tray_status,
            set_tray_visible,
            start_upload,
            verify_destination,
            list_shared_drives,
            list_remote_folders,
            list_remote_entries,
            resolve_folder_name,
            search_remote_folders,
            run_preflight,
            raise_send_buffer,
            pause_upload,
            pause_items,
            resolve_item_links,
            cancel_upload,
            restart_items,
            reset_account_limits,
            upload_snapshot,
            forget_upload_items,
            account_usage,
            check_accounts,
            resolve_drive_source,
            list_item_files,
            rclone_tools::install_rclone,
            rclone_tools::detect_rclone,
            rclone_tools::configure_rclone_remote,
            service::service_lock,
            service::check_service_status,
            service::unlock_access,
            service::all_users_install_notice,
            service::dismiss_all_users_install_notice
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|_app, _event| {
            // Quitting - from the tray, by closing the window, or to install
            // an update - used to leave every rclone running: uploading
            // unseen, or frozen mid-pause on macOS, and the next launch sent
            // the same files again beside them.
            if let tauri::RunEvent::Exit = _event {
                if let Some(state) = _app.try_state::<UploadControlState>() {
                    if let Ok(mut guard) = state.0.try_lock() {
                        if let Some(control) = guard.take() {
                            control.cancel();
                        }
                    }
                }
                upload::rclone::kill_running_uploads();
                upload::account_usage::flush();
            }

            // Clicking the Dock icon has to bring a hidden window back, or
            // close-to-tray would leave the app reachable only from the menu
            // bar.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } = _event
            {
                tray::show_main_window(_app);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_prefs() -> AppPreferences {
        AppPreferences {
            upload_chunk_size_mib: 256,
            rclone_transfers: 16,
            rclone_checkers: 16,
            ..AppPreferences::default()
        }
    }

    #[test]
    fn restores_january_tuning_from_the_first_tuned_set() {
        // 256MiB/16 was written to disk, so restoring the defaults alone would
        // leave existing installs on the slower settings.
        let mut prefs = legacy_prefs();
        migrate_throughput_defaults(&mut prefs);
        assert_eq!(prefs.upload_chunk_size_mib, 128);
        assert_eq!(prefs.rclone_transfers, 4);
        assert_eq!(prefs.rclone_checkers, 8);
    }

    #[test]
    fn restores_january_tuning_from_the_second_tuned_set() {
        let mut prefs = AppPreferences {
            upload_chunk_size_mib: 128,
            rclone_transfers: 32,
            rclone_checkers: 32,
            ..AppPreferences::default()
        };
        migrate_throughput_defaults(&mut prefs);
        assert_eq!(prefs.rclone_transfers, 4);
        assert_eq!(prefs.rclone_checkers, 8);
    }

    #[test]
    fn the_january_defaults_are_left_untouched() {
        // Already correct: the migration must not thrash them on every launch.
        let mut prefs = AppPreferences::default();
        migrate_throughput_defaults(&mut prefs);
        assert_eq!(prefs.upload_chunk_size_mib, 128);
        assert_eq!(prefs.rclone_transfers, 4);
        assert_eq!(prefs.rclone_checkers, 8);
    }

    #[test]
    fn leaves_a_customised_tuning_alone() {
        let mut prefs = AppPreferences {
            upload_chunk_size_mib: 64,
            rclone_transfers: 8,
            ..AppPreferences::default()
        };
        migrate_throughput_defaults(&mut prefs);
        assert_eq!(prefs.upload_chunk_size_mib, 64);
        assert_eq!(prefs.rclone_transfers, 8);
    }

    #[test]
    fn keeps_a_custom_checkers_value_during_migration() {
        let mut prefs = AppPreferences {
            rclone_checkers: 4,
            ..legacy_prefs()
        };
        migrate_throughput_defaults(&mut prefs);
        assert_eq!(prefs.rclone_transfers, 4);
        assert_eq!(prefs.rclone_checkers, 4);
    }

    #[test]
    fn a_chunk_size_rclone_would_refuse_is_rejected_and_repaired() {
        assert!(validate_upload_chunk_size_mib(128).is_ok());
        assert!(validate_upload_chunk_size_mib(100).is_err());
        assert!(validate_upload_chunk_size_mib(2048).is_err());

        let mut prefs = AppPreferences {
            upload_chunk_size_mib: 100,
            ..AppPreferences::default()
        };
        migrate_chunk_size(&mut prefs);
        assert_eq!(prefs.upload_chunk_size_mib, 64);
        let mut prefs = AppPreferences {
            upload_chunk_size_mib: 1000,
            ..AppPreferences::default()
        };
        migrate_chunk_size(&mut prefs);
        assert_eq!(prefs.upload_chunk_size_mib, 512);
    }

    #[test]
    fn a_remote_name_with_a_colon_is_refused() {
        assert!(validate_rclone_remote_name("gdrive").is_ok());
        assert!(validate_rclone_remote_name("my drive_2").is_ok());
        assert!(validate_rclone_remote_name("gdrive:").is_err());
        assert!(validate_rclone_remote_name("-x").is_err());
    }

    #[test]
    fn preferences_from_an_older_version_get_the_slow_upload_default() {
        let prefs: AppPreferences = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(prefs.restart_slow_uploads_below_mbps, 25);
    }

    #[test]
    fn the_new_defaults_pass_validation() {
        let prefs = AppPreferences::default();
        assert!(validate_upload_chunk_size_mib(prefs.upload_chunk_size_mib).is_ok());
        assert!(validate_rclone_transfers(prefs.rclone_transfers).is_ok());
        assert!(validate_rclone_checkers(prefs.rclone_checkers).is_ok());
        // Drive requires a power-of-two chunk size.
        assert_eq!(prefs.upload_chunk_size_mib.count_ones(), 1);
    }
}
