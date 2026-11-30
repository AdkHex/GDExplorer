use crate::upload::account_check;
use crate::upload::account_limits;
use crate::upload::account_usage;
use crate::upload::drive_api;
use crate::upload::events::{
    self, CompletedEvent, FileListEntry, FileListEvent, FileProgressEvent, ItemStatusEvent,
    ProgressEvent, Summary, REASON_LIMIT, REASON_LIMIT_WAIT, REASON_UNVERIFIED, REASON_VERIFIED,
    REASON_VERIFYING,
};
use crate::upload::memory::{self, MemoryBudget};
use crate::upload::scheduler::{
    wait_if_paused, JobTallies, QueueItemInput, UploadControlHandle, CANCELED,
};
use crate::upload::slow_accounts;
use crate::upload::speed_record;
use crate::upload::speed_watch::{SpeedWatch, Transfer, FUTILE_RUN, MAX_RESTART_STREAK};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch, Mutex};
use walkdir::WalkDir;

#[derive(Clone, Debug)]
pub struct RclonePreferences {
    pub rclone_path: String,
    pub remote_name: String,
    pub drive_chunk_size_mib: u32,
    pub transfers: u16,
    pub checkers: u16,
    pub retries: u16,
    /// `--bwlimit` value; empty means unlimited.
    pub bandwidth_limit: String,
    /// Glob patterns passed as repeated `--exclude` flags.
    pub exclude_patterns: Vec<String>,
    /// Extra flags for the upload command, one per line; each line is split
    /// on whitespace, so `--bind 0.0.0.0` is two arguments.
    pub extra_args: Vec<String>,
    /// A process moving at this many bytes per second or faster is never
    /// restarted for crawling; zero turns those restarts off. See `speed_watch`.
    pub restart_slow_below_bytes_per_sec: f64,
    /// Wait for an account to free up when every one is at its daily limit.
    pub auto_resume_after_limit: bool,
    /// Check each finished item against Drive by checksum.
    pub verify_uploads: bool,
}

#[derive(Clone, Debug)]
struct ServiceAccountFile {
    path: PathBuf,
    email: Option<String>,
    /// From the backup folder: used for uploads only while no account of the
    /// main folder can take one.
    backup: bool,
    last_used: u64,
    /// Times a process on this account was restarted for crawling. Such an
    /// account is picked only once every account with fewer marks has been.
    slow_marks: u32,
}

/// What every rclone process of a job shares.
struct Job {
    app: AppHandle,
    control: UploadControlHandle,
    prefs: RclonePreferences,
    sa_pool: Arc<Mutex<Vec<ServiceAccountFile>>>,
    sa_tick: Arc<AtomicU64>,
    /// Spots a process crawling on a bad flow or account, see `speed_watch`.
    watch: Arc<SpeedWatch>,
    /// Whether a crawling process may be restarted at all (the user can turn
    /// it off).
    auto_restart: bool,
    /// Whether an item waits for an account to free up when every one is at
    /// its daily limit, instead of stopping there.
    auto_resume: bool,
    /// Whether a finished item is checked against Drive by checksum.
    verify: bool,
    /// Items whose next run compares checksums, after a check found files
    /// that differ. See `finish_item`.
    checksum_items: std::sync::Mutex<HashSet<String>>,
    /// Items accepted but not finished; a small job has accounts to spare for
    /// racing them, see `run_on_best_account`.
    tallies: Arc<JobTallies>,
    /// Held while an item's Drive folder is found or created, so two items of
    /// the same name bound for the same destination cannot both find nothing
    /// and create one each. See `item_root_folder`.
    folder_lock: Mutex<()>,
    /// What every upload process reserves before it starts, see `memory`.
    memory: &'static MemoryBudget,
    running: RunningProcesses,
}

/// How many rclone processes each item has running, so an item says it is
/// waiting for memory only while none of its processes is uploading.
#[derive(Default)]
struct RunningProcesses(std::sync::Mutex<HashMap<String, usize>>);

impl RunningProcesses {
    fn counts(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn idle(&self, item_id: &str) -> bool {
        !self.counts().contains_key(item_id)
    }

    /// Counts a process of `item_id` as running until the guard is dropped.
    fn start(&self, item_id: &str) -> RunningProcess<'_> {
        *self.counts().entry(item_id.to_string()).or_default() += 1;
        RunningProcess {
            running: self,
            item_id: item_id.to_string(),
        }
    }
}

struct RunningProcess<'a> {
    running: &'a RunningProcesses,
    item_id: String,
}

impl Drop for RunningProcess<'_> {
    fn drop(&mut self) {
        let mut counts = self.running.counts();
        if let Some(count) = counts.get_mut(&self.item_id) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.item_id);
            }
        }
    }
}

/// Rations an item's or group's restarts for crawling, so a link that is
/// simply slow does not thrash: restarts count as a streak while each run
/// crawled within `FUTILE_RUN` of starting, and the streak ends at
/// `MAX_RESTART_STREAK`. A run that went well for longer starts a new streak.
struct RestartBudget {
    streak: u32,
    /// Restarts for crawling over the item's whole run. Each one re-sends the
    /// files in flight, so a long upload that keeps slowing down now stops
    /// being restarted after `MAX_RESTARTS` instead of starting over forever.
    total: u32,
    run_started: Instant,
}

/// Most restarts for crawling one item or fan-out group gets, in all.
const MAX_RESTARTS: u32 = 4;

impl RestartBudget {
    fn new() -> Self {
        Self {
            streak: 0,
            total: 0,
            run_started: Instant::now(),
        }
    }

    /// Marks the start of a run. Whether it may be restarted for crawling.
    fn starting(&mut self) -> bool {
        self.run_started = Instant::now();
        self.streak < MAX_RESTART_STREAK && self.total < MAX_RESTARTS
    }

    /// The run was stopped for crawling. A rerun that crawled again straight
    /// away tells the watch that the link itself has slowed.
    fn restarted(&mut self, watch: &SpeedWatch) {
        let quick = self.run_started.elapsed() < FUTILE_RUN;
        let was_rerun = self.streak > 0;
        self.total += 1;
        self.streak = if quick { self.streak + 1 } else { 1 };
        if quick && was_rerun {
            watch.restart_was_futile(Instant::now());
        }
    }
}

/// Why the rclone child process is being stopped early.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StopReason {
    None,
    Cancel,
    /// Windows only: pause is implemented by stopping rclone and re-running it
    /// on resume, because there is no portable SIGSTOP equivalent.
    PauseRestart,
    /// The process was crawling and is to be run again on a fresh flow, on
    /// another service account when there is one. See `speed_watch`.
    Restart,
    /// Another account proved faster for this upload. See `AccountRace`.
    Lost,
    /// The account hit Google's daily upload limit; the upload carries on on
    /// another one. See `account_limits`.
    DailyLimit,
    /// The user asked for the upload to be restarted on another account.
    Switch,
}

/// Internal sentinel error meaning "this item was paused, run it again once it
/// is resumed". Never surfaced to the UI.
const PAUSE_RESTART: &str = "__gdexplorer_pause_restart__";

/// Internal sentinel error meaning "this process crawled, run it again". Never
/// surfaced to the UI.
const RESTART: &str = "__gdexplorer_restart__";

/// Internal sentinel error meaning "another lane of the race won; nothing to
/// do". Never surfaced to the UI.
const LOST: &str = "__gdexplorer_lost__";

/// Internal sentinel error meaning "the account ran out of daily upload
/// allowance; run it again on another". Never surfaced to the UI.
const LIMIT_HIT: &str = "__gdexplorer_limit_hit__";

/// Internal sentinel error meaning "the user asked for another account; run
/// it again". Never surfaced to the UI.
const SWITCH: &str = "__gdexplorer_switch__";

/// Internal sentinel error meaning "every account is at its daily upload
/// limit". The worker reports it with `ALL_LIMITED_MESSAGE`.
const ALL_LIMITED: &str = "__gdexplorer_all_limited__";

/// What an item stopped by `ALL_LIMITED` says.
const ALL_LIMITED_MESSAGE: &str = "Every service account has reached Google's daily upload limit (about 750 GB per account per day). Retry once a limit resets or after adding accounts: files already in Drive are skipped.";

/// Internal prefix meaning "rclone itself crashed - most often out of memory -
/// run it again". The failure message follows it, for when the reruns run out.
/// See `after_crash`.
const CRASHED: &str = "__gdexplorer_crashed__";

/// How many times an item or fan-out group is run again after rclone crashed,
/// before the crash is reported as its failure. A crash used to fail the item
/// and every other upload running beside it, and each had to be started again
/// by hand.
const MAX_CRASH_RERUNS: u32 = 5;

/// How long a crashed process waits before running again, so whatever ran the
/// machine out of memory has a moment to give it back.
const CRASH_RERUN_DELAY: Duration = Duration::from_secs(10);

/// Keep the failure message useful without letting a pathological log line blow
/// up the UI tooltip.
const MAX_ERROR_DETAIL: usize = 600;

/// Runs the worker pool for the lifetime of a job.
///
/// The pool used to receive a fixed `Vec` of items and exit once it drained,
/// which is why starting a second batch had to cancel the first one. It now
/// pulls from a channel owned by `UploadControl`, so items can be appended to a
/// running job. Workers exit only when that sender is dropped (cancel, or a new
/// job replacing this one).
#[allow(clippy::too_many_arguments)]
pub async fn run_rclone_job(
    app: AppHandle,
    control: UploadControlHandle,
    prefs: RclonePreferences,
    max_concurrent: u8,
    service_account_folder: String,
    backup_service_account_folder: Option<String>,
    queue_rx: mpsc::UnboundedReceiver<QueueItemInput>,
    tallies: Arc<JobTallies>,
) -> Result<(), String> {
    let mut sa_files = load_account_pool(
        &service_account_folder,
        backup_service_account_folder.as_deref(),
    )?;
    if sa_files.is_empty() {
        return Err(
            "No valid service account JSON files found in the selected folder.".to_string(),
        );
    }
    // An account found crawling in the last day starts this job marked, so
    // it is picked only once every other account has been.
    let recently_slow = slow_accounts::recently_slow(&app);
    for account in &mut sa_files {
        if recently_slow.contains(&account.path) {
            account.slow_marks = 1;
        }
    }
    // Accounts that hit the daily upload limit lately are skipped for uploads
    // until it resets; see `account_limits`.
    account_limits::load(&app);
    let limited = sa_files
        .iter()
        .filter(|account| account_limits::is_limited(&account.path))
        .count();
    let backups = sa_files.iter().filter(|account| account.backup).count();
    if !recently_slow.is_empty() || limited > 0 || backups > 0 {
        log::info!(
            target: "rclone",
            "sa.pool_loaded accounts={} backup={backups} recently_slow={} set_aside={limited}",
            sa_files.len(),
            recently_slow.len()
        );
    }

    let concurrency = max_concurrent.clamp(1, 10) as usize;
    let memory = memory::machine_budget();
    log::info!(
        target: "rclone",
        "queue.worker_pool_started concurrency={concurrency} memory_budget_mib={}",
        memory.total_mib()
    );

    let floor = prefs.restart_slow_below_bytes_per_sec;
    account_usage::load(&app);
    let watch = SpeedWatch::with_absolute_floor(floor);
    let record = speed_record::load(&app);
    watch.seed_link_record(record.best_bytes_per_sec);
    watch.seed_process_record(record.best_process_bytes_per_sec);
    let (auto_resume, verify) = (prefs.auto_resume_after_limit, prefs.verify_uploads);
    let job = Arc::new(Job {
        app: app.clone(),
        control: control.clone(),
        prefs,
        sa_pool: Arc::new(Mutex::new(sa_files)),
        sa_tick: Arc::new(AtomicU64::new(0)),
        watch: Arc::new(watch),
        auto_restart: floor > 0.0,
        auto_resume,
        verify,
        checksum_items: std::sync::Mutex::new(HashSet::new()),
        tallies: tallies.clone(),
        folder_lock: Mutex::new(()),
        memory,
        running: RunningProcesses::default(),
    });
    let rx = Arc::new(Mutex::new(queue_rx));

    let mut worker_handles = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let app = app.clone();
        let control = control.clone();
        let rx = rx.clone();
        let job = job.clone();
        let tallies = tallies.clone();
        let fanout = concurrency;

        worker_handles.push(tokio::spawn(async move {
            loop {
                if control.is_canceled() {
                    break;
                }
                let item = {
                    let mut guard = rx.lock().await;
                    guard.recv().await
                };
                let Some(item) = item else { break };

                let result = run_rclone_for_item(&job, &item, fanout).await;
                job.checksum_items
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&item.id);
                account_usage::flush();

                match result {
                    Ok(()) => {
                        tallies.succeeded.fetch_add(1, Ordering::Relaxed);
                    }
                    // Cancelling is not a failure. Put the item back in the
                    // queue so it can simply be started again.
                    Err(err) if control.is_canceled() || err == CANCELED => {
                        tallies.canceled.fetch_add(1, Ordering::Relaxed);
                        emit_item_status(&app, &item, "queued", None, None);
                    }
                    // Not a failure either: nothing is wrong with the item,
                    // and a retry carries on where it stopped.
                    Err(err) if err == ALL_LIMITED => {
                        tallies.limited.fetch_add(1, Ordering::Relaxed);
                        events::emit_status(
                            &app,
                            ItemStatusEvent {
                                item_id: item.id.clone(),
                                path: item.path.clone(),
                                kind: item.kind.clone(),
                                status: "failed".to_string(),
                                message: Some(ALL_LIMITED_MESSAGE.to_string()),
                                sa_email: None,
                                reason: Some(REASON_LIMIT.to_string()),
                            },
                        );
                    }
                    Err(err) => {
                        tallies.failed.fetch_add(1, Ordering::Relaxed);
                        emit_item_status(&app, &item, "failed", Some(err), None);
                    }
                }

                // What this job achieved is the yardstick for the next one.
                speed_record::save(
                    &app,
                    speed_record::SpeedRecord {
                        best_bytes_per_sec: job.watch.link_record(),
                        best_process_bytes_per_sec: job.watch.process_record(),
                    },
                );

                // The batch is finished when the last accepted item settles.
                // Anything queued after this point starts a fresh batch, so the
                // tallies are cleared once reported.
                if tallies.record_finished() {
                    let (total, succeeded, failed, canceled) = tallies.snapshot();
                    let limited = tallies.limited.load(Ordering::Relaxed) as u32;
                    log::info!(
                        target: "rclone",
                        "queue.batch_complete total={total} succeeded={succeeded} failed={failed} canceled={canceled} limited={limited}"
                    );
                    let _ = app.emit(
                        "upload:completed",
                        CompletedEvent {
                            summary: Summary {
                                total,
                                succeeded,
                                failed,
                                canceled,
                                limited,
                            },
                        },
                    );
                    tallies.reset();
                }
            }
        }));
    }

    for handle in worker_handles {
        let _ = handle.await;
    }

    log::debug!(target: "rclone", "queue.worker_pool_stopped");
    Ok(())
}

async fn run_rclone_for_item(
    job: &Arc<Job>,
    item: &QueueItemInput,
    max_fanout: usize,
) -> Result<(), String> {
    let (app, prefs) = (&job.app, &job.prefs);
    let files = collect_file_list(item);
    let total_bytes: u64 = files
        .as_deref()
        .map(|list| list.iter().map(|f| f.total_bytes).sum())
        .unwrap_or(0);
    if let Some(file_list) = &files {
        let _ = app.emit(
            "upload:file_list",
            FileListEvent {
                item_id: item.id.clone(),
                files: file_list.clone(),
            },
        );
    }

    // A folder with several files fans its files out across service accounts,
    // so a single folder is no longer capped at one account's throughput. A
    // file item, an empty folder, or a folder the fan-out cannot express (see
    // `plan_folder_fanout`) keeps the single-process path.
    if item.kind == "folder" {
        if let Some(groups) = plan_folder_fanout(prefs, item, files.as_deref(), max_fanout).await {
            let root_id = run_folder_fanout(job, item, groups).await?;
            return match finish_item(job, item, &root_id, false).await? {
                Finish::Done => Ok(()),
                // One pass of a single process comparing checksums puts right
                // whatever the check found; it is checked again after.
                Finish::Repair => {
                    run_direct(job, item, false, total_bytes, Some(root_id), true).await
                }
            };
        }
    }

    // Each file's path below the Drive folder the item goes into; a file item
    // lands in its destination directly, under its own name.
    let relative: Vec<String> = match files.as_deref() {
        Some(list) if item.kind == "folder" => list
            .iter()
            .map(|file| relative_path(Path::new(&item.path), &file.file_path))
            .collect::<Result<_, _>>()
            .unwrap_or_default(),
        Some(list) => list
            .iter()
            .filter_map(|file| Path::new(&file.file_path).file_name())
            .map(|name| name.to_string_lossy().to_string())
            .collect(),
        None => Vec::new(),
    };
    let raceable = raceable(&relative, total_bytes);
    run_direct(job, item, raceable, total_bytes, None, false).await
}

/// Runs an item as one rclone process at a time until it is done.
///
/// On Windows a pause stops the child process, so the item has to be run
/// again when it resumes. rclone skips whatever already reached Drive, so
/// re-running is safe. The same goes for a process restarted for crawling, on
/// another account, or after a check found files that differ. Every run goes
/// into the same Drive folder - `root_id` when the caller already has it,
/// otherwise found or created on the first run.
async fn run_direct(
    job: &Arc<Job>,
    item: &QueueItemInput,
    raceable: bool,
    total_bytes: u64,
    root_id: Option<String>,
    mut repaired: bool,
) -> Result<(), String> {
    let (app, control) = (&job.app, &job.control);
    let root_folder = tokio::sync::OnceCell::new_with(root_id);
    let mut budget = RestartBudget::new();
    let mut crash_reruns = 0;
    // One carry across every run, so a rerun's progress picks up from what
    // the earlier runs already put in Drive instead of dropping to zero.
    let progress = ItemProgress::direct();
    // A server-side copy has no flow to refresh, so it is never restarted for
    // being slow.
    let restartable = item.kind != "drive";
    loop {
        let should_pause = control.is_held(&item.id);
        let initial_status = if should_pause { "paused" } else { "uploading" };
        log::debug!(
            target: "rclone",
            "upload.start id={} kind={} path={} paused={}",
            item.id,
            item.kind,
            item.path,
            should_pause
        );
        emit_item_status(app, item, initial_status, None, None);

        wait_if_paused(control, &item.id).await?;
        let root_id = root_folder
            .get_or_try_init(|| item_root_folder(job, item))
            .await?
            .clone();

        let may_restart = budget.starting() && job.auto_restart && restartable;
        let outcome = run_on_best_account(
            job,
            item,
            progress.clone(),
            &root_id,
            None,
            raceable,
            may_restart,
            total_bytes,
        )
        .await;
        let (sa_path, result) = match outcome {
            Ok(outcome) => outcome,
            Err(err) if err == ALL_LIMITED && job.auto_resume => {
                wait_for_allowance(job, item).await?;
                continue;
            }
            Err(err) => return Err(err),
        };
        match result {
            Ok(()) => match finish_item(job, item, &root_id, repaired).await? {
                Finish::Done => return Ok(()),
                Finish::Repair => {
                    repaired = true;
                    progress.restarting().await;
                }
            },
            Err(err) if err == LIMIT_HIT => {
                pause_for_burst(job, item).await?;
                progress.restarting().await;
            }
            Err(err) if err == PAUSE_RESTART || err == SWITCH => {
                progress.restarting().await;
            }
            Err(err) if err == RESTART => {
                budget.restarted(&job.watch);
                mark_slow(&job.sa_pool, &sa_path).await;
                slow_accounts::note(&job.app, &sa_path);
                progress.restarting().await;
            }
            Err(err) if err.starts_with(CRASHED) => {
                let failure = &err[CRASHED.len()..];
                if !rerun_after_crash(item, failure, &mut crash_reruns).await {
                    return Err(failure.to_string());
                }
                progress.restarting().await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// What comes after an item's upload succeeded.
enum Finish {
    Done,
    /// The check found files missing or different: run the upload once more,
    /// comparing checksums, and check again.
    Repair,
}

/// Checks a finished item against Drive (when the user has that on), then
/// reports it done. After one repair a mismatch is a failure, so a file that
/// keeps coming out different does not loop.
async fn finish_item(
    job: &Job,
    item: &QueueItemInput,
    root_id: &str,
    repaired: bool,
) -> Result<Finish, String> {
    let done = |reason: Option<&str>, message: Option<String>| {
        events::emit_status(
            &job.app,
            ItemStatusEvent {
                item_id: item.id.clone(),
                path: item.path.clone(),
                kind: item.kind.clone(),
                status: "done".to_string(),
                message,
                sa_email: None,
                reason: reason.map(str::to_string),
            },
        );
    };
    if !job.verify {
        done(None, None);
        return Ok(Finish::Done);
    }
    events::emit_status(
        &job.app,
        ItemStatusEvent {
            item_id: item.id.clone(),
            path: item.path.clone(),
            kind: item.kind.clone(),
            status: "uploading".to_string(),
            message: Some("Comparing checksums with Drive".to_string()),
            sa_email: None,
            reason: Some(REASON_VERIFYING.to_string()),
        },
    );
    match verify_item(job, item, root_id).await? {
        Check::Matched => {
            log::info!(target: "rclone", "upload.verified id={}", item.id);
            done(Some(REASON_VERIFIED), None);
            Ok(Finish::Done)
        }
        Check::NotChecked(why) => {
            log::warn!(target: "rclone", "upload.unverified id={} why={why}", item.id);
            done(Some(REASON_UNVERIFIED), Some(why));
            Ok(Finish::Done)
        }
        Check::Differs(summary) if !repaired => {
            log::warn!(
                target: "rclone",
                "upload.verify_mismatch id={} {summary} - uploading again with checksums",
                item.id
            );
            job.checksum_items
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(item.id.clone());
            Ok(Finish::Repair)
        }
        Check::Differs(summary) => Err(format!(
            "Checksum verification failed even after uploading again: {summary}"
        )),
    }
}

/// What checking an item against Drive found.
#[derive(Debug, PartialEq, Eq)]
enum Check {
    /// Every file is in Drive with the same checksum.
    Matched,
    /// Files missing from Drive or different there, summarised.
    Differs(String),
    /// The check could not say, and why. The upload itself succeeded.
    NotChecked(String),
}

/// Compares the item with what reached Drive, by MD5: `rclone check
/// --one-way`, which hashes the local files and reads Drive's own checksums,
/// so nothing is downloaded. A copy from a Drive link compares the two Drive
/// folders the same way.
async fn verify_item(job: &Job, item: &QueueItemInput, root_id: &str) -> Result<Check, String> {
    if item.kind == "drive" && item.source_is_folder == Some(false) {
        // `backend copyid` has no counterpart in `check`; Drive copies a file
        // server-side byte for byte.
        return Ok(Check::Matched);
    }
    let (sa_path, _) =
        select_service_account(&job.sa_pool, &job.sa_tick, Purpose::Metadata).await?;
    let source = if item.kind == "drive" {
        drive_source_remote(&job.prefs, item)
    } else {
        item.path.clone()
    };
    let mut args = vec![
        "check".to_string(),
        source,
        format!("{}:", job.prefs.remote_name),
        "--drive-root-folder-id".to_string(),
        root_id.to_string(),
        "--one-way".to_string(),
        "--combined".to_string(),
        "-".to_string(),
        "--checkers".to_string(),
        job.prefs.checkers.to_string(),
        "--drive-service-account-file".to_string(),
        sa_path.to_string_lossy().to_string(),
        "--log-level".to_string(),
        "NOTICE".to_string(),
    ];
    // A single file sits directly in the destination, so the check need not
    // walk everything else that is in there.
    if item.kind == "file" {
        args.push("--max-depth".to_string());
        args.push("1".to_string());
    }
    args.extend(exclude_args(&job.prefs));

    let admitted = job
        .memory
        .admit(
            memory::SMALL_PROCESS_MIB,
            || job.control.is_canceled(),
            |_| {},
        )
        .await;
    let Some(_memory) = admitted else {
        return Err(CANCELED.to_string());
    };
    log::info!(target: "rclone", "upload.verify id={} args={:?}", item.id, args);
    let child = build_rclone_command(&job.prefs.rclone_path, &args)
        .spawn()
        .map_err(|e| format!("Failed to start rclone: {e}"))?;
    // Hashing a big folder takes a while; a cancel drops the wait, and the
    // child with it (`kill_on_drop`).
    let output = child.wait_with_output();
    tokio::pin!(output);
    let output = loop {
        tokio::select! {
            done = &mut output => break done.map_err(|e| format!("Failed to run rclone: {e}"))?,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                if job.control.is_canceled() {
                    return Err(CANCELED.to_string());
                }
            }
        }
    };
    Ok(interpret_check(&output))
}

/// Reads `rclone check --combined -`: one line per file, `=` same, `*`
/// different, `+` only on this side (missing from Drive), `!` unreadable.
fn interpret_check(output: &std::process::Output) -> Check {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (mut differ, mut missing, mut unreadable) = (Vec::new(), Vec::new(), 0_usize);
    for line in stdout.lines() {
        if let Some(path) = line.strip_prefix("* ") {
            differ.push(path.to_string());
        } else if let Some(path) = line.strip_prefix("+ ") {
            missing.push(path.to_string());
        } else if line.starts_with("! ") {
            unreadable += 1;
        }
    }
    let sample = |paths: &[String]| {
        let shown: Vec<&str> = paths.iter().take(3).map(String::as_str).collect();
        let more = paths.len().saturating_sub(shown.len());
        if more > 0 {
            format!("{} and {more} more", shown.join(", "))
        } else {
            shown.join(", ")
        }
    };
    if !differ.is_empty() || !missing.is_empty() {
        let mut parts = Vec::new();
        if !differ.is_empty() {
            parts.push(format!(
                "{} different in Drive ({})",
                differ.len(),
                sample(&differ)
            ));
        }
        if !missing.is_empty() {
            parts.push(format!(
                "{} missing from Drive ({})",
                missing.len(),
                sample(&missing)
            ));
        }
        return Check::Differs(parts.join("; "));
    }
    if unreadable > 0 || !output.status.success() {
        let detail = describe_command_failure(output);
        return Check::NotChecked(if detail.is_empty() {
            "Could not compare checksums with Drive.".to_string()
        } else {
            format!("Could not compare checksums with Drive: {detail}")
        });
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("No common hash found") || stderr.contains("hashes could not be checked") {
        return Check::NotChecked(
            "Drive had no checksum to compare for some files, so only their sizes were compared."
                .to_string(),
        );
    }
    Check::Matched
}

/// Several accounts refused within this long is a burst of rate limiting
/// across the Cloud project, not each one's daily limit.
const BURST_WINDOW: Duration = Duration::from_secs(2 * 60);
const BURST_HITS: usize = 3;

/// How long uploads hold off once a burst is seen, so it passes instead of
/// setting aside account after account.
const BURST_PAUSE: Duration = Duration::from_secs(2 * 60);

/// With every account set aside, one is tried again this often: a mark can be
/// wrong, and Google's day does not always end when the mark does.
const PROBE_EVERY: Duration = Duration::from_secs(15 * 60);

/// After an account was refused with the daily-limit error: when several were
/// refused at once, holds the upload for `BURST_PAUSE` before the next account.
async fn pause_for_burst(job: &Job, item: &QueueItemInput) -> Result<(), String> {
    if account_limits::recent_hits(BURST_WINDOW) < BURST_HITS {
        return Ok(());
    }
    log::warn!(
        target: "rclone",
        "upload.rate_limit_burst id={} pause_s={}",
        item.id,
        BURST_PAUSE.as_secs()
    );
    events::emit_status(
        &job.app,
        ItemStatusEvent {
            item_id: item.id.clone(),
            path: item.path.clone(),
            kind: item.kind.clone(),
            status: "preparing".to_string(),
            message: Some(format!(
                "Google is refusing uploads on several accounts at once - its rate limit, most likely, rather than the daily one. Trying again in {}.",
                human_duration(BURST_PAUSE.as_secs())
            )),
            sa_email: None,
            reason: Some(REASON_LIMIT_WAIT.to_string()),
        },
    );
    let deadline = Instant::now() + BURST_PAUSE;
    while Instant::now() < deadline {
        if job.control.is_canceled() {
            return Err(CANCELED.to_string());
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = account_limits::cleared().notified() => return Ok(()),
        }
    }
    Ok(())
}

/// Holds an item while every account is set aside, saying when it will carry
/// on, until one frees up - or the user clears the limits, or cancels. Every
/// `PROBE_EVERY` the account set aside longest is tried again anyway, so a
/// wrong mark never stalls the queue for a day.
async fn wait_for_allowance(job: &Job, item: &QueueItemInput) -> Result<(), String> {
    log::info!(target: "rclone", "upload.limit_wait id={}", item.id);
    let mut next_probe = Instant::now() + PROBE_EVERY;
    loop {
        if job.control.is_canceled() {
            return Err(CANCELED.to_string());
        }
        let (paths, soonest) = {
            let pool = job.sa_pool.lock().await;
            if pool
                .iter()
                .any(|account| !account_limits::is_limited(&account.path))
            {
                log::info!(target: "rclone", "upload.limit_wait_over id={}", item.id);
                return Ok(());
            }
            let paths: Vec<PathBuf> = pool.iter().map(|account| account.path.clone()).collect();
            let soonest = pool
                .iter()
                .filter_map(|account| account_limits::limited_until(&account.path))
                .min();
            (paths, soonest)
        };
        if Instant::now() >= next_probe {
            next_probe = Instant::now() + PROBE_EVERY;
            if let Some(account) = account_limits::release_oldest(&paths) {
                log::info!(
                    target: "rclone",
                    "upload.limit_probe id={} sa={}",
                    item.id,
                    account.to_string_lossy()
                );
                continue;
            }
        }
        if job.control.is_held(&item.id) {
            emit_item_status(&job.app, item, "paused", None, None);
            wait_if_paused(&job.control, &item.id).await?;
            continue;
        }
        let until_free = soonest
            .map(|until| until.saturating_sub(unix_now()))
            .unwrap_or(60);
        let until_probe = next_probe
            .saturating_duration_since(Instant::now())
            .as_secs();
        let left = until_free.min(until_probe);
        events::emit_status(
            &job.app,
            ItemStatusEvent {
                item_id: item.id.clone(),
                path: item.path.clone(),
                kind: item.kind.clone(),
                status: "preparing".to_string(),
                message: Some(format!(
                    "Google refused every service account with its upload limit. Trying again in {}.",
                    human_duration(left)
                )),
                sa_email: None,
                reason: Some(REASON_LIMIT_WAIT.to_string()),
            },
        );
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(left.clamp(1, 15))) => {}
            _ = account_limits::cleared().notified() => {}
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// "3 h 12 min", "12 min", "under a minute".
fn human_duration(secs: u64) -> String {
    let minutes = secs.div_ceil(60);
    match (minutes / 60, minutes % 60) {
        (0, 0) => "under a minute".to_string(),
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// Whether a run that rclone crashed out of goes again: yes, after
/// `CRASH_RERUN_DELAY`, while `reruns` has not reached `MAX_CRASH_RERUNS`. A
/// rerun skips every file already in Drive, and is admitted for memory like
/// any other start, so it waits rather than crashing again into the same
/// shortage.
async fn rerun_after_crash(item: &QueueItemInput, failure: &str, reruns: &mut u32) -> bool {
    if *reruns >= MAX_CRASH_RERUNS {
        return false;
    }
    *reruns += 1;
    log::warn!(
        target: "rclone",
        "upload.crash_rerun id={} rerun={reruns}/{MAX_CRASH_RERUNS} detail={failure}",
        item.id
    );
    tokio::time::sleep(CRASH_RERUN_DELAY).await;
    true
}

/// Accounts an upload is started on at once when the job is small enough to
/// spare them. See `run_on_best_account`.
const RACE_LANES: usize = 4;

/// How long every lane runs before the one with the most bytes is kept.
const RACE_TRIAL: Duration = Duration::from_secs(15);

/// A lane this far ahead of every other after `RACE_EARLY_CALL` has won
/// already; waiting the full trial would only waste the losers' bandwidth.
const RACE_EARLY_CALL: Duration = Duration::from_secs(8);
const RACE_DECISIVE_LEAD: u64 = 4;

/// Below this the upload could finish inside the trial, and two lanes
/// finishing the same file would leave two copies in Drive.
const RACE_MIN_BYTES: u64 = 1024 * 1024 * 1024;

/// With more items than this in flight the accounts are the scarce resource
/// and every item gets one; racing only pays when most accounts are idle.
const RACE_MAX_OUTSTANDING: usize = 2;

/// A lane whose bytes fall this far short of the winner's was crawling, and
/// its account is marked so it is picked last for a while.
const RACE_CRAWL_FRACTION: u64 = 4;

/// Whether an upload may be raced (see `run_on_best_account`): it is one big
/// file, and `relative` - each file's path below the Drive folder the upload
/// goes into - puts that file directly in the folder.
///
/// Every lane is a whole rclone process writing into the same folder. A file a
/// lane finishes stays in Drive whichever lane wins, and rclone creates any
/// subfolder it cannot find, so a second file or a subfolder would land once
/// per lane.
fn raceable(relative: &[String], total_bytes: u64) -> bool {
    total_bytes >= RACE_MIN_BYTES && matches!(relative, [only] if !only.contains('/'))
}

#[derive(Default)]
struct RaceState {
    bytes: Vec<u64>,
    /// Lanes that stopped on their own - their account hit the daily limit -
    /// and so cannot be kept.
    withdrawn: Vec<bool>,
    winner: Option<usize>,
    /// The winner announces itself to the UI once, on its first reading
    /// after the decision.
    announced: bool,
}

/// One upload started on several accounts at once. Every lane reports its
/// byte counter; after the trial the lane with the most bytes wins and the
/// rest stop themselves on their next reading.
struct AccountRace {
    started: Instant,
    state: std::sync::Mutex<RaceState>,
}

impl AccountRace {
    fn new(lanes: usize, now: Instant) -> Self {
        Self {
            started: now,
            state: std::sync::Mutex::new(RaceState {
                bytes: vec![0; lanes],
                withdrawn: vec![false; lanes],
                ..RaceState::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RaceState> {
        self.state.lock().expect("race poisoned")
    }

    /// The lane with the most bytes among those still in the race.
    fn leader(state: &RaceState) -> Option<usize> {
        state
            .bytes
            .iter()
            .enumerate()
            .filter(|(lane, _)| !state.withdrawn.get(*lane).copied().unwrap_or(false))
            .max_by_key(|(lane, b)| (**b, std::cmp::Reverse(*lane)))
            .map(|(lane, _)| lane)
    }

    /// The lane stopped on its own and cannot be kept. Its bytes no longer
    /// count, so the race goes to one of the lanes still running.
    fn withdraw(&self, lane: usize) {
        let mut state = self.lock();
        if let Some(flag) = state.withdrawn.get_mut(lane) {
            *flag = true;
        }
        if let Some(bytes) = state.bytes.get_mut(lane) {
            *bytes = 0;
        }
    }

    /// Records a lane's byte counter and calls the race once it can be
    /// called: after the trial, or earlier with a decisive lead.
    fn report(&self, lane: usize, bytes: u64, now: Instant) {
        let mut state = self.lock();
        if state.winner.is_some() {
            return;
        }
        if let Some(slot) = state.bytes.get_mut(lane) {
            *slot = (*slot).max(bytes);
        }
        let elapsed = now.duration_since(self.started);
        let Some(leader) = Self::leader(&state) else {
            return;
        };
        let lead = state.bytes[leader];
        let decisive = elapsed >= RACE_EARLY_CALL
            && lead > 0
            && state
                .bytes
                .iter()
                .enumerate()
                .all(|(l, b)| l == leader || *b * RACE_DECISIVE_LEAD <= lead);
        if elapsed >= RACE_TRIAL || decisive {
            state.winner = Some(leader);
        }
    }

    /// A lane finished the whole upload: it has won, whatever the clock says,
    /// and the others must stop before they finish a second copy.
    fn finished(&self, lane: usize) {
        let mut state = self.lock();
        if state.winner.is_none() {
            state.winner = Some(lane);
        }
    }

    fn winner(&self) -> Option<usize> {
        self.lock().winner
    }

    fn is_winner(&self, lane: usize) -> bool {
        self.lock().winner == Some(lane)
    }

    fn lost(&self, lane: usize) -> bool {
        self.lock().winner.is_some_and(|w| w != lane)
    }

    /// Whether this lane's progress reaches the UI: the first lane until the
    /// race is called, then only the winner. The winner has at least the
    /// first lane's bytes, so the progress shown never goes backwards.
    fn may_report(&self, lane: usize) -> bool {
        match self.lock().winner {
            None => lane == 0,
            Some(w) => w == lane,
        }
    }

    /// True exactly once, for the winner, after the race is called.
    fn take_announcement(&self, lane: usize) -> bool {
        let mut state = self.lock();
        if state.winner == Some(lane) && !state.announced {
            state.announced = true;
            true
        } else {
            false
        }
    }

    fn bytes(&self, lane: usize) -> u64 {
        self.lock().bytes.get(lane).copied().unwrap_or(0)
    }
}

/// How one rclone process reports the item-level progress it produces.
#[derive(Clone)]
enum ItemProgress {
    /// This process owns the item and emits its status and progress directly.
    /// `carry` maps a rerun's readings back onto the first run's total, the
    /// same way `FolderAggregator` does for a group.
    Direct {
        carry: Arc<std::sync::Mutex<PartState>>,
    },
    /// Part of a folder fan-out: forward progress to the aggregator so the
    /// folder's total is the sum of every group, and let the coordinator emit
    /// status and completion.
    Fanout {
        aggregator: Arc<FolderAggregator>,
        part: usize,
    },
}

impl ItemProgress {
    fn direct() -> Self {
        ItemProgress::Direct {
            carry: Arc::default(),
        }
    }

    fn is_direct(&self) -> bool {
        matches!(self, ItemProgress::Direct { .. })
    }

    async fn report(
        &self,
        app: &AppHandle,
        item: &QueueItemInput,
        bytes: u64,
        total: u64,
        speed: Option<u64>,
    ) {
        match self {
            ItemProgress::Direct { carry } => {
                let (bytes, total) = {
                    let mut state = carry.lock().unwrap_or_else(|e| e.into_inner());
                    let mapped = match state.carried_total {
                        Some(carried) => carried_reading(carried, state.latest, bytes, total),
                        None => (bytes, total),
                    };
                    state.latest = (mapped.0, mapped.1, speed);
                    mapped
                };
                emit_progress(app, item, bytes, total, speed).await;
            }
            ItemProgress::Fanout { aggregator, part } => {
                aggregator.update(*part, bytes, total, speed).await;
            }
        }
    }

    /// Called before the process is run again, for whatever reason.
    async fn restarting(&self) {
        match self {
            ItemProgress::Direct { carry } => {
                let mut state = carry.lock().unwrap_or_else(|e| e.into_inner());
                if state.carried_total.is_none() && state.latest.1 > 0 {
                    state.carried_total = Some(state.latest.1);
                }
            }
            ItemProgress::Fanout { aggregator, part } => aggregator.restarting(*part).await,
        }
    }
}

/// One group's last reported progress: (bytes sent, total bytes, speed).
type PartProgress = (u64, u64, Option<u64>);

#[derive(Default)]
struct PartState {
    latest: PartProgress,
    /// The total the group reported before its process was restarted, so its
    /// readings can be mapped back onto it. See `carried_reading`.
    carried_total: Option<u64>,
}

/// Sums the progress of a folder's fan-out groups into one item-level reading.
struct FolderAggregator {
    app: AppHandle,
    item: QueueItemInput,
    /// group index -> that group's progress.
    parts: Mutex<HashMap<usize, PartState>>,
}

impl FolderAggregator {
    fn new(app: AppHandle, item: QueueItemInput) -> Self {
        Self {
            app,
            item,
            parts: Mutex::new(HashMap::new()),
        }
    }

    /// Called before a group's process is run again on another account.
    async fn restarting(&self, part: usize) {
        let mut parts = self.parts.lock().await;
        let state = parts.entry(part).or_default();
        if state.carried_total.is_none() && state.latest.1 > 0 {
            state.carried_total = Some(state.latest.1);
        }
    }

    async fn update(&self, part: usize, bytes: u64, total: u64, speed: Option<u64>) {
        let (bytes, total, speed) = {
            let mut parts = self.parts.lock().await;
            let state = parts.entry(part).or_default();
            let (bytes, total) = match state.carried_total {
                Some(carried) => carried_reading(carried, state.latest, bytes, total),
                None => (bytes, total),
            };
            state.latest = (bytes, total, speed);
            parts
                .values()
                .fold((0_u64, 0_u64, 0_u64), |(b, t, s), state| {
                    let (pb, pt, ps) = state.latest;
                    (b + pb, t + pt, s + ps.unwrap_or(0))
                })
        };
        emit_progress(&self.app, &self.item, bytes, total, Some(speed)).await;
    }
}

/// Maps a restarted group's reading back onto the total it had before.
///
/// A fresh rclone process counts only the files still to send, so its total
/// shrinks by whatever already reached Drive - which is exactly what counts as
/// sent. Until it has listed those files its total is still climbing, and a
/// complete total always covers at least what the group had left before the
/// restart; below that the last reading is repeated rather than overstated.
fn carried_reading(carried_total: u64, frozen: PartProgress, bytes: u64, total: u64) -> (u64, u64) {
    if total > carried_total {
        // More to send than the original list had: rclone knows better.
        return (bytes, total);
    }
    if total < carried_total.saturating_sub(frozen.0) {
        return (frozen.0, frozen.1);
    }
    ((carried_total - total) + bytes, carried_total)
}

/// A file's path relative to the folder root, in the forward-slash form rclone
/// uses on every platform.
///
/// `--files-from-raw` is one path per line, so a name with a line break in it
/// would be read as two paths that match nothing; such a folder is refused
/// here and goes through a single process instead.
fn relative_path(root: &Path, file_path: &str) -> Result<String, String> {
    let relative = Path::new(file_path)
        .strip_prefix(root)
        .map_err(|_| {
            format!(
                "File {file_path} is not inside the folder {}",
                root.display()
            )
        })?
        .to_string_lossy()
        .replace('\\', "/");
    if relative.contains(['\n', '\r']) {
        return Err(format!("File {file_path} has a line break in its name"));
    }
    Ok(relative)
}

/// Splits a folder's files into up to `max_groups` balanced groups, each a list
/// of paths relative to the folder root for rclone's `--files-from-raw`.
///
/// A top-level subfolder always goes to one group whole. Drive allows two
/// folders of the same name side by side, and rclone creates any folder it
/// cannot list, so two processes writing into the same new subfolder at the
/// same moment each created their own. The units - top-level files and
/// subfolders - are handed out largest-first to the group with the least work,
/// so one big unit cannot leave a group idle while another still has work.
fn partition_files(
    root: &Path,
    files: &[FileListEntry],
    max_groups: usize,
) -> Result<Vec<Vec<String>>, String> {
    // top-level entry -> (bytes under it, its files)
    let mut units: BTreeMap<String, (u64, Vec<String>)> = BTreeMap::new();
    for file in files {
        let relative = relative_path(root, &file.file_path)?;
        let unit = relative.split('/').next().unwrap_or(&relative).to_string();
        let entry = units.entry(unit).or_default();
        entry.0 += file.total_bytes;
        entry.1.push(relative);
    }
    let mut units: Vec<(u64, Vec<String>)> = units.into_values().collect();
    units.sort_by_key(|(size, _)| std::cmp::Reverse(*size));

    let group_count = max_groups.min(units.len()).max(1);
    let mut groups: Vec<(u64, Vec<String>)> = vec![(0, Vec::new()); group_count];
    for (size, paths) in units {
        let lightest = groups
            .iter_mut()
            .min_by_key(|(load, _)| *load)
            .expect("at least one group");
        lightest.0 += size;
        lightest.1.extend(paths);
    }
    Ok(groups
        .into_iter()
        .map(|(_, paths)| paths)
        .filter(|paths| !paths.is_empty())
        .collect())
}

/// Writes a file list for rclone's `--files-from-raw`, one path per line. The
/// raw variant reads each line verbatim, so names with leading/trailing spaces
/// or a leading `#` survive. Returns the temp file's path for the caller to
/// clean up.
///
/// The separator has to be a newline. rclone splits this file with a line
/// scanner, so a NUL-separated list is read as a single path that matches
/// nothing - and a `--files-from` entry that does not exist is skipped without
/// an error, so rclone then reports a successful copy of no files at all.
/// (`--files-from0` takes NUL, but only in releases from mid-2026 on.)
fn write_files_from(paths: &[String]) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let path = std::env::temp_dir().join(format!(
        "gdexplorer-files-from-{}-{}.txt",
        std::process::id(),
        stamp
    ));
    let mut contents = String::new();
    for entry in paths {
        contents.push_str(entry);
        contents.push('\n');
    }
    std::fs::write(&path, contents)
        .map_err(|e| format!("Failed to write rclone file list: {e}"))?;
    Ok(path)
}

/// Asks rclone which of a folder's files survive the exclude patterns.
///
/// rclone refuses `--exclude` next to `--files-from-raw` ("overrides all other
/// filters"), so a fanned-out folder cannot hand the patterns to `copy`.
/// Listing the local folder through rclone with the same patterns applies them
/// with rclone's own matcher, so the fan-out skips exactly what one process
/// would. Paths come back relative to the folder with forward slashes, the
/// same form `relative_path` produces.
async fn files_surviving_excludes(
    prefs: &RclonePreferences,
    root: &Path,
) -> Result<HashSet<String>, String> {
    let mut args = vec![
        "lsjson".to_string(),
        root.to_string_lossy().to_string(),
        "-R".to_string(),
        "--files-only".to_string(),
    ];
    args.extend(exclude_args(prefs));

    let output = run_rclone_to_completion(prefs, &args, Duration::from_secs(30 * 60)).await?;
    if !output.status.success() {
        let detail = describe_command_failure(&output);
        return Err(if detail.is_empty() {
            "Could not list the folder with the exclude patterns.".to_string()
        } else {
            format!("Could not list the folder with the exclude patterns: {detail}")
        });
    }

    let entries: Vec<LsJsonEntry> = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Could not read the folder listing: {e}"))?;
    Ok(entries
        .into_iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| entry.path)
        .collect())
}

/// Decides how a folder is split across rclone processes, or returns None when
/// it should go through a single process instead.
///
/// Single-process is the fallback for anything the fan-out cannot express:
/// fewer than two files once the exclude patterns are applied, a name
/// `--files-from-raw` cannot carry, or a listing that failed. Falling back
/// costs throughput, never correctness.
async fn plan_folder_fanout(
    prefs: &RclonePreferences,
    item: &QueueItemInput,
    files: Option<&[FileListEntry]>,
    max_fanout: usize,
) -> Option<Vec<(Vec<String>, u64)>> {
    let files = files?;
    if files.len() < 2 || max_fanout < 2 {
        return None;
    }
    let root = Path::new(&item.path);

    let kept: Vec<FileListEntry> = if exclude_args(prefs).is_empty() {
        files.to_vec()
    } else {
        match files_surviving_excludes(prefs, root).await {
            Ok(surviving) => files
                .iter()
                .filter(|file| {
                    relative_path(root, &file.file_path)
                        .is_ok_and(|relative| surviving.contains(&relative))
                })
                .cloned()
                .collect(),
            Err(err) => {
                log::warn!(
                    target: "rclone",
                    "upload.fanout_skipped id={} reason={err}",
                    item.id
                );
                return None;
            }
        }
    };

    match partition_files(root, &kept, max_fanout) {
        Ok(groups) if groups.len() > 1 => {
            // Each group's byte total decides whether it is worth racing.
            let sizes: HashMap<String, u64> = kept
                .iter()
                .filter_map(|file| {
                    relative_path(root, &file.file_path)
                        .ok()
                        .map(|relative| (relative, file.total_bytes))
                })
                .collect();
            Some(
                groups
                    .into_iter()
                    .map(|paths| {
                        let bytes = paths
                            .iter()
                            .map(|p| sizes.get(p).copied().unwrap_or(0))
                            .sum();
                        (paths, bytes)
                    })
                    .collect(),
            )
        }
        Ok(_) => None,
        Err(err) => {
            log::warn!(
                target: "rclone",
                "upload.fanout_skipped id={} reason={err}",
                item.id
            );
            None
        }
    }
}

/// The Drive folder every rclone process of an item uploads into, by ID: the
/// destination itself for a file, the item's own folder inside it for a
/// folder.
///
/// Drive allows two folders of the same name side by side, and rclone creates
/// a folder it cannot find by name. Processes that looked the item's folder up
/// at the same moment - the lanes of an account race, the groups of a
/// fan-out - each saw nothing and created their own, so one upload left four
/// `500 Miles (2026)` folders, three of them empty. The folder is found or
/// created here once, and every process, rerun and lane is handed its ID as
/// the root, so none of them ever looks it up by name.
///
/// One rclone run that crashes or loses its connection here used to fail the
/// item before a byte was sent, so a failed attempt is tried again on the next
/// account. Every attempt looks before it creates, so a folder an earlier
/// attempt did make is found, not made twice.
async fn item_root_folder(job: &Job, item: &QueueItemInput) -> Result<String, String> {
    if !makes_own_folder(item) {
        return Ok(item.destination_folder_id.clone());
    }
    let _serial = job.folder_lock.lock().await;
    let mut failure = String::new();
    for delay in [0, 3, 10] {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        // A listing or a mkdir is small, but dies like any rclone when the
        // machine is out of memory.
        let admitted = job
            .memory
            .admit(
                memory::SMALL_PROCESS_MIB,
                || job.control.is_canceled(),
                |hold| emit_hold(&job.app, item, hold),
            )
            .await;
        let Some(_memory) = admitted else {
            return Err(CANCELED.to_string());
        };
        match find_or_create_item_folder(job, item).await {
            Ok(id) => return Ok(id),
            Err(err) => {
                log::warn!(target: "rclone", "upload.folder_failed id={} err={err}", item.id);
                failure = err;
            }
        }
    }
    Err(failure)
}

/// One attempt of `item_root_folder`, on one service account.
async fn find_or_create_item_folder(job: &Job, item: &QueueItemInput) -> Result<String, String> {
    let name = item_folder_name(item);
    // A listing or a mkdir uploads nothing, so an account at its daily
    // upload limit does for it.
    let (sa_path, _) =
        select_service_account(&job.sa_pool, &job.sa_tick, Purpose::Metadata).await?;
    let find = || find_child_folder(&job.prefs, &sa_path, &item.destination_folder_id, &name);

    if let Some(id) = find().await? {
        log::info!(target: "rclone", "upload.folder id={} existing={id}", item.id);
        return Ok(id);
    }
    create_remote_folder(job, item, &sa_path).await?;
    // Drive can take a moment to list a folder it has just created.
    for delay in [0, 1, 2, 4] {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        if let Some(id) = find().await? {
            log::info!(target: "rclone", "upload.folder id={} created={id}", item.id);
            return Ok(id);
        }
    }
    Err(format!(
        "Created the folder \"{name}\" in Drive but could not find it again. Start the upload again; it will reuse that folder."
    ))
}

/// The ID of the folder called `name` directly inside `parent_id`. When Drive
/// already holds several, the first listed is as good as any.
async fn find_child_folder(
    prefs: &RclonePreferences,
    sa_path: &Path,
    parent_id: &str,
    name: &str,
) -> Result<Option<String>, String> {
    Ok(run_lsjson(prefs, sa_path, parent_id, LsMode::TopLevelDirs)
        .await?
        .into_iter()
        .find(|entry| entry.is_dir && entry.name == name)
        .and_then(|entry| entry.id))
}

/// Creates the item's folder in Drive. Only `item_root_folder` calls this,
/// once per item, after finding no folder of that name.
async fn create_remote_folder(
    job: &Job,
    item: &QueueItemInput,
    sa_path: &Path,
) -> Result<(), String> {
    let args = vec![
        "mkdir".to_string(),
        format!("{}:{}", job.prefs.remote_name, item_folder_name(item)),
        "--drive-root-folder-id".to_string(),
        item.destination_folder_id.clone(),
        "--drive-service-account-file".to_string(),
        sa_path.to_string_lossy().to_string(),
        "--use-json-log".to_string(),
    ];
    let output = run_rclone_to_completion(&job.prefs, &args, Duration::from_secs(60)).await?;
    if output.status.success() {
        return Ok(());
    }
    let detail = describe_command_failure(&output);
    Err(if detail.is_empty() {
        "Could not create the folder in Drive.".to_string()
    } else {
        format!("Could not create the folder in Drive: {detail}")
    })
}

/// Runs a folder item's files across several service accounts at once.
///
/// Each group is its own rclone process with its own service account, so the
/// folder is no longer limited to a single account's throughput. Progress is
/// summed across groups and reported once. Returns the item's Drive folder once
/// every group has finished; `finish_item` then reports it done.
async fn run_folder_fanout(
    job: &Arc<Job>,
    item: &QueueItemInput,
    groups: Vec<(Vec<String>, u64)>,
) -> Result<String, String> {
    let (app, control) = (&job.app, &job.control);
    let group_count = groups.len();

    let should_pause = control.is_held(&item.id);
    let status = if should_pause { "paused" } else { "uploading" };
    emit_item_status(app, item, status, None, None);

    wait_if_paused(control, &item.id).await?;
    let root_id = item_root_folder(job, item).await?;

    let aggregator = Arc::new(FolderAggregator::new(app.clone(), item.clone()));

    let mut tasks = Vec::with_capacity(group_count);
    for (part, (group, group_bytes)) in groups.into_iter().enumerate() {
        let raceable = raceable(&group, group_bytes);
        let files_from = write_files_from(&group)?;
        let job = job.clone();
        let item = item.clone();
        let root_id = root_id.clone();
        let aggregator = aggregator.clone();

        tasks.push(tokio::spawn(async move {
            let result = run_rclone_group(
                &job,
                &item,
                part,
                &root_id,
                &files_from,
                raceable,
                group_bytes,
                &aggregator,
            )
            .await;
            let _ = std::fs::remove_file(&files_from);
            result
        }));
    }

    let mut failures: Vec<String> = Vec::new();
    let mut canceled = false;
    let mut limited = false;
    for task in tasks {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                if err == CANCELED || control.is_canceled() {
                    canceled = true;
                } else if err == ALL_LIMITED {
                    limited = true;
                } else if !failures.contains(&err) {
                    failures.push(err);
                }
            }
            Err(join) => failures.push(format!("folder worker stopped: {join}")),
        }
    }

    if canceled || control.is_canceled() {
        return Err(CANCELED.to_string());
    }
    // A retry once the limit lifts redoes whatever else failed too, so the
    // limit is what the item says.
    if limited {
        if !failures.is_empty() {
            log::warn!(
                target: "rclone",
                "upload.limited_with_failures id={} failures={}",
                item.id,
                failures.join("; ")
            );
        }
        return Err(ALL_LIMITED.to_string());
    }
    if !failures.is_empty() {
        let mut detail = failures.join("; ");
        if detail.chars().count() > MAX_ERROR_DETAIL {
            detail = detail.chars().take(MAX_ERROR_DETAIL).collect::<String>() + "…";
        }
        return Err(detail);
    }

    log::info!(
        target: "rclone",
        "upload.done id={} status=ok groups={group_count}",
        item.id
    );
    Ok(root_id)
}

/// Runs one fan-out group to completion, running it again after a Windows
/// pause or a restart for crawling the same way the single-process path does.
#[allow(clippy::too_many_arguments)]
async fn run_rclone_group(
    job: &Arc<Job>,
    item: &QueueItemInput,
    part: usize,
    root_id: &str,
    files_from: &Path,
    raceable: bool,
    group_bytes: u64,
    aggregator: &Arc<FolderAggregator>,
) -> Result<(), String> {
    let mut budget = RestartBudget::new();
    let mut crash_reruns = 0;
    loop {
        wait_if_paused(&job.control, &item.id).await?;
        let progress = ItemProgress::Fanout {
            aggregator: aggregator.clone(),
            part,
        };
        let may_restart = budget.starting() && job.auto_restart;
        let outcome = run_on_best_account(
            job,
            item,
            progress,
            root_id,
            Some(files_from.to_path_buf()),
            raceable,
            may_restart,
            group_bytes,
        )
        .await;
        let (sa_path, result) = match outcome {
            Ok(outcome) => outcome,
            Err(err) if err == ALL_LIMITED && job.auto_resume => {
                wait_for_allowance(job, item).await?;
                continue;
            }
            Err(err) => return Err(err),
        };
        match result {
            Err(err) if err == LIMIT_HIT => {
                pause_for_burst(job, item).await?;
                aggregator.restarting(part).await;
            }
            Err(err) if err == PAUSE_RESTART || err == SWITCH => {
                aggregator.restarting(part).await;
            }
            Err(err) if err == RESTART => {
                budget.restarted(&job.watch);
                mark_slow(&job.sa_pool, &sa_path).await;
                slow_accounts::note(&job.app, &sa_path);
                aggregator.restarting(part).await;
                continue;
            }
            Err(err) if err.starts_with(CRASHED) => {
                let failure = &err[CRASHED.len()..];
                if !rerun_after_crash(item, failure, &mut crash_reruns).await {
                    return Err(failure.to_string());
                }
                aggregator.restarting(part).await;
            }
            other => return other,
        }
    }
}

/// Runs an upload on the account that proves fastest for it.
///
/// Google caps every account on its own - about 300 Mbps here - and throttles
/// a hard-used one to a small fraction of that for hours, so which account a
/// lone file lands on decides its speed several times over. When the job is
/// small enough to have accounts to spare and the upload is `raceable`, it is
/// started on `RACE_LANES` accounts at once; the lane with the most bytes
/// after the trial keeps going and the others are stopped. A stopped resumable
/// upload leaves nothing behind in Drive, and every lane writes into the one
/// folder `root_id` names, so the losers cost only the bandwidth they used.
/// Returns the account the upload ended up on with its result, so a crawl can
/// be charged to the right account. `needed` is roughly how many bytes the run
/// sends, so it goes to an account with that much allowance left today.
#[allow(clippy::too_many_arguments)]
async fn run_on_best_account(
    job: &Arc<Job>,
    item: &QueueItemInput,
    progress: ItemProgress,
    root_id: &str,
    files_from: Option<PathBuf>,
    raceable: bool,
    may_restart: bool,
    needed: u64,
) -> Result<(PathBuf, Result<(), String>), String> {
    let lanes = {
        // Only accounts with upload allowance left can take a lane; racing
        // fewer than there are lanes would put two lanes on one account.
        let pool = {
            let pool = job.sa_pool.lock().await;
            let backup = uses_backup(&pool);
            pool.iter()
                .filter(|account| account.backup == backup && can_take_upload(account))
                .count()
        };
        let outstanding = job.tallies.outstanding.load(Ordering::Relaxed);
        if raceable && outstanding <= RACE_MAX_OUTSTANDING {
            RACE_LANES.min(pool)
        } else {
            1
        }
    };

    if lanes < 2 {
        let (sa_path, sa_email) =
            select_service_account(&job.sa_pool, &job.sa_tick, Purpose::Upload { needed }).await?;
        let result = run_rclone_command(
            job,
            &sa_path,
            sa_email,
            item,
            &progress,
            root_id,
            files_from.as_deref(),
            may_restart,
            None,
        )
        .await;
        return Ok((sa_path, result));
    }

    let mut accounts = Vec::with_capacity(lanes);
    for _ in 0..lanes {
        accounts.push(
            select_service_account(&job.sa_pool, &job.sa_tick, Purpose::Upload { needed }).await?,
        );
    }
    log::info!(
        target: "rclone",
        "upload.race id={} lanes={} trial={}s",
        item.id,
        lanes,
        RACE_TRIAL.as_secs()
    );

    let race = Arc::new(AccountRace::new(lanes, Instant::now()));
    let mut tasks = Vec::with_capacity(lanes);
    for (lane, (sa_path, sa_email)) in accounts.iter().cloned().enumerate() {
        let job = job.clone();
        let item = item.clone();
        let progress = progress.clone();
        let root_id = root_id.to_string();
        let files_from = files_from.clone();
        let race = race.clone();
        tasks.push(tokio::spawn(async move {
            run_rclone_command(
                &job,
                &sa_path,
                sa_email,
                &item,
                &progress,
                &root_id,
                files_from.as_deref(),
                may_restart,
                Some((race, lane)),
            )
            .await
        }));
    }

    let mut results = Vec::with_capacity(lanes);
    for task in tasks {
        results.push(
            task.await
                .unwrap_or_else(|join| Err(format!("upload worker stopped: {join}"))),
        );
    }
    let results = &mut results;

    // The lane that finished, or that the race called, is the one whose
    // result counts. Every other lane was stopped with `LOST`.
    let winner = race.winner().or_else(|| {
        results
            .iter()
            .position(|r| r.as_ref().err().map(String::as_str) != Some(LOST))
    });
    let Some(winner) = winner else {
        return Ok((
            accounts[0].0.clone(),
            Err("no upload lane produced a result".to_string()),
        ));
    };

    let won = race.bytes(winner);
    for (lane, (sa_path, _)) in accounts.iter().enumerate() {
        if lane == winner {
            continue;
        }
        let bytes = race.bytes(lane);
        log::info!(
            target: "rclone",
            "upload.race_lost id={} sa={} bytes={bytes} winner_bytes={won}",
            item.id,
            sa_path.to_string_lossy()
        );
        if bytes * RACE_CRAWL_FRACTION < won {
            mark_slow(&job.sa_pool, sa_path).await;
            slow_accounts::note(&job.app, sa_path);
        }
    }
    log::info!(
        target: "rclone",
        "upload.race_won id={} sa={} bytes={won}",
        item.id,
        accounts[winner].0.to_string_lossy()
    );

    Ok((accounts[winner].0.clone(), results.swap_remove(winner)))
}

/// Runs one rclone process for an item or fan-out group.
///
/// With `may_restart`, a process whose transfers crawl next to what the job has
/// shown it can do (see `speed_watch`) is stopped and `RESTART` is returned,
/// so the caller runs it again on a fresh flow. As a lane of a `race`, the
/// process reports its bytes to the race, keeps its progress away from the UI
/// unless it is the lane being shown, and stops itself once another lane has
/// won.
#[allow(clippy::too_many_arguments)]
async fn run_rclone_command(
    job: &Job,
    sa_path: &Path,
    sa_email: Option<String>,
    item: &QueueItemInput,
    progress: &ItemProgress,
    root_id: &str,
    files_from: Option<&Path>,
    may_restart: bool,
    race: Option<(Arc<AccountRace>, usize)>,
) -> Result<(), String> {
    let (app, control, prefs) = (&job.app, &job.control, &job.prefs);
    if control.is_canceled() {
        return Err(CANCELED.to_string());
    }
    let shown = |race: &Option<(Arc<AccountRace>, usize)>| {
        race.as_ref()
            .is_none_or(|(race, lane)| race.may_report(*lane))
    };

    log::debug!(
        target: "rclone",
        "upload.sa id={} sa={}",
        item.id,
        sa_path.to_string_lossy()
    );
    let mut args = build_rclone_args(prefs, item, root_id, sa_path, files_from);
    // A repair pass after a check found files that differ compares checksums,
    // since size and time alone said they were the same.
    if job
        .checksum_items
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&item.id)
        && item.kind != "drive"
    {
        args.push("--checksum".to_string());
    }
    // A restart the user asks for from here on stops this process.
    let restart_generation = control.restart_generation(&item.id);

    // Admitted only once the memory it can use is free, and holding it until
    // the process exits; see `memory`. Until then the item says it is waiting,
    // unless another of its processes is already uploading.
    let files = match files_from {
        Some(list) => std::fs::read_to_string(list)
            .ok()
            .map(|paths| paths.lines().count()),
        // A server-side copy buffers nothing, so one slot covers it.
        None if item.kind == "file" || item.kind == "drive" => Some(1),
        None => None,
    };
    let footprint = memory::footprint_mib(&args, files);
    let mut held = false;
    let admitted = job
        .memory
        .admit(
            footprint,
            || control.is_canceled(),
            |hold| {
                if !held {
                    log::info!(
                        target: "rclone",
                        "upload.memory_hold id={} needs_mib={footprint} reason={hold}",
                        item.id
                    );
                }
                held = true;
                if shown(&race) && job.running.idle(&item.id) {
                    emit_hold(app, item, hold);
                }
            },
        )
        .await;
    let Some(_memory) = admitted else {
        return Err(CANCELED.to_string());
    };
    if control.is_canceled() {
        return Err(CANCELED.to_string());
    }
    if held {
        log::info!(target: "rclone", "upload.memory_admitted id={}", item.id);
    }
    let _running = job.running.start(&item.id);

    // A fan-out group says so too: after a Windows pause or a service lock
    // the item was left showing "paused", and nothing else set it back while
    // its groups uploaded again.
    if shown(&race) {
        let account = if progress.is_direct() {
            sa_email.clone()
        } else {
            None
        };
        emit_item_status(app, item, "uploading", None, account);
    }

    let mut command = build_rclone_command(&prefs.rclone_path, &args);
    command.env("GOMEMLIMIT", memory::go_memory_limit(footprint));

    log::debug!(
        target: "rclone",
        "upload.exec id={} cmd={} args={:?}",
        item.id,
        prefs.rclone_path,
        args
    );
    let mut child = command
        .spawn()
        .map_err(|e| format!("Failed to start rclone: {e}"))?;

    let pid = child
        .id()
        .ok_or_else(|| "Failed to get rclone process id".to_string())?;
    // Known to the app's exit handler, so quitting does not leave it running.
    let _tracked = TrackedProcess::new(pid);
    // Says the project's request quota is in use, for as long as this runs;
    // see `account_check::quiet`.
    let _active = account_check::active(&account_check::project_of(sa_email.as_deref()));

    let (done_tx, done_rx) = watch::channel(false);
    // The monitor observes pause/cancel but does not own the child, so it asks
    // this function to stop the process through `stop_tx`.
    let (stop_tx, mut stop_rx) = watch::channel(StopReason::None);
    let pause_task = tokio::spawn(monitor_pause_state(
        app.clone(),
        control.clone(),
        item.clone(),
        pid,
        restart_generation,
        stop_tx,
        done_rx,
    ));

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Missing stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Missing stderr".to_string())?;

    let (line_tx, mut line_rx) = mpsc::channel::<String>(256);
    let stdout_task = tokio::spawn(read_rclone_stream(stdout, line_tx.clone()));
    let stderr_task = tokio::spawn(read_rclone_stream(stderr, line_tx.clone()));
    drop(line_tx);

    let stream = job.watch.open_stream();
    let progress_re = progress_regex();
    let mut last_bytes = 0_u64;
    let mut last_total = 0_u64;
    let mut last_speed: Option<u64> = None;
    let mut last_file_progress: HashMap<String, (u64, u64, u64)> = HashMap::new();
    // Keep the most recent rclone errors so a failure can say what went wrong
    // instead of only reporting an exit code.
    let mut error_lines: Vec<String> = Vec::new();
    let mut crash_lines: Vec<String> = Vec::new();
    let mut recent_lines: Vec<String> = Vec::new();
    let mut stop_reason = StopReason::None;
    let mut stopped = false;
    // Bytes of this process already added to its account's daily total.
    let mut usage_counted = 0_u64;

    loop {
        tokio::select! {
            maybe_line = line_rx.recv() => {
                let Some(line) = maybe_line else { break };
                log::debug!(target: "rclone", "{}", line);

                if let Some(message) = extract_log_error(&line) {
                    // The account is out of daily allowance: every further
                    // chunk would fail the same way, so move on at once.
                    if stop_reason == StopReason::None && is_daily_limit_error(&message) {
                        log::warn!(
                            target: "rclone",
                            "upload.daily_limit id={} pid={} sa={}",
                            item.id,
                            pid,
                            sa_path.to_string_lossy()
                        );
                        stop_reason = StopReason::DailyLimit;
                        stopped = true;
                        stop_child(&mut child, pid, item, stop_reason).await;
                    }
                    if !error_lines.contains(&message) {
                        if error_lines.len() == 5 {
                            error_lines.remove(0);
                        }
                        error_lines.push(message);
                    }
                }
                if let Some(headline) = go_crash_line(&line) {
                    if crash_lines.len() < 3 {
                        crash_lines.push(headline.to_string());
                    }
                }
                if recent_lines.len() == 3 {
                    recent_lines.remove(0);
                }
                recent_lines.push(line.clone());

                if let Some(entries) = parse_json_file_progress(&line) {
                    for (file_path, bytes, total, speed) in &entries {
                        let should_emit = match last_file_progress.get(file_path) {
                            Some(previous) => *previous != (*bytes, *total, *speed),
                            None => true,
                        };
                        if should_emit {
                            last_file_progress.insert(file_path.clone(), (*bytes, *total, *speed));
                            if shown(&race) {
                                emit_file_progress(app, item, file_path, *bytes, *total, *speed).await;
                            }
                        }
                    }

                    // Judged on every stats line, not only when a counter
                    // moved: a process that has stopped moving is the one to
                    // catch.
                    let transfers: Vec<Transfer<'_>> = entries
                        .iter()
                        .map(|(name, bytes, size, _)| Transfer {
                            name,
                            bytes: *bytes,
                            size: *size,
                        })
                        .collect();
                    let crawling = job.watch.observe(stream, &transfers, Instant::now());
                    let may_restart_now = may_restart
                        && race.as_ref().is_none_or(|(race, lane)| race.is_winner(*lane));
                    if may_restart_now && stop_reason == StopReason::None && crawling {
                        log::info!(
                            target: "rclone",
                            "upload.restart_for_crawling id={} pid={} sa={}",
                            item.id,
                            pid,
                            sa_path.to_string_lossy()
                        );
                        stop_reason = StopReason::Restart;
                        stopped = true;
                        stop_child(&mut child, pid, item, stop_reason).await;
                    }
                }
                // Every lane and group counts against its own account's daily
                // allowance, shown or not.
                if let Some(sent) = stats_bytes(&line) {
                    let delta = if sent >= usage_counted { sent - usage_counted } else { sent };
                    usage_counted = sent;
                    account_usage::record(sa_path, delta);
                }
                if let Some((bytes, total, speed)) = parse_json_progress(
                    &line,
                    &item.path,
                    &item.kind,
                )
                .or_else(|| {
                    parse_progress_line(&progress_re, &line).map(|(b, t)| (b, t, None))
                }) {
                    if let Some((race, lane)) = &race {
                        race.report(*lane, bytes, Instant::now());
                        if race.lost(*lane) && stop_reason == StopReason::None {
                            log::info!(
                                target: "rclone",
                                "upload.race_stop id={} pid={} sa={} bytes={bytes}",
                                item.id,
                                pid,
                                sa_path.to_string_lossy()
                            );
                            stop_reason = StopReason::Lost;
                            stopped = true;
                            stop_child(&mut child, pid, item, stop_reason).await;
                        } else if race.take_announcement(*lane) {
                            // The winner takes over the row from the first
                            // lane, account and all.
                            if progress.is_direct() {
                                emit_item_status(app, item, "uploading", None, sa_email.clone());
                            }
                        }
                    }
                    if bytes != last_bytes || total != last_total || speed != last_speed {
                        last_bytes = bytes;
                        last_total = total;
                        last_speed = speed;
                        if shown(&race) {
                            progress.report(app, item, bytes, total, speed).await;
                        }
                    }
                }
            }
            changed = stop_rx.changed(), if !stopped => {
                if changed.is_err() {
                    // Monitor finished; nothing more will ask us to stop.
                    stopped = true;
                    continue;
                }
                let reason = *stop_rx.borrow();
                if reason == StopReason::None {
                    continue;
                }
                stop_reason = reason;
                stopped = true;
                stop_child(&mut child, pid, item, stop_reason).await;
            }
        }
    }

    job.watch.close_stream(stream);
    let _ = stdout_task.await;
    let _ = stderr_task.await;

    let _ = done_tx.send(true);
    let _ = pause_task.await;

    let status = child
        .wait()
        .await
        .map_err(|e| format!("Failed to wait for rclone: {e}"))?;

    if control.is_canceled() || stop_reason == StopReason::Cancel {
        return Err(CANCELED.to_string());
    }

    if stop_reason == StopReason::PauseRestart {
        return Err(PAUSE_RESTART.to_string());
    }
    if stop_reason == StopReason::Restart {
        return Err(RESTART.to_string());
    }
    if stop_reason == StopReason::Lost {
        return Err(LOST.to_string());
    }
    if stop_reason == StopReason::Switch {
        log::info!(
            target: "rclone",
            "upload.switch id={} from_sa={}",
            item.id,
            sa_path.to_string_lossy()
        );
        return Err(SWITCH.to_string());
    }
    let limit_line = error_lines
        .iter()
        .find(|line| is_daily_limit_error(line))
        .cloned();
    if stop_reason == StopReason::DailyLimit || (!status.success() && limit_line.is_some()) {
        // Paused, not yet held for the day: the same words also mean the
        // project's request quota ran out. A test upload says which.
        let accounts = check_accounts_of(&job.sa_pool.lock().await);
        account_check::refused(
            app,
            sa_path,
            limit_line.as_deref().unwrap_or_default(),
            accounts,
            &item.destination_folder_id,
        );
        if let Some((race, lane)) = &race {
            race.withdraw(*lane);
        }
        return Err(LIMIT_HIT.to_string());
    }

    if status.success() {
        log::info!(
            target: "rclone",
            "upload.done id={} status=ok",
            item.id
        );
        if let Some((race, lane)) = &race {
            // Finishing settles the race whatever the clock says; the other
            // lanes stop before they can finish a second copy.
            race.finished(*lane);
        }
        // Whatever refused this account before was not its daily limit.
        if usage_counted > 0 {
            account_limits::note_success(app, sa_path);
        }
        // `finish_item` reports it done, once it has been checked.
        let _ = sa_email;
        return Ok(());
    }

    let failure = describe_failure(&status, &error_lines, &crash_lines, &recent_lines);
    log::warn!(
        target: "rclone",
        "upload.failed id={} status={} detail={}",
        item.id,
        status,
        failure
    );

    if crash_lines.is_empty() {
        Err(failure)
    } else {
        Err(format!("{CRASHED}{failure}"))
    }
}

/// Shows an item as waiting for memory instead of uploading. See `memory`.
fn emit_hold(app: &AppHandle, item: &QueueItemInput, hold: memory::Hold) {
    emit_item_status(app, item, "preparing", Some(hold.to_string()), None);
}

/// Emits an item-level status through the registry the UI resyncs from.
fn emit_item_status(
    app: &AppHandle,
    item: &QueueItemInput,
    status: &str,
    message: Option<String>,
    sa_email: Option<String>,
) {
    events::emit_status(
        app,
        ItemStatusEvent {
            item_id: item.id.clone(),
            path: item.path.clone(),
            kind: item.kind.clone(),
            status: status.to_string(),
            message,
            sa_email,
            reason: None,
        },
    );
}

/// Stops the child process. A suspended process cannot act on a terminate
/// request, so it is always resumed first - this is what used to wedge the app
/// when cancelling a paused item.
async fn stop_child(
    child: &mut tokio::process::Child,
    pid: u32,
    item: &QueueItemInput,
    reason: StopReason,
) {
    #[cfg(unix)]
    {
        let _ = resume_process(pid);
    }
    match child.kill().await {
        Ok(()) => log::info!(
            target: "rclone",
            "upload.killed id={} pid={} reason={:?}",
            item.id,
            pid,
            reason
        ),
        Err(e) => log::warn!(
            target: "rclone",
            "upload.kill_failed id={} pid={} err={e}",
            item.id,
            pid
        ),
    }
}

/// Pull the human-readable message out of an rclone JSON log line, but only for
/// lines that actually represent a failure.
fn extract_log_error(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    let level = value.get("level").and_then(|v| v.as_str())?;
    if !matches!(level, "error" | "fatal" | "critical") {
        return None;
    }
    let msg = value.get("msg").and_then(|v| v.as_str())?.trim();
    if msg.is_empty() {
        return None;
    }
    let object = value
        .get("object")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim();
    Some(if object.is_empty() {
        msg.to_string()
    } else {
        format!("{object}: {msg}")
    })
}

/// Whether an rclone error says the account has used up Google's daily upload
/// allowance (about 750 GB). rclone recognises it by this exact message and,
/// with `--drive-stop-on-upload-limit`, gives up at once with "Received
/// upload limit error". A storage error is not about the account - the shared
/// drive is full, or the destination is not in a shared drive at all - so
/// another account would fail the same way, and it is left out: marking every
/// account in turn would only lock them all out for a day.
///
/// Google words the project's per-minute request quota the same way, so this
/// only says the account was refused; `account_check` tests what it was.
fn is_daily_limit_error(message: &str) -> bool {
    account_check::classify(message) == Some(account_check::Cause::LimitOrQuota)
}

/// The line itself when it is part of a Go crash headline - `panic: ...`,
/// `fatal error: ...` and the lines the runtime prints beside them.
///
/// A crashed rclone follows the headline with a trace of every goroutine, so
/// its last lines are only the tail of that trace: one folder creation failed
/// with "crypto/tls/conn.go:1550 +0x265; created by
/// crypto/tls.(*Conn).handshakeContext in goroutine 59", which says nothing
/// about why.
fn go_crash_line(line: &str) -> Option<&str> {
    const HEADLINES: [&str; 6] = [
        "panic: ",
        "fatal error: ",
        "runtime: ",
        "Exception 0x",
        "[signal ",
        "unexpected fault address",
    ];
    let line = line.trim();
    HEADLINES
        .iter()
        .any(|headline| line.starts_with(headline))
        .then_some(line)
}

/// How rclone crashed, from the headline lines `go_crash_line` picked out.
fn describe_crash(crash_lines: &[&str]) -> Option<String> {
    (!crash_lines.is_empty()).then(|| format!("rclone crashed - {}", crash_lines.join("; ")))
}

/// Build a failure message that tells the user what rclone actually complained
/// about, falling back to how it crashed, then to the last raw output when
/// nothing was tagged as an error (for example when rclone dies before it
/// starts logging JSON).
fn describe_failure(
    status: &std::process::ExitStatus,
    error_lines: &[String],
    crash_lines: &[String],
    recent_lines: &[String],
) -> String {
    let crash: Vec<&str> = crash_lines.iter().map(String::as_str).collect();
    let mut detail = if !error_lines.is_empty() {
        error_lines.join("; ")
    } else if let Some(crash) = describe_crash(&crash) {
        crash
    } else {
        recent_lines.join("; ")
    };

    if detail.chars().count() > MAX_ERROR_DETAIL {
        detail = detail.chars().take(MAX_ERROR_DETAIL).collect::<String>() + "…";
    }

    // Drive's own wording for this is easy to misread as "the account is full".
    if error_lines
        .iter()
        .any(|line| line.contains("do not have storage quota"))
    {
        detail.push_str(
            " - the destination is not inside a shared drive. Service accounts have no storage of their own, so they can only upload into shared drives.",
        );
    }

    let code = match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "terminated by signal".to_string(),
    };

    if detail.is_empty() {
        format!("rclone failed ({code})")
    } else {
        format!("rclone failed ({code}): {detail}")
    }
}

async fn emit_progress(
    app: &AppHandle,
    item: &QueueItemInput,
    bytes: u64,
    total: u64,
    speed: Option<u64>,
) {
    log::debug!(
        target: "rclone",
        "progress id={} bytes={} total={} speed={:?}",
        item.id,
        bytes,
        total,
        speed
    );
    events::emit_progress(
        app,
        ProgressEvent {
            item_id: item.id.clone(),
            path: item.path.clone(),
            bytes_sent: bytes,
            total_bytes: total,
            speed_bytes_per_sec: speed,
        },
    );
}

async fn emit_file_progress(
    app: &AppHandle,
    item: &QueueItemInput,
    file_path: &str,
    bytes: u64,
    total: u64,
    speed: u64,
) {
    let _ = app.emit(
        "upload:file_progress",
        FileProgressEvent {
            item_id: item.id.clone(),
            file_path: file_path.to_string(),
            bytes_sent: bytes,
            total_bytes: total,
            speed_bytes_per_sec: Some(speed),
        },
    );
}

async fn monitor_pause_state(
    app: AppHandle,
    control: UploadControlHandle,
    item: QueueItemInput,
    pid: u32,
    restart_generation: u64,
    stop_tx: watch::Sender<StopReason>,
    mut done_rx: watch::Receiver<bool>,
) {
    // `pid` is only needed for the Unix suspend/resume signals.
    let _ = pid;
    let mut pause_all_rx = control.pause_rx.clone();
    let mut paused_items_rx = control.paused_items_rx.clone();
    let mut service_rx = control.service_rx.clone();
    let mut restart_rx = control.restart_rx.clone();
    let mut service_open = true;
    let mut restart_open = true;
    let mut is_paused = false;

    loop {
        if *done_rx.borrow() {
            break;
        }

        if control.is_canceled() {
            log::debug!(target: "rclone", "upload.cancel id={}", item.id);
            let _ = stop_tx.send(StopReason::Cancel);
            break;
        }

        // The user asked for this upload to start again on another account.
        if control.restart_generation(&item.id) != restart_generation {
            log::info!(target: "rclone", "upload.switch_requested id={}", item.id);
            let _ = stop_tx.send(StopReason::Switch);
            break;
        }

        // The remote switch stops rclone outright on every platform instead of
        // suspending it: a lock can last hours, and a suspended upload's
        // connections would not survive that anyway. The worker runs it again
        // once the lock lifts, and rclone skips what already reached Drive.
        if control.is_service_locked() {
            log::info!(
                target: "rclone",
                "upload.service_lock stopping child id={}",
                item.id
            );
            emit_item_status(&app, &item, "paused", None, None);
            let _ = stop_tx.send(StopReason::PauseRestart);
            break;
        }

        let should_pause = *pause_all_rx.borrow() || paused_items_rx.borrow().contains(&item.id);
        if should_pause != is_paused {
            is_paused = should_pause;
            log::debug!(
                target: "rclone",
                "upload.pause id={} paused={}",
                item.id,
                is_paused
            );

            let status = if is_paused { "paused" } else { "uploading" };
            emit_item_status(&app, &item, status, None, None);

            #[cfg(unix)]
            {
                let _ = if is_paused {
                    suspend_process(pid)
                } else {
                    resume_process(pid)
                };
            }
            #[cfg(windows)]
            {
                // No portable process-suspend on Windows: stop rclone and let
                // the worker re-run it when the item resumes.
                if is_paused {
                    log::debug!(
                        target: "rclone",
                        "upload.pause stopping child on Windows id={}",
                        item.id
                    );
                    let _ = stop_tx.send(StopReason::PauseRestart);
                    break;
                }
            }
        }

        tokio::select! {
            _ = pause_all_rx.changed() => {}
            _ = paused_items_rx.changed() => {}
            changed = service_rx.changed(), if service_open => {
                // A closed channel would be ready forever and spin this loop.
                service_open = changed.is_ok();
            }
            changed = restart_rx.changed(), if restart_open => {
                restart_open = changed.is_ok();
            }
            _ = done_rx.changed() => {}
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
}

/// Build an rclone command with piped output, hiding the console window on
/// Windows so the app does not flash a terminal for every invocation.
///
/// The child is killed when its handle is dropped. Every short call runs under
/// `tokio::time::timeout`, which drops the handle when it fires: without this
/// a listing that timed out kept running, and each "Check again" added one.
pub(crate) fn build_rclone_command(rclone_path: &str, args: &[String]) -> Command {
    #[cfg(windows)]
    let command = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let mut std_command = std::process::Command::new(rclone_path);
        std_command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        let mut command = Command::from(std_command);
        command.kill_on_drop(true);
        command
    };
    #[cfg(not(windows))]
    let command = {
        let mut command = Command::new(rclone_path);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    };
    command
}

/// PIDs of the upload processes running now. Quitting the app used to leave
/// them running - uploading on unseen, or frozen mid-pause on macOS - and the
/// next launch then sent the same files again beside them.
fn tracked_pids() -> std::sync::MutexGuard<'static, HashSet<u32>> {
    static PIDS: std::sync::OnceLock<std::sync::Mutex<HashSet<u32>>> = std::sync::OnceLock::new();
    PIDS.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Keeps a PID in `tracked_pids` while the process it names runs.
struct TrackedProcess(u32);

impl TrackedProcess {
    fn new(pid: u32) -> Self {
        tracked_pids().insert(pid);
        Self(pid)
    }
}

impl Drop for TrackedProcess {
    fn drop(&mut self) {
        tracked_pids().remove(&self.0);
    }
}

/// Stops every upload process still running. Called as the app exits.
pub fn kill_running_uploads() {
    let pids: Vec<u32> = tracked_pids().drain().collect();
    for pid in pids {
        log::info!(target: "rclone", "app.exit killing rclone pid={pid}");
        kill_pid(pid);
    }
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    // A paused (stopped) process has to be resumed to act on the signal.
    let _ = resume_process(pid);
    let _ = signal_process(pid, libc::SIGKILL);
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: the handle is checked before use and closed after it.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

/// Runs rclone to completion. Newer callers use this instead of repeating the
/// spawn/timeout dance; each one still words its own failure message.
pub(crate) async fn run_rclone_to_completion(
    prefs: &RclonePreferences,
    args: &[String],
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let mut command = build_rclone_command(&prefs.rclone_path, args);
    tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| "rclone did not finish in time.".to_string())?
        .map_err(|e| format!("Failed to run rclone: {e}"))
}

/// The most useful part of a failed rclone run: what it logged as an error,
/// how it crashed, or the last thing it said before giving up.
pub(crate) fn describe_command_failure(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let error_lines: Vec<String> = stderr.lines().filter_map(extract_log_error).collect();
    let crash_lines: Vec<&str> = stderr.lines().filter_map(go_crash_line).take(3).collect();
    let detail = if !error_lines.is_empty() {
        error_lines.join("; ")
    } else if let Some(crash) = describe_crash(&crash_lines) {
        crash
    } else {
        stderr.lines().rev().take(2).collect::<Vec<_>>().join("; ")
    };
    detail.trim().to_string()
}

/// What the preflight panel reports about the service account folder.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceAccountSummary {
    pub valid: usize,
    /// File names that look like credentials but could not be parsed.
    pub invalid: Vec<String>,
}

/// Counts usable service account files without loading a job's worth of state,
/// so the preflight panel can say "4 of 5 usable" instead of just failing.
pub fn inspect_service_account_files(folder: &str) -> Result<ServiceAccountSummary, String> {
    let entries = std::fs::read_dir(folder)
        .map_err(|e| format!("Failed to read service account folder: {e}"))?;

    let mut summary = ServiceAccountSummary::default();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read folder entry: {e}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }

        match read_service_account_email(&path) {
            Ok(_) => summary.valid += 1,
            Err(_) => summary.invalid.push(
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.to_string_lossy().to_string()),
            ),
        }
    }

    Ok(summary)
}

/// Outcome of the write test.
pub enum WriteCheck {
    Writable,
    /// Writing worked, but the folder created to prove it is still there.
    WritableWithLeftover {
        folder: String,
    },
}

/// Creates and removes a folder in the destination.
///
/// Listing a folder only proves it can be read: a service account is regularly
/// given viewer access to a shared drive, which passes `verify_destination` and
/// then fails on the first file. This is the only check that answers the
/// question the upload actually asks.
pub async fn check_destination_writable(
    prefs: &RclonePreferences,
    service_account_folder: &str,
    destination_folder_id: &str,
) -> Result<WriteCheck, String> {
    let sa_files = load_service_account_files(service_account_folder)?;
    let sa = sa_files
        .first()
        .ok_or("No valid service account JSON files found in the selected folder.")?;

    // Unique per run so two windows checking at once cannot collide, and
    // obvious enough that a leftover folder is recognisable.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let probe = format!("gdrive-upload-write-test-{stamp}");

    let target = format!("{}:{}", prefs.remote_name, probe);
    let common = [
        "--drive-root-folder-id".to_string(),
        destination_folder_id.to_string(),
        "--drive-service-account-file".to_string(),
        sa.path.to_string_lossy().to_string(),
    ];

    let mut mkdir_args = vec!["mkdir".to_string(), target.clone()];
    mkdir_args.extend_from_slice(&common);
    let output = run_rclone_to_completion(prefs, &mkdir_args, Duration::from_secs(30)).await?;

    if !output.status.success() {
        let detail = describe_command_failure(&output);
        return Err(if detail.is_empty() {
            "The service accounts cannot create folders here.".to_string()
        } else {
            format!("The service accounts cannot create folders here: {detail}")
        });
    }

    let mut rmdir_args = vec!["rmdir".to_string(), target];
    rmdir_args.extend_from_slice(&common);
    let cleanup = run_rclone_to_completion(prefs, &rmdir_args, Duration::from_secs(30)).await;

    match cleanup {
        Ok(output) if output.status.success() => Ok(WriteCheck::Writable),
        // Writing worked, which is what was being tested. Report that rather
        // than failing the check, but name the folder left behind.
        Ok(_) | Err(_) => {
            log::warn!(target: "rclone", "preflight.cleanup_failed folder={probe}");
            Ok(WriteCheck::WritableWithLeftover { folder: probe })
        }
    }
}

/// Check that the destination folder is reachable with the configured remote
/// and service accounts, so a bad folder ID or an account without access fails
/// immediately instead of part-way through a large transfer.
pub async fn verify_destination(
    prefs: &RclonePreferences,
    service_account_folder: &str,
    destination_folder_id: &str,
) -> Result<(), String> {
    let sa_files = load_service_account_files(service_account_folder)?;
    let sa = sa_files
        .first()
        .ok_or("No valid service account JSON files found in the selected folder.")?;

    let args = vec![
        "lsjson".to_string(),
        format!("{}:", prefs.remote_name),
        "--drive-root-folder-id".to_string(),
        destination_folder_id.to_string(),
        "--max-depth".to_string(),
        "1".to_string(),
        "--use-json-log".to_string(),
        "--drive-service-account-file".to_string(),
        sa.path.to_string_lossy().to_string(),
    ];

    let mut command = build_rclone_command(&prefs.rclone_path, &args);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| "Timed out checking the destination folder.".to_string())?
        .map_err(|e| format!("Failed to run rclone: {e}"))?;

    if output.status.success() {
        return Ok(());
    }

    let detail = describe_command_failure(&output);
    Err(if detail.is_empty() {
        "Destination folder is not reachable with the configured service accounts.".to_string()
    } else {
        format!("Destination folder is not reachable: {detail}")
    })
}

/// One entry of `rclone lsjson` output. Drive fills in `ID`, which is what the
/// shareable links are built from.
#[derive(Debug, Deserialize)]
struct LsJsonEntry {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "IsDir")]
    is_dir: bool,
    #[serde(rename = "ID")]
    id: Option<String>,
    #[serde(rename = "Size")]
    size: Option<i64>,
    #[serde(rename = "ModTime")]
    mod_time: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFileLink {
    /// Path relative to the uploaded item, matching what the file rows show.
    pub file_path: String,
    pub file_id: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemLinks {
    /// Set for folder items once rclone has created the folder in Drive.
    pub folder_id: Option<String>,
    /// Set for a single file item, or for each file inside a folder.
    pub files: Vec<DriveFileLink>,
}

/// What a listing should cover. Drive charges a round trip per level, so each
/// caller asks for the narrowest listing that answers its question.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LsMode {
    /// Everything directly inside the folder.
    TopLevel,
    /// Subfolders of the folder, for the destination browser.
    TopLevelDirs,
    /// Every file underneath the folder, at any depth.
    RecursiveFiles,
}

async fn run_lsjson(
    prefs: &RclonePreferences,
    sa_path: &Path,
    root_folder_id: &str,
    mode: LsMode,
) -> Result<Vec<LsJsonEntry>, String> {
    let mut args = vec![
        "lsjson".to_string(),
        format!("{}:", prefs.remote_name),
        "--drive-root-folder-id".to_string(),
        root_folder_id.to_string(),
        "--drive-service-account-file".to_string(),
        sa_path.to_string_lossy().to_string(),
    ];
    match mode {
        LsMode::RecursiveFiles => {
            args.push("-R".to_string());
            args.push("--files-only".to_string());
        }
        LsMode::TopLevel | LsMode::TopLevelDirs => {
            args.push("--max-depth".to_string());
            args.push("1".to_string());
            if mode == LsMode::TopLevelDirs {
                args.push("--dirs-only".to_string());
            }
        }
    }

    let mut command = build_rclone_command(&prefs.rclone_path, &args);
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .map_err(|_| "Timed out listing Drive.".to_string())?
        .map_err(|e| format!("Failed to run rclone: {e}"))?;

    if !output.status.success() {
        let detail = describe_command_failure(&output);
        return Err(if detail.is_empty() {
            "Could not list the destination folder.".to_string()
        } else {
            format!("Could not list the destination folder: {detail}")
        });
    }

    serde_json::from_slice::<Vec<LsJsonEntry>>(&output.stdout)
        .map_err(|e| format!("Could not read the Drive listing: {e}"))
}

/// Looks up the Drive IDs for an uploaded item so the UI can offer share links.
///
/// rclone does not report the IDs it creates, so they have to be listed back
/// out of Drive. A folder is resolvable as soon as rclone has created it, which
/// is why folder links can be copied mid-upload; a single file only exists once
/// its upload finishes.
pub async fn resolve_item_links(
    prefs: &RclonePreferences,
    service_account_folder: &str,
    destination_folder_id: &str,
    path: &str,
    kind: &str,
) -> Result<ItemLinks, String> {
    let sa_files = load_service_account_files(service_account_folder)?;
    let sa = sa_files
        .first()
        .ok_or("No valid service account JSON files found in the selected folder.")?;

    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_string();

    let top = run_lsjson(prefs, &sa.path, destination_folder_id, LsMode::TopLevel).await?;
    let Some(entry) = top.into_iter().find(|entry| entry.name == name) else {
        return Ok(ItemLinks::default());
    };
    let Some(id) = entry.id else {
        return Ok(ItemLinks::default());
    };

    if kind != "folder" || !entry.is_dir {
        return Ok(ItemLinks {
            folder_id: None,
            files: vec![DriveFileLink {
                file_path: name,
                file_id: id,
            }],
        });
    }

    // Scope the recursive listing to the uploaded folder rather than walking the
    // whole destination, which may hold plenty of unrelated content.
    let files = run_lsjson(prefs, &sa.path, &id, LsMode::RecursiveFiles)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| !entry.is_dir)
        .filter_map(|entry| {
            entry.id.map(|file_id| DriveFileLink {
                file_path: entry.path,
                file_id,
            })
        })
        .collect();

    Ok(ItemLinks {
        folder_id: Some(id),
        files,
    })
}

/// A folder the destination browser can show: a shared drive, or a folder
/// inside one.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteFolder {
    /// Drive folder ID, usable directly as an upload destination.
    pub id: String,
    pub name: String,
}

/// One entry of `rclone backend drives remote:`.
#[derive(Debug, Deserialize)]
struct SharedDriveEntry {
    #[serde(rename = "id")]
    id: String,
    #[serde(rename = "name")]
    name: String,
}

/// Shared drives the service accounts can reach.
///
/// This is the root of the destination browser: a service account has its own
/// empty My Drive, so the only folders worth browsing are the shared drives it
/// has been granted access to.
pub async fn list_shared_drives(
    prefs: &RclonePreferences,
    service_account_folder: &str,
) -> Result<Vec<RemoteFolder>, String> {
    let sa_files = load_service_account_files(service_account_folder)?;
    let sa = sa_files
        .first()
        .ok_or("No valid service account JSON files found in the selected folder.")?;

    let args = vec![
        "backend".to_string(),
        "drives".to_string(),
        format!("{}:", prefs.remote_name),
        "--drive-service-account-file".to_string(),
        sa.path.to_string_lossy().to_string(),
    ];

    let mut command = build_rclone_command(&prefs.rclone_path, &args);
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .map_err(|_| "Timed out listing shared drives.".to_string())?
        .map_err(|e| format!("Failed to run rclone: {e}"))?;

    if !output.status.success() {
        let detail = describe_command_failure(&output);
        return Err(if detail.is_empty() {
            "Could not list shared drives.".to_string()
        } else {
            format!("Could not list shared drives: {detail}")
        });
    }

    let drives: Vec<SharedDriveEntry> = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Could not read the shared drive listing: {e}"))?;

    Ok(drives
        .into_iter()
        .map(|drive| RemoteFolder {
            id: drive.id,
            name: drive.name,
        })
        .collect())
}

/// One row of the browser's contents pane.
///
/// Files are carried alongside folders so the pane can show what is actually in
/// a folder. Only folders are selectable as a destination; the files are there
/// to confirm you are in the right place.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEntry {
    pub id: String,
    pub name: String,
    pub is_dir: bool,
    /// Bytes. None for a folder - Drive does not report a folder's size without
    /// walking everything inside it, which is far too expensive here.
    pub size: Option<u64>,
    /// RFC 3339, straight from rclone.
    pub modified_at: Option<String>,
}

/// Everything inside one Drive folder: folders first, then files, each group
/// by name.
///
/// Kept separate from `list_remote_folders` on purpose. The tree only ever
/// needs folders, and asking Drive for a full listing there would make
/// expanding a folder full of files needlessly slow.
pub async fn list_remote_entries(
    prefs: &RclonePreferences,
    service_account_folder: &str,
    folder_id: &str,
) -> Result<Vec<RemoteEntry>, String> {
    let sa_files = load_service_account_files(service_account_folder)?;
    let sa = sa_files
        .first()
        .ok_or("No valid service account JSON files found in the selected folder.")?;

    let mut entries: Vec<RemoteEntry> = run_lsjson(prefs, &sa.path, folder_id, LsMode::TopLevel)
        .await?
        .into_iter()
        .filter_map(|entry| {
            let id = entry.id?;
            Some(RemoteEntry {
                id,
                name: entry.name,
                is_dir: entry.is_dir,
                size: if entry.is_dir {
                    None
                } else {
                    entry.size.and_then(|size| u64::try_from(size).ok())
                },
                modified_at: entry.mod_time,
            })
        })
        .collect();

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

/// Subfolders of a Drive folder, so the browser can descend one level at a
/// time instead of walking a whole drive up front.
pub async fn list_remote_folders(
    prefs: &RclonePreferences,
    service_account_folder: &str,
    folder_id: &str,
) -> Result<Vec<RemoteFolder>, String> {
    let sa_files = load_service_account_files(service_account_folder)?;
    let sa = sa_files
        .first()
        .ok_or("No valid service account JSON files found in the selected folder.")?;

    let mut folders: Vec<RemoteFolder> =
        run_lsjson(prefs, &sa.path, folder_id, LsMode::TopLevelDirs)
            .await?
            .into_iter()
            .filter(|entry| entry.is_dir)
            .filter_map(|entry| {
                entry.id.map(|id| RemoteFolder {
                    id,
                    name: entry.name,
                })
            })
            .collect();

    // Drive returns folders in an order of its own; the picker reads better
    // alphabetically, the way a file browser lists them.
    folders.sort_by_key(|folder| folder.name.to_lowercase());
    Ok(folders)
}

/// One entry of `rclone backend query`, which returns raw Drive file objects.
#[derive(Debug, Deserialize)]
struct DriveQueryEntry {
    id: Option<String>,
    name: Option<String>,
    #[serde(rename = "mimeType")]
    mime_type: Option<String>,
}

const DRIVE_FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// Keeps the search term inside its quoted literal. Drive's query language
/// escapes with backslashes, so a folder called `Bob's` would otherwise close
/// the string early and produce a syntax error rather than a result.
fn escape_drive_query_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Most matches anyone scrolls through. A two-letter search can match thousands
/// of folders; the UI says when it hit this ceiling.
pub const MAX_SEARCH_RESULTS: usize = 200;

/// Finds folders anywhere in one shared drive whose name matches `query`.
///
/// Drive does the searching, so a drive with thousands of folders answers about
/// as fast as an empty one - walking the tree with recursive listings would
/// take a call per folder. `--drive-team-drive` is what scopes the search to
/// the drive: rclone only asks the API for `corpora=drive` when that option is
/// set, and without it the search does not reach shared drives at all.
///
/// Note that Drive's `contains` matches from the start of a word rather than
/// anywhere in the name, so "Ato" finds "Atomic" but "tomic" does not. That is
/// the API's behaviour, not a filter applied here.
/// Name of a single Drive folder, given only its ID.
///
/// Browsing already knows the name, but a pasted link carries nothing but an
/// ID. `lsjson --stat` against the folder as its own root returns the entry for
/// that folder, which is the cheapest way to put a human label on it.
///
/// Failure is not an error worth surfacing: the sidebar simply keeps showing
/// the ID, so this returns None rather than propagating.
pub async fn resolve_folder_name(
    _prefs: &RclonePreferences,
    service_account_folder: &str,
    folder_id: &str,
) -> Option<String> {
    // `lsjson --stat` of a folder used as its own root comes back with an
    // empty name, so this always gave up and the sidebar showed the bare ID.
    let sa_files = load_service_account_files(service_account_folder).ok()?;
    let sa = sa_files.first()?;
    match drive_api::get_item(&sa.path, folder_id, None).await {
        Ok(item) => Some(item.name).filter(|name| !name.trim().is_empty()),
        Err(err) => {
            log::debug!(
                target: "rclone",
                "destination.name_unresolved id={folder_id} detail={err}"
            );
            None
        }
    }
}

/// What a pasted Drive link points at, for a copy into the destination.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveSource {
    pub id: String,
    pub name: String,
    pub is_folder: bool,
    pub size: Option<u64>,
    pub resource_key: Option<String>,
}

/// Looks a Drive link up as the first service account, which must be able to
/// read it (shared with the accounts, or "anyone with the link").
pub async fn resolve_drive_source(
    service_account_folder: &str,
    link: &str,
) -> Result<DriveSource, String> {
    let (id, _, resource_key) = drive_api::parse_link(link)
        .ok_or_else(|| "That is not a Google Drive link or ID.".to_string())?;
    let sa_files = load_service_account_files(service_account_folder)?;
    let sa = sa_files
        .first()
        .ok_or("No valid service account JSON files found in the selected folder.")?;
    let item = drive_api::get_item(&sa.path, &id, resource_key.as_deref()).await?;
    Ok(DriveSource {
        id: item.id,
        name: item.name,
        is_folder: item.is_folder,
        size: item.size,
        resource_key,
    })
}

/// One service account's day, for the accounts window.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsage {
    pub file: String,
    pub email: Option<String>,
    /// The Cloud project, whose request quota all its accounts share.
    pub project: String,
    /// From the backup folder.
    pub backup: bool,
    /// Bytes this app uploaded or copied on the account over the last day.
    pub used_bytes: u64,
    pub limit_bytes: u64,
    /// Unix seconds until which the account is set aside.
    pub limited_until: Option<u64>,
    /// What it is set aside for, while it is.
    pub hold: Option<account_limits::Hold>,
    /// Refusals since its last good upload.
    pub strikes: u32,
    /// What Google said when it last refused the account.
    pub reason: Option<String>,
    /// How the app knows why it is set aside.
    pub evidence: Option<String>,
    /// The latest test upload, this run.
    pub check: Option<account_check::CheckResult>,
    /// Unix seconds at which its oldest counted upload leaves the day.
    pub eases_at: Option<u64>,
}

/// Every account, main and backup, and what is known about the destination.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountsReport {
    pub accounts: Vec<AccountUsage>,
    pub destination_problem: Option<account_check::DestinationProblem>,
    /// Whether uploads are drawing on the backup folder right now.
    pub using_backup: bool,
    pub has_backup_folder: bool,
}

/// The daily usage and state of every account, main folder first.
pub fn account_usage_report(
    app: &AppHandle,
    service_account_folder: &str,
    backup_service_account_folder: Option<&str>,
) -> Result<AccountsReport, String> {
    account_usage::load(app);
    account_limits::load(app);
    let pool = load_account_pool(service_account_folder, backup_service_account_folder)?;
    let using_backup = pool.iter().any(|account| account.backup) && uses_backup(&pool);
    let mut accounts: Vec<AccountUsage> = pool
        .into_iter()
        .map(|account| {
            let mark = account_limits::mark_of(&account.path);
            AccountUsage {
                file: account
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default(),
                project: account_check::project_of(account.email.as_deref()),
                email: account.email.clone(),
                backup: account.backup,
                used_bytes: account_usage::used(&account.path),
                limit_bytes: account_usage::DAILY_LIMIT_BYTES,
                limited_until: mark.as_ref().map(|mark| mark.until),
                hold: mark.as_ref().map(|mark| mark.hold),
                strikes: mark.as_ref().map_or(0, |mark| mark.strikes),
                reason: mark
                    .as_ref()
                    .map(|mark| mark.reason.clone())
                    .filter(|reason| !reason.is_empty()),
                evidence: mark
                    .map(|mark| mark.evidence)
                    .filter(|evidence| !evidence.is_empty()),
                check: account_check::result_of(&account.path),
                eases_at: account_usage::eases_at(&account.path),
            }
        })
        .collect();
    accounts.sort_by(|a, b| (a.backup, &a.file).cmp(&(b.backup, &b.file)));
    Ok(AccountsReport {
        accounts,
        destination_problem: account_check::destination_problem(),
        using_backup,
        has_backup_folder: backup_service_account_folder
            .is_some_and(|folder| !folder.trim().is_empty()),
    })
}

/// Tests every account, main and backup, with a tiny upload into
/// `folder_id`, and holds or frees each by the result. See
/// `account_check::check_all`.
pub async fn check_accounts(
    app: &AppHandle,
    service_account_folder: &str,
    backup_service_account_folder: Option<&str>,
    folder_id: &str,
) -> Result<usize, String> {
    account_usage::load(app);
    account_limits::load(app);
    let pool = load_account_pool(service_account_folder, backup_service_account_folder)?;
    if pool.is_empty() {
        return Err(
            "No valid service account JSON files found in the selected folder.".to_string(),
        );
    }
    Ok(account_check::check_all(app, check_accounts_of(&pool), folder_id).await)
}

pub async fn search_remote_folders(
    prefs: &RclonePreferences,
    service_account_folder: &str,
    drive_id: &str,
    query: &str,
) -> Result<Vec<RemoteFolder>, String> {
    let needle = query.trim();
    if needle.is_empty() {
        return Ok(Vec::new());
    }

    let sa_files = load_service_account_files(service_account_folder)?;
    let sa = sa_files
        .first()
        .ok_or("No valid service account JSON files found in the selected folder.")?;

    let drive_query = format!(
        "name contains '{}' and mimeType = '{DRIVE_FOLDER_MIME}' and trashed = false",
        escape_drive_query_value(needle)
    );

    let args = vec![
        "backend".to_string(),
        "query".to_string(),
        format!("{}:", prefs.remote_name),
        drive_query,
        "--drive-service-account-file".to_string(),
        sa.path.to_string_lossy().to_string(),
        "--drive-team-drive".to_string(),
        drive_id.to_string(),
    ];

    let output = run_rclone_to_completion(prefs, &args, Duration::from_secs(60)).await?;

    if !output.status.success() {
        let detail = describe_command_failure(&output);
        return Err(if detail.is_empty() {
            "Could not search this drive.".to_string()
        } else {
            format!("Could not search this drive: {detail}")
        });
    }

    let entries: Vec<DriveQueryEntry> = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Could not read the search results: {e}"))?;

    let mut folders: Vec<RemoteFolder> = entries
        .into_iter()
        .filter(|entry| entry.mime_type.as_deref() == Some(DRIVE_FOLDER_MIME))
        .filter_map(|entry| {
            let id = entry.id?;
            let name = entry.name?;
            Some(RemoteFolder { id, name })
        })
        .collect();

    folders.sort_by_key(|folder| folder.name.to_lowercase());
    folders.truncate(MAX_SEARCH_RESULTS);
    Ok(folders)
}

/// The `--exclude` flags for the configured patterns.
fn exclude_args(prefs: &RclonePreferences) -> Vec<String> {
    prefs
        .exclude_patterns
        .iter()
        .map(|pattern| pattern.trim())
        .filter(|pattern| !pattern.is_empty())
        .flat_map(|pattern| ["--exclude".to_string(), pattern.to_string()])
        .collect()
}

/// The name a folder item's own folder gets inside the destination: the local
/// folder's, or the Drive folder's for a copy from a link.
///
/// A Drive name may contain `/`, which on the command line would make nested
/// folders ("AC/DC" -> "AC" > "DC"); it is written the way rclone itself
/// writes a slash inside a Drive name, as a full-width solidus.
fn item_folder_name(item: &QueueItemInput) -> String {
    if let Some(name) = item.name.as_deref().filter(|name| !name.trim().is_empty()) {
        return name.replace('/', "\u{FF0F}");
    }
    Path::new(&item.path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("folder")
        .to_string()
}

/// Whether the item lands in a folder of its own inside the destination: a
/// local folder, or a Drive folder copied from a link.
fn makes_own_folder(item: &QueueItemInput) -> bool {
    item.kind == "folder" || (item.kind == "drive" && item.source_is_folder != Some(false))
}

/// The Drive ID a "drive" item copies from; its path is `drive:<ID>`.
fn drive_source_id(item: &QueueItemInput) -> &str {
    item.path.strip_prefix("drive:").unwrap_or(&item.path)
}

/// `remote,root_folder_id=ID[,resource_key=KEY]:` - the source of a copy from
/// a Drive link, as a connection string. Its parameters win over the
/// `--drive-root-folder-id` flag the destination is given.
fn drive_source_remote(prefs: &RclonePreferences, item: &QueueItemInput) -> String {
    let mut remote = format!(
        "{},root_folder_id={}",
        prefs.remote_name,
        drive_source_id(item)
    );
    if let Some(key) = item
        .resource_key
        .as_deref()
        .filter(|key| {
            key.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .filter(|key| !key.is_empty())
    {
        remote.push_str(&format!(",resource_key={key}"));
    }
    remote.push(':');
    remote
}

/// The command for a copy from a Drive link. Drive copies it server-side, so
/// nothing passes through this machine. A folder is copied into the item's
/// own folder (`root_id`); a single file into the destination by ID.
fn build_drive_copy_args(
    prefs: &RclonePreferences,
    item: &QueueItemInput,
    root_id: &str,
    sa_path: &Path,
) -> Vec<String> {
    let sa = sa_path.to_string_lossy().to_string();
    let mut args = if item.source_is_folder == Some(false) {
        vec![
            "backend".to_string(),
            "copyid".to_string(),
            format!("{}:", prefs.remote_name),
            drive_source_id(item).to_string(),
            format!("{},root_folder_id={root_id}:", prefs.remote_name),
        ]
    } else {
        vec![
            "copy".to_string(),
            drive_source_remote(prefs, item),
            format!("{}:", prefs.remote_name),
            "--drive-root-folder-id".to_string(),
            root_id.to_string(),
            "--server-side-across-configs".to_string(),
            "--transfers".to_string(),
            prefs.transfers.to_string(),
            "--checkers".to_string(),
            prefs.checkers.to_string(),
            "--stats".to_string(),
            "1s".to_string(),
            "--stats-log-level".to_string(),
            "INFO".to_string(),
        ]
    };
    args.extend([
        "--log-level".to_string(),
        "INFO".to_string(),
        "--use-json-log".to_string(),
        "--drive-service-account-file".to_string(),
        sa,
        "--retries".to_string(),
        prefs.retries.to_string(),
    ]);
    if item.source_is_folder != Some(false) {
        args.extend(exclude_args(prefs));
    }
    args.extend(extra_args(prefs));
    args
}

/// The upload command. It copies into the root of the remote, and the root is
/// `root_id` - the folder `item_root_folder` settled on - so rclone never has
/// to find the item's folder by name, and cannot create a second one.
fn build_rclone_args(
    prefs: &RclonePreferences,
    item: &QueueItemInput,
    root_id: &str,
    sa_path: &Path,
    files_from: Option<&Path>,
) -> Vec<String> {
    if item.kind == "drive" {
        return build_drive_copy_args(prefs, item, root_id, sa_path);
    }
    let mut args = vec![
        "copy".to_string(),
        item.path.clone(),
        format!("{}:", prefs.remote_name),
        "--drive-root-folder-id".to_string(),
        root_id.to_string(),
        // Kept deliberately close to rclone's own defaults.
        //
        // A previous round of "tuning" added --drive-upload-cutoff, an
        // aggressive pacer (--drive-pacer-min-sleep 10ms / --drive-pacer-burst
        // 200) and --fast-list on the theory that each would raise throughput.
        // In practice the build without any of them uploaded faster, so they
        // are gone. Drive rate-limits per account; pushing the pacer harder
        // invites 403 rateLimitExceeded and the backoff that follows, which
        // costs more than the extra calls gain.
        "--drive-chunk-size".to_string(),
        format!("{}M", prefs.drive_chunk_size_mib),
        "--transfers".to_string(),
        prefs.transfers.to_string(),
        "--checkers".to_string(),
        prefs.checkers.to_string(),
        "--stats".to_string(),
        "1s".to_string(),
        "--stats-log-level".to_string(),
        "INFO".to_string(),
        "--log-level".to_string(),
        "INFO".to_string(),
        "--use-json-log".to_string(),
        "--drive-service-account-file".to_string(),
        sa_path.to_string_lossy().to_string(),
        "--retries".to_string(),
        prefs.retries.to_string(),
        // No --drive-stop-on-upload-limit: it makes rclone give up on the
        // first "User rate limit exceeded.", which Google also sends for a
        // passing burst of rate limiting. rclone retries those with backoff;
        // an account still refused after its retries is set aside by
        // `account_limits`.
    ];

    let bandwidth_limit = prefs.bandwidth_limit.trim();
    if !bandwidth_limit.is_empty() {
        args.push("--bwlimit".to_string());
        args.push(bandwidth_limit.to_string());
    }

    // rclone rejects `--exclude` next to `--files-from-raw`, so a fan-out
    // group's list arrives with the patterns already applied (see
    // `files_surviving_excludes`) and only a single process passes them.
    match files_from {
        Some(files_from) => {
            args.push("--files-from-raw".to_string());
            args.push(files_from.to_string_lossy().to_string());
        }
        None => args.extend(exclude_args(prefs)),
    }

    // Last, so they can override anything above.
    args.extend(extra_args(prefs));

    args
}

/// The user's extra flags as arguments: one line per flag, split on
/// whitespace so a flag and its value become separate arguments.
fn extra_args(prefs: &RclonePreferences) -> Vec<String> {
    prefs
        .extra_args
        .iter()
        .flat_map(|line| line.split_whitespace())
        .map(str::to_string)
        .collect()
}

fn load_service_account_files(folder: &str) -> Result<Vec<ServiceAccountFile>, String> {
    let entries = std::fs::read_dir(folder)
        .map_err(|e| format!("Failed to read service account folder: {e}"))?;

    let mut accounts = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read folder entry: {e}"))?;
        let path = entry.path();
        let metadata = std::fs::metadata(&path)
            .map_err(|e| format!("Failed to read metadata for {path:?}: {e}"))?;
        if !metadata.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }

        let email = match read_service_account_email(&path) {
            Ok(email) => email,
            Err(_) => continue,
        };
        accounts.push(ServiceAccountFile {
            path,
            email,
            backup: false,
            last_used: 0,
            slow_marks: 0,
        });
    }

    // The pool is rebuilt for every job, and `select_service_account` takes
    // the first of the least-used accounts. Left in directory order, the
    // first file did every job's first item - every single-file upload -
    // until Google throttled that one account while the other sixty sat
    // idle. Start each job somewhere else, so the wear spreads.
    rotate_randomly(&mut accounts);
    Ok(accounts)
}

/// The main folder's accounts, then the backup folder's. A backup account that
/// is also in the main folder - the same address, copied over - is left out:
/// it shares that account's daily limit, so it could not stand in for it.
/// A backup folder that cannot be read is logged and skipped, so it never
/// stops the main accounts from uploading.
fn load_account_pool(
    main_folder: &str,
    backup_folder: Option<&str>,
) -> Result<Vec<ServiceAccountFile>, String> {
    let mut accounts = load_service_account_files(main_folder)?;
    let Some(backup_folder) = backup_folder
        .map(str::trim)
        .filter(|folder| !folder.is_empty())
    else {
        return Ok(accounts);
    };
    let backups = match load_service_account_files(backup_folder) {
        Ok(backups) => backups,
        Err(err) => {
            log::warn!(target: "rclone", "sa.backup_folder_unreadable err={err}");
            return Ok(accounts);
        }
    };
    let known: HashSet<String> = accounts
        .iter()
        .filter_map(|account| account.email.clone())
        .collect();
    let paths: HashSet<PathBuf> = accounts
        .iter()
        .map(|account| account.path.clone())
        .collect();
    for mut account in backups {
        let duplicate = paths.contains(&account.path)
            || account
                .email
                .as_ref()
                .is_some_and(|email| known.contains(email));
        if duplicate {
            continue;
        }
        account.backup = true;
        accounts.push(account);
    }
    Ok(accounts)
}

/// The accounts a test may use, as `account_check` wants them.
fn check_accounts_of(pool: &[ServiceAccountFile]) -> Vec<account_check::Account> {
    pool.iter()
        .map(|account| account_check::Account {
            path: account.path.clone(),
            email: account.email.clone(),
        })
        .collect()
}

/// Whether an upload could start on `account` now.
fn can_take_upload(account: &ServiceAccountFile) -> bool {
    !account_limits::is_limited(&account.path)
}

/// Whether uploads draw on the backup folder right now: only while no account
/// of the main folder can take one.
fn uses_backup(pool: &[ServiceAccountFile]) -> bool {
    !pool
        .iter()
        .any(|account| !account.backup && can_take_upload(account))
}

/// Rotates the pool by a random offset, so successive jobs start on
/// different accounts without any state to keep. `RandomState` is seeded by
/// the OS and differs per instance, which is all the randomness this needs;
/// the clock is no good for it, since it ticks in whole microseconds.
fn rotate_randomly<T>(pool: &mut [T]) {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    if pool.len() < 2 {
        return;
    }
    let random = RandomState::new().build_hasher().finish();
    pool.rotate_left((random % pool.len() as u64) as usize);
}

fn read_service_account_email(path: &Path) -> Result<Option<String>, String> {
    #[derive(serde::Deserialize)]
    struct ServiceAccountJson {
        client_email: Option<String>,
    }

    let contents = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read service account JSON: {e}"))?;
    let parsed: ServiceAccountJson = serde_json::from_str(&contents)
        .map_err(|e| format!("Invalid service account JSON: {e}"))?;

    Ok(parsed.client_email)
}

/// What an account is picked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Purpose {
    /// Uploading about `needed` bytes, which needs daily allowance left.
    Upload { needed: u64 },
    /// Listing or creating a folder, which any account can do.
    Metadata,
}

async fn select_service_account(
    pool: &Arc<Mutex<Vec<ServiceAccountFile>>>,
    tick: &Arc<AtomicU64>,
    purpose: Purpose,
) -> Result<(PathBuf, Option<String>), String> {
    let mut guard = pool.lock().await;
    if guard.is_empty() {
        return Err("No service account JSON files available.".to_string());
    }

    // Least recently used, except that an account which has crawled comes
    // after every account that has not (see `mark_slow`), and an account at
    // its daily upload limit is not used for uploads at all. An upload goes
    // to an account with room for all of it today when there is one, and
    // otherwise to the one with the most room: started on an account about to
    // run dry, a big file was cut off near the end and sent again elsewhere.
    let best_idx = match purpose {
        Purpose::Metadata => guard
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| (entry.backup, entry.slow_marks, entry.last_used))
            .map(|(idx, _)| idx),
        Purpose::Upload { needed } => {
            // The backup folder only once no main account can take it.
            let backup = uses_backup(&guard);
            let open: Vec<(usize, u64)> = guard
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.backup == backup && can_take_upload(entry))
                .map(|(idx, entry)| (idx, account_usage::headroom(&entry.path)))
                .collect();
            if backup && !open.is_empty() {
                log::info!(target: "rclone", "sa.using_backup_folder open={}", open.len());
            }
            let fits = open
                .iter()
                .filter(|(_, headroom)| *headroom >= needed)
                .min_by_key(|(idx, _)| (guard[*idx].slow_marks, guard[*idx].last_used))
                .map(|(idx, _)| *idx);
            fits.or_else(|| {
                open.iter()
                    .max_by_key(|(idx, headroom)| {
                        (*headroom, std::cmp::Reverse(guard[*idx].last_used))
                    })
                    .map(|(idx, _)| *idx)
            })
        }
    }
    .ok_or_else(|| ALL_LIMITED.to_string())?;

    let next = tick.fetch_add(1, Ordering::Relaxed) + 1;
    guard[best_idx].last_used = next;

    let entry = &guard[best_idx];
    Ok((entry.path.clone(), entry.email.clone()))
}

/// Notes that a process on this account was restarted for crawling, so
/// `select_service_account` reaches for it only once every account with fewer
/// such marks has been tried.
async fn mark_slow(pool: &Arc<Mutex<Vec<ServiceAccountFile>>>, sa_path: &Path) {
    let mut guard = pool.lock().await;
    if let Some(entry) = guard.iter_mut().find(|entry| entry.path == sa_path) {
        entry.slow_marks += 1;
        log::info!(
            target: "rclone",
            "sa.marked_slow sa={} marks={}",
            entry.path.to_string_lossy(),
            entry.slow_marks
        );
    }
}

fn progress_regex() -> Regex {
    Regex::new(r"([0-9.]+)\s*([A-Za-z]+)\s*/\s*([0-9.]+)\s*([A-Za-z]+)").expect("progress regex")
}

fn parse_progress_line(regex: &Regex, line: &str) -> Option<(u64, u64)> {
    let caps = regex.captures(line)?;
    let sent = parse_size(&caps[1], &caps[2])?;
    let total = parse_size(&caps[3], &caps[4])?;
    Some((sent, total))
}

/// Current speed rclone reports for one `transferring` entry. `speedAvg` is
/// the exponentially weighted moving average ("current" speed); `speed` is the
/// whole-transfer average and only used as a fallback.
fn transfer_entry_speed(entry: &Value) -> u64 {
    entry
        .get("speedAvg")
        .and_then(|v| v.as_f64())
        .or_else(|| entry.get("speed").and_then(|v| v.as_f64()))
        .map(|v| v.max(0.0).round() as u64)
        .unwrap_or(0)
}

fn parse_json_progress(line: &str, path: &str, kind: &str) -> Option<(u64, u64, Option<u64>)> {
    if !line.trim_start().starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    let stats = value.get("stats")?;

    // The item's current speed is the sum of the per-file moving averages on
    // this same stats line, so the parent row always matches its children.
    let transferring = stats.get("transferring").and_then(|v| v.as_array());
    let speed = Some(
        transferring
            .map(|entries| entries.iter().map(transfer_entry_speed).sum())
            .unwrap_or(0),
    );

    // For a single-file item the matching `transferring` entry is more precise
    // than the aggregate (which can include retried bytes). Folders must use
    // the aggregate: picking a lone transferring entry used to overwrite the
    // whole folder's progress with one file's bytes whenever only one file was
    // left mid-flight, which corrupted the parent progress bar and speed.
    if kind == "file" {
        let file_name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(path);

        if let Some(transferring) = transferring {
            for entry in transferring {
                let name = entry
                    .get("name")
                    .and_then(|v| v.as_str())
                    .or_else(|| entry.get("path").and_then(|v| v.as_str()))
                    .or_else(|| entry.get("object").and_then(|v| v.as_str()));
                if let Some(name) = name {
                    if name == file_name || name.ends_with(file_name) {
                        let bytes = entry.get("bytes").and_then(|v| v.as_u64())?;
                        let total = entry.get("size").and_then(|v| v.as_u64())?;
                        return Some((bytes, total, speed));
                    }
                }
            }

            if transferring.len() == 1 {
                let entry = &transferring[0];
                let bytes = entry.get("bytes").and_then(|v| v.as_u64())?;
                let total = entry.get("size").and_then(|v| v.as_u64())?;
                return Some((bytes, total, speed));
            }
        }
    }

    let bytes = stats.get("bytes").and_then(|v| v.as_u64())?;
    // A server-side copy (a Drive link copied into the destination) moves no
    // bytes through this machine; rclone counts it apart.
    let copied = stats
        .get("serverSideCopyBytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total = stats.get("totalBytes").and_then(|v| v.as_u64())?;
    Some((bytes.max(copied), total, speed))
}

/// The bytes a stats line says the whole process has moved, uploaded or
/// copied server-side: what counts against the account's daily allowance.
fn stats_bytes(line: &str) -> Option<u64> {
    if !line.trim_start().starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    let stats = value.get("stats")?;
    let bytes = stats.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
    let copied = stats
        .get("serverSideCopyBytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    Some(bytes.max(copied))
}

/// The `transferring` entries of a stats line as (name, bytes, size, speed).
/// Some and empty for a stats line with nothing in flight, None for any other
/// line, so a caller can tell "nothing moving" from "not a stats line".
fn parse_json_file_progress(line: &str) -> Option<Vec<(String, u64, u64, u64)>> {
    if !line.trim_start().starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    let stats = value.get("stats")?;
    let mut entries = Vec::new();
    let Some(transferring) = stats.get("transferring").and_then(|v| v.as_array()) else {
        return Some(entries);
    };
    for entry in transferring {
        let name = entry
            .get("name")
            .and_then(|v| v.as_str())
            .or_else(|| entry.get("path").and_then(|v| v.as_str()))
            .or_else(|| entry.get("object").and_then(|v| v.as_str()));
        let bytes = entry.get("bytes").and_then(|v| v.as_u64());
        let total = entry.get("size").and_then(|v| v.as_u64());
        if let (Some(name), Some(bytes), Some(total)) = (name, bytes, total) {
            entries.push((name.to_string(), bytes, total, transfer_entry_speed(entry)));
        }
    }
    Some(entries)
}

fn collect_file_list(item: &QueueItemInput) -> Option<Vec<FileListEntry>> {
    let path = PathBuf::from(&item.path);
    let mut files = Vec::new();

    if item.kind == "file" {
        if let Ok(metadata) = std::fs::metadata(&path) {
            files.push(FileListEntry {
                file_path: path.to_string_lossy().to_string(),
                total_bytes: metadata.len(),
            });
        }
        return Some(files);
    }

    if item.kind != "folder" {
        return None;
    }

    for entry in WalkDir::new(&path).into_iter().filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let file_path = entry.path().to_path_buf();
        if let Ok(metadata) = std::fs::metadata(&file_path) {
            files.push(FileListEntry {
                file_path: file_path.to_string_lossy().to_string(),
                total_bytes: metadata.len(),
            });
        }
    }

    if files.is_empty() {
        None
    } else {
        Some(files)
    }
}

fn parse_size(value: &str, unit: &str) -> Option<u64> {
    let number: f64 = value.parse().ok()?;
    let unit = unit.to_ascii_lowercase();
    let multiplier = match unit.as_str() {
        "b" => 1.0,
        "kb" => 1_000.0,
        "mb" => 1_000_000.0,
        "gb" => 1_000_000_000.0,
        "tb" => 1_000_000_000_000.0,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((number * multiplier).round() as u64)
}

#[cfg(unix)]
fn signal_process(pid: u32, signal: i32) -> Result<(), String> {
    let result = unsafe { libc::kill(pid as i32, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err("Failed to signal rclone process".to_string())
    }
}

#[cfg(unix)]
fn suspend_process(pid: u32) -> Result<(), String> {
    signal_process(pid, libc::SIGSTOP)
}

#[cfg(unix)]
fn resume_process(pid: u32) -> Result<(), String> {
    signal_process(pid, libc::SIGCONT)
}

async fn read_rclone_stream<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    tx: mpsc::Sender<String>,
) {
    let mut buf = [0_u8; 4096];
    let mut pending = Vec::new();

    loop {
        let read = match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        pending.extend_from_slice(&buf[..read]);

        let mut start = 0;
        for i in 0..pending.len() {
            let b = pending[i];
            if b == b'\n' || b == b'\r' {
                if i > start {
                    let line = String::from_utf8_lossy(&pending[start..i])
                        .trim()
                        .to_string();
                    if !line.is_empty() {
                        let _ = tx.send(line).await;
                    }
                }
                start = i + 1;
            }
        }

        if start > 0 {
            pending.drain(0..start);
        }
    }

    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending).trim().to_string();
        if !line.is_empty() {
            let _ = tx.send(line).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_quotes_in_a_search_term() {
        // A folder called "Bob's" would otherwise close the quoted literal and
        // turn the search into a Drive query syntax error.
        assert_eq!(escape_drive_query_value("Bob's"), r"Bob\'s");
        assert_eq!(escape_drive_query_value(r"back\slash"), r"back\\slash");
        assert_eq!(escape_drive_query_value("plain"), "plain");
    }

    const STATS_LINE: &str = r#"{"level":"info","msg":"","stats":{"bytes":3000,"totalBytes":10000,"transferring":[{"name":"a.mkv","bytes":1000,"size":4000,"speed":50.0,"speedAvg":100.4},{"name":"b.mkv","bytes":2000,"size":6000,"speed":75.0,"speedAvg":200.0}]}}"#;

    #[test]
    fn folder_progress_uses_the_aggregate_and_sums_file_speeds() {
        let (bytes, total, speed) =
            parse_json_progress(STATS_LINE, "/movies/Flyboys (2006)", "folder").unwrap();
        assert_eq!((bytes, total), (3000, 10000));
        assert_eq!(speed, Some(300));
    }

    #[test]
    fn folder_progress_ignores_a_lone_transferring_entry() {
        // With one file left mid-flight the folder's progress used to be
        // overwritten with that file's bytes, corrupting the parent row.
        let line = r#"{"stats":{"bytes":9000,"totalBytes":10000,"transferring":[{"name":"a.mkv","bytes":1000,"size":4000,"speedAvg":100.0}]}}"#;
        let (bytes, total, speed) =
            parse_json_progress(line, "/movies/Flyboys (2006)", "folder").unwrap();
        assert_eq!((bytes, total), (9000, 10000));
        assert_eq!(speed, Some(100));
    }

    #[test]
    fn file_progress_matches_its_transferring_entry() {
        let (bytes, total, speed) =
            parse_json_progress(STATS_LINE, "/movies/a.mkv", "file").unwrap();
        assert_eq!((bytes, total), (1000, 4000));
        assert_eq!(speed, Some(300));
    }

    #[test]
    fn per_file_progress_includes_the_moving_average_speed() {
        let entries = parse_json_file_progress(STATS_LINE).unwrap();
        assert_eq!(
            entries,
            vec![
                ("a.mkv".to_string(), 1000, 4000, 100),
                ("b.mkv".to_string(), 2000, 6000, 200),
            ]
        );
    }

    #[test]
    fn progress_without_transferring_reports_zero_speed() {
        // Finalize/checking phase: nothing is moving, so the truthful current
        // speed is zero rather than a stale value.
        let line = r#"{"stats":{"bytes":10000,"totalBytes":10000}}"#;
        let (_, _, speed) = parse_json_progress(line, "/movies/x", "folder").unwrap();
        assert_eq!(speed, Some(0));
    }

    #[test]
    fn partition_files_splits_into_relative_forward_slash_paths() {
        let files = vec![
            FileListEntry {
                file_path: "/root/a.mkv".to_string(),
                total_bytes: 100,
            },
            FileListEntry {
                file_path: "/root/b.mkv".to_string(),
                total_bytes: 200,
            },
            FileListEntry {
                file_path: "/root/sub/c.mkv".to_string(),
                total_bytes: 300,
            },
        ];
        // Units largest-first (sub=300, b=200, a=100), each to the group with
        // the least work so far.
        let groups = partition_files(Path::new("/root"), &files, 2).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0], vec!["sub/c.mkv".to_string()]);
        assert_eq!(groups[1], vec!["b.mkv".to_string(), "a.mkv".to_string()]);
    }

    #[test]
    fn partition_files_never_splits_a_subfolder() {
        // Two processes creating the same new subfolder at once each create
        // their own in Drive, so a subfolder is one unit however big it is.
        let files = vec![
            FileListEntry {
                file_path: "/root/Subs/a.srt".to_string(),
                total_bytes: 400,
            },
            FileListEntry {
                file_path: "/root/Subs/deep/b.srt".to_string(),
                total_bytes: 400,
            },
            FileListEntry {
                file_path: "/root/c.mkv".to_string(),
                total_bytes: 300,
            },
            FileListEntry {
                file_path: "/root/d.mkv".to_string(),
                total_bytes: 100,
            },
        ];
        let groups = partition_files(Path::new("/root"), &files, 3).unwrap();
        assert_eq!(
            groups,
            vec![
                vec!["Subs/a.srt".to_string(), "Subs/deep/b.srt".to_string()],
                vec!["c.mkv".to_string()],
                vec!["d.mkv".to_string()],
            ]
        );

        // Everything inside one subfolder is one unit, so there is nothing to
        // fan out: one group, which the planner turns into a single process.
        let nested: Vec<FileListEntry> = files[..2].to_vec();
        let groups = partition_files(Path::new("/root"), &nested, 3).unwrap();
        assert_eq!(groups.len(), 1);
    }

    #[test]
    fn a_restarted_group_keeps_its_original_total() {
        // Before the restart: 800 of 1000 sent, of which one 300-byte file
        // was complete and a 700-byte file was 500 in. The new process counts
        // only the 700-byte file, from zero.
        let frozen = (800, 1000, None);
        // First stats line: nothing listed yet. Repeat the last reading rather
        // than claim the whole difference as sent.
        assert_eq!(carried_reading(1000, frozen, 0, 0), (800, 1000));
        // Listed: the 300 already at Drive count as sent, the rest from zero.
        assert_eq!(carried_reading(1000, frozen, 0, 700), (300, 1000));
        assert_eq!(carried_reading(1000, frozen, 650, 700), (950, 1000));
        // rclone found more than the original list: trust it.
        assert_eq!(carried_reading(1000, frozen, 10, 1200), (10, 1200));
    }

    /// A stats line as rclone v1.75.1 really prints it (`--use-json-log
    /// --stats 1s`), so the field names the watchdog relies on are the real
    /// ones rather than a guess.
    const REAL_STATS_LINE: &str = r#"{"time":"2026-09-17T22:14:15.255203+05:45","level":"info","msg":"","stats":{"bytes":262144,"checks":0,"deletedDirs":0,"deletes":0,"elapsedTime":1.00163725,"errors":0,"eta":2,"fatalError":false,"listed":4,"renames":0,"retryError":false,"serverSideCopies":0,"serverSideCopyBytes":0,"serverSideMoveBytes":0,"serverSideMoves":0,"speed":262139.69671473873,"totalBytes":800000,"totalChecks":0,"totalTransfers":2,"transferTime":1.001194417,"transferring":[{"bytes":131072,"dstFs":"dst2/Nimrods (2025)","eta":1,"group":"global_stats","name":"Nimrods.2025.1080p.mkv","percentage":43,"size":300000,"speed":130941.74020437861,"speedAvg":131070.15964388844,"srcFs":"src/Nimrods (2025)"},{"bytes":131072,"dstFs":"dst2/Nimrods (2025)","eta":2,"group":"global_stats","name":"Nimrods.2025.2160p.mkv","percentage":26,"size":500000,"speed":130941.40781292172,"speedAvg":131070.03945434986,"srcFs":"src/Nimrods (2025)"}],"transfers":0},"source":"accounting/stats.go:549"}"#;

    #[test]
    fn real_stats_lines_feed_the_speed_watch() {
        use crate::upload::speed_watch::{SpeedWatch, Transfer, CRAWL_WINDOW};
        use std::time::Instant;

        let entries = parse_json_file_progress(REAL_STATS_LINE).expect("a stats line");
        assert_eq!(entries.len(), 2);
        let transfers: Vec<Transfer<'_>> = entries
            .iter()
            .map(|(name, bytes, size, _)| Transfer {
                name,
                bytes: *bytes,
                size: *size,
            })
            .collect();
        assert_eq!(transfers[0].name, "Nimrods.2025.1080p.mkv");
        assert_eq!((transfers[0].bytes, transfers[0].size), (131072, 300000));
        assert_eq!((transfers[1].bytes, transfers[1].size), (131072, 500000));

        // Two readings of a real line with no yardstick yet: a first window
        // never triggers a restart.
        let watch = SpeedWatch::new();
        let stream = watch.open_stream();
        let now = Instant::now();
        assert!(!watch.observe(stream, &transfers, now));
        assert!(!watch.observe(stream, &transfers, now + CRAWL_WINDOW));
    }

    #[test]
    fn a_stats_line_with_nothing_in_flight_is_still_a_stats_line() {
        let line = r#"{"stats":{"bytes":10000,"totalBytes":10000}}"#;
        assert_eq!(parse_json_file_progress(line), Some(Vec::new()));
        assert_eq!(
            parse_json_file_progress(r#"{"level":"info","msg":"x"}"#),
            None
        );
    }

    #[test]
    fn partition_files_caps_the_number_of_groups() {
        let files = vec![
            FileListEntry {
                file_path: "/root/a.mkv".to_string(),
                total_bytes: 1,
            },
            FileListEntry {
                file_path: "/root/b.mkv".to_string(),
                total_bytes: 1,
            },
        ];
        let groups = partition_files(Path::new("/root"), &files, 10).unwrap();
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn partition_files_rejects_a_file_outside_the_root() {
        let files = vec![FileListEntry {
            file_path: "/elsewhere/a.mkv".to_string(),
            total_bytes: 1,
        }];
        assert!(partition_files(Path::new("/root"), &files, 2).is_err());
    }

    #[test]
    fn partition_files_refuses_a_name_with_a_line_break() {
        // One path per line: a break inside a name would become two paths that
        // match nothing, so the folder has to go through a single process.
        let files = vec![
            FileListEntry {
                file_path: "/root/a.mkv".to_string(),
                total_bytes: 1,
            },
            FileListEntry {
                file_path: "/root/odd\nname.mkv".to_string(),
                total_bytes: 1,
            },
        ];
        assert!(partition_files(Path::new("/root"), &files, 2).is_err());
    }

    #[test]
    fn files_from_writes_one_path_per_line() {
        // rclone splits `--files-from-raw` on newlines. A NUL-separated list
        // used to be read as one path that matched nothing, and rclone then
        // reported a successful copy of zero files.
        let path = write_files_from(&["a.mkv".to_string(), "sub/b.mkv".to_string()]).unwrap();
        let contents = std::fs::read(&path).unwrap();
        assert_eq!(contents, b"a.mkv\nsub/b.mkv\n");
        std::fs::remove_file(&path).unwrap();
    }

    fn test_prefs(exclude_patterns: &[&str]) -> RclonePreferences {
        RclonePreferences {
            rclone_path: "rclone".to_string(),
            remote_name: "gdrive".to_string(),
            drive_chunk_size_mib: 128,
            transfers: 4,
            checkers: 8,
            retries: 3,
            bandwidth_limit: String::new(),
            exclude_patterns: exclude_patterns.iter().map(|p| p.to_string()).collect(),
            extra_args: Vec::new(),
            restart_slow_below_bytes_per_sec: 0.0,
            auto_resume_after_limit: true,
            verify_uploads: true,
        }
    }

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn the_race_keeps_the_lane_with_the_most_bytes_after_the_trial() {
        let start = Instant::now();
        let race = AccountRace::new(3, start);
        // Before the call only the first lane is shown, whatever it does.
        assert!(race.may_report(0));
        assert!(!race.may_report(2));
        for sec in 1..RACE_TRIAL.as_secs() {
            let t = start + Duration::from_secs(sec);
            race.report(0, sec * 3 * MIB, t);
            race.report(1, sec * 2 * MIB, t);
            race.report(2, sec * 30 * MIB, t);
            // Lane 2 leads by 10x from the start, but only after the early
            // call point is that decisive.
            if sec < RACE_EARLY_CALL.as_secs() {
                assert_eq!(race.winner(), None, "no call before {sec}s");
            }
        }
        assert_eq!(race.winner(), Some(2));
        assert!(race.lost(0) && race.lost(1) && !race.lost(2));
        assert!(race.may_report(2) && !race.may_report(0));
        assert!(race.take_announcement(2));
        assert!(!race.take_announcement(2), "announced once");
        assert!(!race.take_announcement(0));
    }

    #[test]
    fn a_close_race_is_only_called_at_the_end_of_the_trial() {
        let start = Instant::now();
        let race = AccountRace::new(2, start);
        for sec in 1..=RACE_TRIAL.as_secs() {
            let t = start + Duration::from_secs(sec);
            race.report(0, sec * 30 * MIB, t);
            race.report(1, sec * 20 * MIB, t);
            if sec < RACE_TRIAL.as_secs() {
                assert_eq!(race.winner(), None, "no decisive lead at {sec}s");
            }
        }
        assert_eq!(race.winner(), Some(0));
    }

    #[test]
    fn a_lane_that_finishes_wins_at_once() {
        let start = Instant::now();
        let race = AccountRace::new(2, start);
        race.report(0, 10 * MIB, start + Duration::from_secs(1));
        race.report(1, 40 * MIB, start + Duration::from_secs(1));
        race.finished(0);
        assert_eq!(race.winner(), Some(0));
        assert!(race.lost(1));
        // A later reading cannot reopen the race.
        race.report(1, 400 * MIB, start + Duration::from_secs(30));
        assert_eq!(race.winner(), Some(0));
    }

    #[test]
    fn the_pool_does_not_always_start_at_the_first_account() {
        // Over many rotations every account should come first at least once;
        // the old code started at index 0 every single job.
        let mut firsts = std::collections::HashSet::new();
        for _ in 0..200 {
            let mut pool: Vec<u8> = (0..10).collect();
            rotate_randomly(&mut pool);
            assert_eq!(pool.len(), 10, "rotation keeps every account");
            firsts.insert(pool[0]);
        }
        assert!(
            firsts.len() >= 5,
            "expected several different starting accounts, got {firsts:?}"
        );
        let mut single = vec![1_u8];
        rotate_randomly(&mut single);
        assert_eq!(single, vec![1]);
    }

    #[test]
    fn extra_flags_come_last_and_split_flag_from_value() {
        let mut prefs = test_prefs(&[]);
        prefs.extra_args = vec![
            "--bind 0.0.0.0".to_string(),
            "  --drive-disable-http2=false ".to_string(),
        ];
        let args = build_rclone_args(
            &prefs,
            &test_item(),
            "ROOT",
            Path::new("/sa/one.json"),
            None,
        );
        let tail: Vec<&str> = args.iter().rev().take(3).map(String::as_str).collect();
        assert_eq!(
            tail,
            vec!["--drive-disable-http2=false", "0.0.0.0", "--bind"],
            "flag and value are separate arguments, appended after everything else"
        );
    }

    fn test_item() -> QueueItemInput {
        QueueItemInput {
            id: "item".to_string(),
            path: "/movies/Flyboys (2006)".to_string(),
            kind: "folder".to_string(),
            destination_folder_id: "FOLDER".to_string(),
            ..QueueItemInput::default()
        }
    }

    #[test]
    fn single_process_args_carry_the_exclude_patterns() {
        let args = build_rclone_args(
            &test_prefs(&[".DS_Store", " ", "**/node_modules/**"]),
            &test_item(),
            "ROOT",
            Path::new("/sa/one.json"),
            None,
        );
        let excludes: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0] == "--exclude")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(excludes, vec![".DS_Store", "**/node_modules/**"]);
        assert!(!args.iter().any(|arg| arg == "--files-from-raw"));
    }

    #[test]
    fn fanout_args_carry_the_file_list_and_no_excludes() {
        // rclone refuses the two together, so a fan-out group's list is
        // pre-filtered and the patterns must not be passed again.
        let args = build_rclone_args(
            &test_prefs(&[".DS_Store"]),
            &test_item(),
            "ROOT",
            Path::new("/sa/one.json"),
            Some(Path::new("/tmp/list.txt")),
        );
        let position = args
            .iter()
            .position(|arg| arg == "--files-from-raw")
            .expect("file list flag present");
        assert_eq!(args[position + 1], "/tmp/list.txt");
        assert!(!args.iter().any(|arg| arg == "--exclude"));
    }

    #[test]
    fn every_process_copies_into_the_resolved_folder_by_id() {
        // The item's folder is never named on the command line, so no process
        // can look it up, miss it and create a second one.
        let args = build_rclone_args(
            &test_prefs(&[]),
            &test_item(),
            "ITEM_FOLDER_ID",
            Path::new("/sa/one.json"),
            None,
        );
        assert_eq!(args[..3], ["copy", "/movies/Flyboys (2006)", "gdrive:"]);
        let root = args
            .iter()
            .position(|arg| arg == "--drive-root-folder-id")
            .expect("root folder flag present");
        assert_eq!(args[root + 1], "ITEM_FOLDER_ID");
        assert_eq!(
            args.iter().filter(|arg| arg.contains("Flyboys")).count(),
            1,
            "only the local source path names the folder"
        );
    }

    #[test]
    fn only_one_big_file_directly_in_the_folder_is_raced() {
        let big = RACE_MIN_BYTES;
        let paths = |list: &[&str]| list.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert!(raceable(&paths(&["movie.mkv"]), big));
        assert!(
            !raceable(&paths(&["movie.mkv"]), big - 1),
            "too small to race"
        );
        assert!(
            !raceable(&paths(&["movie.mkv", "movie.srt"]), big),
            "every lane would finish the small file"
        );
        assert!(
            !raceable(&paths(&["Extras/movie.mkv"]), big),
            "every lane would create the subfolder"
        );
        assert!(!raceable(&[], big), "an unknown file list is not raced");
    }

    fn failed_with(stderr: &str) -> std::process::Output {
        std::process::Output {
            status: Default::default(),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_crash_is_described_by_its_headline_not_its_trace() {
        let out_of_memory = failed_with(concat!(
            "{\"level\":\"info\",\"msg\":\"Starting\"}\n",
            "runtime: VirtualAlloc of 8192 bytes failed with errno=1455\n",
            "fatal error: out of memory\n",
            "\n",
            "runtime stack:\n",
            "runtime.throw({0x1b8d0a2?, 0xc000080000?})\n",
            "\truntime/panic.go:1101 +0x4d\n",
            "\n",
            "goroutine 60 [select]:\n",
            "crypto/tls.(*Conn).handshakeContext.func2()\n",
            "\tcrypto/tls/conn.go:1553 +0x8e\n",
            "created by crypto/tls.(*Conn).handshakeContext in goroutine 59\n",
            "\tcrypto/tls/conn.go:1550 +0x265\n",
        ));
        assert_eq!(
            describe_command_failure(&out_of_memory),
            "rclone crashed - runtime: VirtualAlloc of 8192 bytes failed with errno=1455; fatal error: out of memory"
        );

        let nil_pointer = failed_with(concat!(
            "panic: runtime error: invalid memory address or nil pointer dereference\n",
            "[signal 0xc0000005 code=0x0 addr=0x0 pc=0x7ff6]\n",
            "\n",
            "goroutine 59 [running]:\n",
            "github.com/rclone/rclone/backend/drive.(*Fs).Mkdir(0x0)\n",
            "\tgithub.com/rclone/rclone/backend/drive/drive.go:1 +0x1\n",
        ));
        assert_eq!(
            describe_command_failure(&nil_pointer),
            "rclone crashed - panic: runtime error: invalid memory address or nil pointer dereference; [signal 0xc0000005 code=0x0 addr=0x0 pc=0x7ff6]"
        );
    }

    #[test]
    fn a_logged_error_wins_and_plain_output_falls_back_to_its_last_lines() {
        let logged = failed_with(concat!(
            "{\"level\":\"error\",\"msg\":\"googleapi: Error 403: forbidden\"}\n",
            "fatal error: out of memory\n",
        ));
        assert_eq!(
            describe_command_failure(&logged),
            "googleapi: Error 403: forbidden"
        );

        let plain = failed_with("one\ntwo\nthree\n");
        assert_eq!(describe_command_failure(&plain), "three; two");
    }

    #[tokio::test(start_paused = true)]
    async fn a_crash_is_run_again_until_the_reruns_run_out() {
        let item = test_item();
        let mut reruns = 0;
        for _ in 0..MAX_CRASH_RERUNS {
            assert!(rerun_after_crash(&item, "rclone crashed", &mut reruns).await);
        }
        assert!(!rerun_after_crash(&item, "rclone crashed", &mut reruns).await);
        assert_eq!(reruns, MAX_CRASH_RERUNS);
    }

    #[test]
    fn the_daily_upload_limit_is_told_apart_from_other_403s() {
        // As rclone logs it, with and without --drive-stop-on-upload-limit.
        assert!(is_daily_limit_error(
            "movie.mkv: Failed to copy: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded"
        ));
        assert!(is_daily_limit_error(
            "Google drive root '': Received upload limit error: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded"
        ));
        // The per-100-seconds request limit is transient; rclone retries it.
        assert!(!is_daily_limit_error(
            "googleapi: Error 403: User Rate Limit Exceeded. Rate of requests for user exceed configured project quota., userRateLimitExceeded"
        ));
        // Storage is not about the account: switching would not help.
        assert!(!is_daily_limit_error(
            "Received upload limit error: googleapi: Error 403: Service Accounts do not have storage quota., storageQuotaExceeded"
        ));
        assert!(!is_daily_limit_error(
            "googleapi: Error 404: File not found"
        ));
    }

    #[test]
    fn a_withdrawn_lane_cannot_win_the_race() {
        let start = Instant::now();
        let race = AccountRace::new(2, start);
        race.report(0, 900 * MIB, start + Duration::from_secs(5));
        race.report(1, 100 * MIB, start + Duration::from_secs(5));
        // Lane 0 hit the daily limit and stopped.
        race.withdraw(0);
        race.report(1, 200 * MIB, start + RACE_TRIAL);
        assert_eq!(race.winner(), Some(1));
        assert!(race.lost(0));
    }

    #[test]
    fn a_storage_error_says_where_the_upload_has_to_go() {
        let status = std::process::ExitStatus::default();
        let message = describe_failure(
            &status,
            &["googleapi: Error 403: Service Accounts do not have storage quota., storageQuotaExceeded".to_string()],
            &[],
            &[],
        );
        assert!(message.contains("not inside a shared drive"), "{message}");
    }

    #[test]
    fn rclone_retries_a_rate_limit_burst_instead_of_giving_up() {
        // --drive-stop-on-upload-limit gave up on the first "User rate limit
        // exceeded.", which a passing burst also sends: every account of the
        // project was set aside within a minute.
        let args = build_rclone_args(
            &test_prefs(&[]),
            &test_item(),
            "ROOT",
            Path::new("/sa/one.json"),
            None,
        );
        assert!(!args.iter().any(|arg| arg == "--drive-stop-on-upload-limit"));
    }

    fn check_output(code: i32, stdout: &str, stderr: &str) -> std::process::Output {
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        };
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        };
        std::process::Output {
            status,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn reads_what_rclone_check_found() {
        // As rclone 1.76 prints it with --combined -.
        assert_eq!(
            interpret_check(&check_output(0, "= a.mkv\n= sub/b.srt\n", "")),
            Check::Matched
        );
        let Check::Differs(summary) = interpret_check(&check_output(
            1,
            "= ok.mkv\n* a.mkv\n+ sub/b.srt\n+ c.nfo\n",
            "ERROR : a.mkv: sizes differ\n",
        )) else {
            panic!("differences not reported");
        };
        assert!(
            summary.contains("1 different in Drive (a.mkv)"),
            "{summary}"
        );
        assert!(
            summary.contains("2 missing from Drive (sub/b.srt, c.nfo)"),
            "{summary}"
        );
        assert!(matches!(
            interpret_check(&check_output(
                0,
                "= a\n",
                "NOTICE: 3 hashes could not be checked\n"
            )),
            Check::NotChecked(_)
        ));
        assert!(matches!(
            interpret_check(&check_output(2, "", "CRITICAL: directory not found\n")),
            Check::NotChecked(_)
        ));
    }

    #[test]
    fn a_drive_link_is_copied_server_side() {
        let prefs = test_prefs(&[".DS_Store"]);
        let folder = QueueItemInput {
            id: "drive:1AbCdEfGhIjK".to_string(),
            path: "drive:1AbCdEfGhIjK".to_string(),
            kind: "drive".to_string(),
            destination_folder_id: "DEST".to_string(),
            name: Some("Season 1".to_string()),
            source_is_folder: Some(true),
            resource_key: Some("0-key_1".to_string()),
        };
        let args = build_rclone_args(&prefs, &folder, "ITEM_ROOT", Path::new("/sa.json"), None);
        assert_eq!(
            args[..3],
            [
                "copy",
                "gdrive,root_folder_id=1AbCdEfGhIjK,resource_key=0-key_1:",
                "gdrive:"
            ]
        );
        assert!(args.iter().any(|a| a == "--server-side-across-configs"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--drive-root-folder-id" && w[1] == "ITEM_ROOT"));
        assert!(!args.iter().any(|a| a == "--drive-stop-on-upload-limit"));
        assert!(makes_own_folder(&folder));
        assert_eq!(item_folder_name(&folder), "Season 1");
        let slashed = QueueItemInput {
            name: Some("AC/DC".to_string()),
            ..folder.clone()
        };
        assert_eq!(item_folder_name(&slashed), "AC\u{FF0F}DC");

        let file = QueueItemInput {
            source_is_folder: Some(false),
            ..folder
        };
        let args = build_rclone_args(&prefs, &file, "DEST", Path::new("/sa.json"), None);
        assert_eq!(
            args[..5],
            [
                "backend",
                "copyid",
                "gdrive:",
                "1AbCdEfGhIjK",
                "gdrive,root_folder_id=DEST:"
            ]
        );
        assert!(!makes_own_folder(&file));
        assert!(!args.iter().any(|a| a == "--exclude"));
    }

    #[test]
    fn server_side_copies_count_as_moved_bytes() {
        let line = r#"{"stats":{"bytes":0,"serverSideCopyBytes":5000,"totalBytes":9000}}"#;
        assert_eq!(stats_bytes(line), Some(5000));
        assert_eq!(
            parse_json_progress(line, "drive:x", "drive"),
            Some((5000, 9000, Some(0)))
        );
        assert_eq!(stats_bytes(r#"{"level":"info","msg":"x"}"#), None);
    }

    #[test]
    fn says_how_long_until_an_account_frees_up() {
        assert_eq!(human_duration(0), "under a minute");
        assert_eq!(human_duration(30), "1 min");
        assert_eq!(human_duration(3600), "1 h");
        assert_eq!(human_duration(3 * 3600 + 11 * 60 + 5), "3 h 12 min");
    }

    #[tokio::test]
    async fn an_upload_goes_to_an_account_with_room_for_it() {
        const GB: u64 = 1000 * 1000 * 1000;
        let account = |name: &str, last_used| ServiceAccountFile {
            path: std::env::temp_dir().join(format!("gdx-headroom-test-{name}.json")),
            email: None,
            backup: false,
            last_used,
            slow_marks: 0,
        };
        // `nearly_full` is the least recently used, but has 5 GB left today.
        let nearly_full = account("nearly-full", 1);
        let roomy = account("roomy", 2);
        let half = account("half", 3);
        account_usage::record(
            &nearly_full.path,
            account_usage::PLANNING_LIMIT_BYTES - 5 * GB,
        );
        account_usage::record(&half.path, account_usage::PLANNING_LIMIT_BYTES / 2);
        let pool = Arc::new(Mutex::new(vec![
            nearly_full.clone(),
            roomy.clone(),
            half.clone(),
        ]));
        let tick = Arc::new(AtomicU64::new(10));

        let (picked, _) = select_service_account(&pool, &tick, Purpose::Upload { needed: 50 * GB })
            .await
            .unwrap();
        assert_eq!(picked, roomy.path, "skips the account that would run dry");

        // A small upload fits anywhere, so the usual order applies again.
        let (picked, _) = select_service_account(&pool, &tick, Purpose::Upload { needed: GB })
            .await
            .unwrap();
        assert_eq!(picked, nearly_full.path);

        // Nothing has room for 2 TB: the account with the most room takes it.
        let (picked, _) =
            select_service_account(&pool, &tick, Purpose::Upload { needed: 2000 * GB })
                .await
                .unwrap();
        assert_eq!(picked, roomy.path);
    }

    #[tokio::test]
    async fn the_backup_folder_is_used_only_once_every_main_account_is_held() {
        let account = |name: &str, backup: bool, last_used| ServiceAccountFile {
            path: std::env::temp_dir().join(format!("gdx-backup-test-{name}.json")),
            email: Some(format!("{name}@project.iam.gserviceaccount.com")),
            backup,
            last_used,
            slow_marks: 0,
        };
        // The backup account is the least recently used, and still waits.
        let main_a = account("main-a", false, 5);
        let main_b = account("main-b", false, 6);
        let spare = account("spare", true, 1);
        let pool = Arc::new(Mutex::new(vec![
            main_a.clone(),
            main_b.clone(),
            spare.clone(),
        ]));
        let tick = Arc::new(AtomicU64::new(10));
        let upload = Purpose::Upload { needed: 1 };

        let (picked, _) = select_service_account(&pool, &tick, upload).await.unwrap();
        assert_eq!(picked, main_a.path);
        account_limits::hold_for_test(&main_a.path);
        let (picked, _) = select_service_account(&pool, &tick, upload).await.unwrap();
        assert_eq!(picked, main_b.path, "a main account is still free");
        account_limits::hold_for_test(&main_b.path);
        let (picked, _) = select_service_account(&pool, &tick, upload).await.unwrap();
        assert_eq!(picked, spare.path, "every main account is held");
        assert!(uses_backup(&pool.lock().await));

        account_limits::hold_for_test(&spare.path);
        let none = select_service_account(&pool, &tick, upload).await;
        assert_eq!(none.unwrap_err(), ALL_LIMITED);
    }

    #[test]
    fn a_backup_copy_of_a_main_account_is_left_out() {
        let dir = std::env::temp_dir().join(format!("gdx-pool-test-{}", std::process::id()));
        let (main, backup) = (dir.join("main"), dir.join("backup"));
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        let key = |email: &str| format!(r#"{{"client_email":"{email}"}}"#);
        std::fs::write(main.join("a.json"), key("a@p.iam.gserviceaccount.com")).unwrap();
        std::fs::write(
            backup.join("a-copy.json"),
            key("a@p.iam.gserviceaccount.com"),
        )
        .unwrap();
        std::fs::write(backup.join("b.json"), key("b@q.iam.gserviceaccount.com")).unwrap();

        let pool =
            load_account_pool(main.to_str().unwrap(), Some(backup.to_str().unwrap())).unwrap();
        let summary: Vec<(String, bool)> = pool
            .iter()
            .map(|account| (account.email.clone().unwrap(), account.backup))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("a@p.iam.gserviceaccount.com".to_string(), false),
                ("b@q.iam.gserviceaccount.com".to_string(), true),
            ]
        );
        // A backup folder that is gone does not stop the main accounts.
        let pool = load_account_pool(main.to_str().unwrap(), Some("/no/such/folder")).unwrap();
        assert_eq!(pool.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_item_is_idle_only_while_none_of_its_processes_runs() {
        let running = RunningProcesses::default();
        assert!(running.idle("a"));
        let first = running.start("a");
        let second = running.start("a");
        drop(first);
        assert!(!running.idle("a"), "one process is still uploading");
        assert!(running.idle("b"));
        drop(second);
        assert!(running.idle("a"));
    }
}
