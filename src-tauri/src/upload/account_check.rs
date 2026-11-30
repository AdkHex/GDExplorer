//! Telling apart why Google refused a service account.
//!
//! An upload can be refused for reasons that belong to one account and for
//! reasons every account shares, and switching accounts only helps with the
//! first kind:
//!
//! | Refusal                                   | Whose                     |
//! |-------------------------------------------|---------------------------|
//! | 750 GB uploaded in the last 24 hours      | the one account           |
//! | the Cloud project's per-minute quota      | every account in project  |
//! | the destination is out of storage         | the shared drive's owner  |
//! | the shared drive holds its item maximum   | the shared drive          |
//! | the account cannot write to the folder    | the one account           |
//! | Google will not sign the account in       | the one account           |
//!
//! The first two arrive with the very same words, `403 User rate limit
//! exceeded.`, so the words are not enough. What does tell them apart is a
//! test: upload a tiny file as the refused account, and as another account of
//! the same project. Refused while the other gets through - or while nothing
//! else of ours is uploading on the project - is the account's own day.
//! Refused on both while uploads are running is the project's quota, which
//! refills within a minute.

use crate::upload::account_limits::{self, Hold};
use crate::upload::{account_usage, drive_api};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

/// What a refusal says, read from Google's error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// `403 User rate limit exceeded.`: the account's daily limit or the
    /// project's per-minute quota. Only a test tells which.
    LimitOrQuota,
    /// Google asked to slow down: `429`, `rateLimitExceeded`, or the
    /// capitalised "User Rate Limit Exceeded. Rate of requests…".
    RateLimited,
    /// The destination's owner is out of storage, or the destination is not
    /// in a shared drive (service accounts have no storage of their own).
    StorageFull,
    /// The shared drive, or a folder in it, holds as many items as allowed.
    DriveItemLimit,
    /// The account cannot see or write into the destination.
    NoAccess,
    /// Google would not sign the account in.
    KeyRejected,
}

/// Reads what kind of refusal `text` is - an rclone error line or a test
/// upload's `Error 403: message, reason`. `None` when it is none of these.
pub fn classify(text: &str) -> Option<Cause> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("storagequotaexceeded") || lower.contains("storage quota") {
        return Some(Cause::StorageFull);
    }
    if lower.contains("teamdrivefilelimitexceeded")
        || lower.contains("file limit for this shared drive")
        || lower.contains("numchildreninnonrootlimitexceeded")
    {
        return Some(Cause::DriveItemLimit);
    }
    // Case matters: the per-user request rate is worded "User Rate Limit
    // Exceeded. Rate of requests…", and rclone retries that one itself.
    if text.contains("User rate limit exceeded") || text.contains("Received upload limit error") {
        return Some(Cause::LimitOrQuota);
    }
    if lower.contains("ratelimitexceeded")
        || lower.contains("rate limit exceeded")
        || text.contains("Error 429")
        || lower.contains("too many requests")
        || lower.contains("quota exceeded for quota metric")
    {
        return Some(Cause::RateLimited);
    }
    if lower.contains("invalid_grant")
        || lower.contains("unauthorized_client")
        || lower.contains("invalid_client")
    {
        return Some(Cause::KeyRejected);
    }
    if lower.contains("insufficientfilepermissions")
        || lower.contains("teamdrivemembershiprequired")
        || lower.contains("sufficient permissions")
        || text.contains("Error 404")
    {
        return Some(Cause::NoAccess);
    }
    None
}

/// How one test upload went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Uploaded,
    /// Google refused it: the cause, and what Google said.
    Refused(Cause, String),
    /// The test could not run - no network, an unreadable key file.
    Failed(String),
}

impl Outcome {
    fn from_result(result: Result<(), String>) -> Self {
        match result {
            Ok(()) => Outcome::Uploaded,
            Err(message) => match classify(&message) {
                Some(cause) => Outcome::Refused(cause, message),
                None => Outcome::Failed(message),
            },
        }
    }

    fn is_limit_or_quota(&self) -> bool {
        matches!(self, Outcome::Refused(Cause::LimitOrQuota, _))
    }

    fn detail(&self) -> &str {
        match self {
            Outcome::Uploaded => "",
            Outcome::Refused(_, message) | Outcome::Failed(message) => message,
        }
    }
}

/// What a test says about an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    CanUpload,
    /// Its own 750 GB for the day are used up.
    DailyLimit,
    /// The project's request quota ran out; the account is fine.
    ProjectQuota,
    /// Google asked to slow down; tested again shortly.
    RateLimited,
    /// The destination is out of storage - not the account's doing.
    StorageFull,
    /// The shared drive is full of items - not the account's doing.
    DriveItemLimit,
    NoAccess,
    KeyRejected,
    /// The test could not tell (it failed to run, or the project was busy).
    Undecided,
}

/// Turns a test of the refused account (`suspect`) and of another account of
/// the same project (`control`) into a verdict. `quiet` says nothing of ours
/// has uploaded on the project for a minute, so its per-minute quota is
/// full again and cannot be what refuses the test.
pub fn decide(suspect: &Outcome, control: Option<&Outcome>, quiet: bool) -> Verdict {
    match suspect {
        Outcome::Uploaded => Verdict::CanUpload,
        Outcome::Refused(Cause::LimitOrQuota, _) => match control {
            Some(Outcome::Uploaded) => Verdict::DailyLimit,
            _ if quiet => Verdict::DailyLimit,
            Some(Outcome::Refused(Cause::LimitOrQuota | Cause::RateLimited, _)) => {
                Verdict::ProjectQuota
            }
            _ => Verdict::Undecided,
        },
        Outcome::Refused(Cause::RateLimited, _) => Verdict::RateLimited,
        Outcome::Refused(Cause::StorageFull, _) => Verdict::StorageFull,
        Outcome::Refused(Cause::DriveItemLimit, _) => Verdict::DriveItemLimit,
        Outcome::Refused(Cause::NoAccess, _) => Verdict::NoAccess,
        Outcome::Refused(Cause::KeyRejected, _) => Verdict::KeyRejected,
        Outcome::Failed(_) => Verdict::Undecided,
    }
}

/// The latest test of one account, for the accounts window.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    pub verdict: Verdict,
    /// What Google said, when it refused.
    pub detail: String,
    /// How the app reached the verdict, in a sentence.
    pub evidence: String,
    /// Unix seconds.
    pub checked_at: u64,
}

/// A problem with the destination itself, which no account can get around.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DestinationProblem {
    pub verdict: Verdict,
    pub detail: String,
    pub folder_id: String,
    pub checked_at: u64,
}

/// An account a test may use, as the pool knows it.
#[derive(Debug, Clone)]
pub struct Account {
    pub path: PathBuf,
    pub email: Option<String>,
}

/// After a refusal, the account is tested this long later, then again after
/// each further wait while the test cannot tell. The first wait lets the
/// project's per-minute quota refill.
const CONFIRM_WAITS: [Duration; 3] = [
    Duration::from_secs(70),
    Duration::from_secs(3 * 60),
    Duration::from_secs(6 * 60),
];

/// A project counts as quiet once nothing of ours has uploaded on it for this
/// long: a full quota minute.
const QUIET_FOR: Duration = Duration::from_secs(65);

/// How long the accounts of a project wait when its request quota ran out.
const PROJECT_PAUSE: Duration = Duration::from_secs(3 * 60);

/// How long an account that cannot write to the destination is left out.
const NO_ACCESS_HOLD: Duration = Duration::from_secs(60 * 60);

/// Tests run side by side in "Check accounts". Each costs three small
/// requests, far below any quota.
const CHECK_PARALLEL: usize = 6;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn results() -> std::sync::MutexGuard<'static, HashMap<PathBuf, CheckResult>> {
    static RESULTS: std::sync::OnceLock<Mutex<HashMap<PathBuf, CheckResult>>> =
        std::sync::OnceLock::new();
    RESULTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn destination() -> std::sync::MutexGuard<'static, Option<DestinationProblem>> {
    static DESTINATION: Mutex<Option<DestinationProblem>> = Mutex::new(None);
    DESTINATION.lock().unwrap_or_else(|e| e.into_inner())
}

/// The latest test of `sa_path`, if it was tested this run.
pub fn result_of(sa_path: &Path) -> Option<CheckResult> {
    results().get(sa_path).cloned()
}

/// What the latest test found wrong with the destination, if anything.
pub fn destination_problem() -> Option<DestinationProblem> {
    destination().clone()
}

/// Forgets every test result, with the limits: see `account_limits::clear`.
pub fn forget() {
    results().clear();
    *destination() = None;
}

/// The Cloud project a service account belongs to, from its address
/// (`name@PROJECT.iam.gserviceaccount.com`). Every account of one project
/// shares its request quota.
pub fn project_of(email: Option<&str>) -> String {
    email
        .and_then(|email| email.split_once('@'))
        .map(|(_, domain)| domain.split('.').next().unwrap_or(domain).to_string())
        .unwrap_or_default()
}

/// The name before the `@`, to mention an account in a sentence.
fn short_name(account: &Account) -> String {
    account
        .email
        .as_deref()
        .and_then(|email| email.split('@').next())
        .map(str::to_string)
        .unwrap_or_else(|| {
            account
                .path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
        })
}

/// rclone processes running per project, and when the last one ended.
fn activity() -> std::sync::MutexGuard<'static, HashMap<String, (usize, Instant)>> {
    static ACTIVITY: std::sync::OnceLock<Mutex<HashMap<String, (usize, Instant)>>> =
        std::sync::OnceLock::new();
    ACTIVITY
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Held by every rclone process for as long as it runs, so a test knows
/// whether our own uploads are using the project's quota.
pub struct Active {
    project: String,
}

pub fn active(project: &str) -> Active {
    activity()
        .entry(project.to_string())
        .or_insert((0, Instant::now()))
        .0 += 1;
    Active {
        project: project.to_string(),
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Some(entry) = activity().get_mut(&self.project) {
            entry.0 = entry.0.saturating_sub(1);
            entry.1 = Instant::now();
        }
    }
}

fn quiet(project: &str) -> bool {
    activity()
        .get(project)
        .is_none_or(|(running, last)| *running == 0 && last.elapsed() >= QUIET_FOR)
}

/// Accounts being tested after a refusal, so one refusal after another on
/// the same account does not start a second round of tests.
fn confirming() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    static CONFIRMING: std::sync::OnceLock<Mutex<HashSet<PathBuf>>> = std::sync::OnceLock::new();
    CONFIRMING
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// What the account was refused with during an upload, `reason`, settled at
/// once when this app itself counted the account's 750 GB today, and
/// otherwise paused until a test in the background says what it was.
pub fn refused(
    app: &AppHandle,
    sa_path: &Path,
    reason: &str,
    accounts: Vec<Account>,
    folder_id: &str,
) {
    let used = account_usage::used(sa_path);
    if used >= account_usage::PLANNING_LIMIT_BYTES {
        let evidence = format!(
            "This app uploaded {:.0} GB on it in the last 24 hours, and Google refused it: its own daily limit.",
            used as f64 / 1e9
        );
        account_limits::settle(
            app,
            sa_path,
            Hold::DailyLimit,
            now_secs() + account_limits::CONFIRMED.as_secs(),
            reason,
            &evidence,
        );
        record(sa_path, Verdict::DailyLimit, reason, &evidence);
        return;
    }
    account_limits::mark(app, sa_path, reason);
    if !confirming().insert(sa_path.to_path_buf()) {
        return;
    }
    let app = app.clone();
    let sa_path = sa_path.to_path_buf();
    let folder_id = folder_id.to_string();
    tauri::async_runtime::spawn(async move {
        for wait in CONFIRM_WAITS {
            tokio::time::sleep(wait).await;
            // Reset by hand, or cleared by a good upload meanwhile.
            if !account_limits::is_limited(&sa_path) {
                break;
            }
            let verdict = test_refused(&app, &sa_path, &accounts, &folder_id).await;
            if !matches!(verdict, Verdict::Undecided | Verdict::RateLimited) {
                break;
            }
        }
        confirming().remove(&sa_path);
    });
}

/// Tests `sa_path` and, when it is refused with the limit message, another
/// account of its project, and applies what that says.
async fn test_refused(
    app: &AppHandle,
    sa_path: &Path,
    accounts: &[Account],
    folder_id: &str,
) -> Verdict {
    let Some(suspect) = accounts.iter().find(|account| account.path == sa_path) else {
        return Verdict::Undecided;
    };
    let project = project_of(suspect.email.as_deref());
    let tested = Outcome::from_result(drive_api::test_upload(sa_path, folder_id).await);
    let control = if tested.is_limit_or_quota() {
        let other = accounts
            .iter()
            .filter(|account| {
                account.path != sa_path
                    && project_of(account.email.as_deref()) == project
                    && !account_limits::is_limited(&account.path)
            })
            .min_by_key(|account| account_usage::used(&account.path));
        match other {
            Some(other) => Some((
                other,
                Outcome::from_result(drive_api::test_upload(&other.path, folder_id).await),
            )),
            None => None,
        }
    } else {
        None
    };
    let quiet = quiet(&project);
    let verdict = decide(&tested, control.as_ref().map(|(_, outcome)| outcome), quiet);
    let evidence = evidence(verdict, control.as_ref(), quiet, &tested);
    log::info!(
        target: "rclone",
        "sa.tested sa={} verdict={verdict:?} control={} quiet={quiet} detail={}",
        sa_path.to_string_lossy(),
        control
            .as_ref()
            .map(|(account, outcome)| format!("{}:{outcome:?}", short_name(account)))
            .unwrap_or_default(),
        tested.detail()
    );
    apply(app, sa_path, verdict, tested.detail(), &evidence, folder_id);
    if let Some((other, outcome)) = &control {
        // The other account was tested too, so say what it showed.
        let other_verdict = match outcome {
            Outcome::Uploaded => Some(Verdict::CanUpload),
            _ if verdict == Verdict::DailyLimit && outcome.is_limit_or_quota() => {
                Some(Verdict::DailyLimit)
            }
            _ => None,
        };
        if let Some(other_verdict) = other_verdict {
            let other_evidence = evidence_alone(other_verdict, quiet, outcome.detail());
            apply(
                app,
                &other.path,
                other_verdict,
                outcome.detail(),
                &other_evidence,
                folder_id,
            );
        }
    }
    verdict
}

/// The sentence the accounts window shows for a test's verdict.
fn evidence(
    verdict: Verdict,
    control: Option<&(&Account, Outcome)>,
    quiet: bool,
    tested: &Outcome,
) -> String {
    match (verdict, control) {
        (Verdict::DailyLimit, Some((other, Outcome::Uploaded))) => format!(
            "A test upload was refused while {} in the same project uploaded fine: this account's own daily limit.",
            short_name(other)
        ),
        (Verdict::ProjectQuota, Some((other, _))) => format!(
            "A test upload was refused on {} too, while uploads were running: the project's shared request quota ran out, not this account's day.",
            short_name(other)
        ),
        (Verdict::Undecided, _) if tested.is_limit_or_quota() => {
            "A test upload was refused, but uploads were running and no other account of the project was free to compare with. Tested again shortly.".to_string()
        }
        _ => evidence_alone(verdict, quiet, tested.detail()),
    }
}

fn evidence_alone(verdict: Verdict, quiet: bool, detail: &str) -> String {
    match verdict {
        Verdict::StorageFull if detail.contains("do not have storage quota") => {
            "The destination is not in a shared drive. Service accounts have no storage of their own, so they can only upload into a shared drive.".to_string()
        }
        Verdict::CanUpload => {
            "A test upload went through, so what refused it was not its daily limit.".to_string()
        }
        Verdict::DailyLimit if quiet => {
            "A test upload was refused while nothing else was uploading on the project: this account's own daily limit.".to_string()
        }
        Verdict::DailyLimit => {
            "A test upload was refused while another account of the project uploaded fine: this account's own daily limit.".to_string()
        }
        Verdict::ProjectQuota => {
            "Every account of the project was refused while uploads were running: the project's shared request quota, not each account's day.".to_string()
        }
        Verdict::RateLimited => "Google asked to slow down. Tested again shortly.".to_string(),
        Verdict::StorageFull => {
            "The destination is out of storage. That is the shared drive owner's storage, not the service account's: no account can upload there until space is freed.".to_string()
        }
        Verdict::DriveItemLimit => {
            "The shared drive holds as many files and folders as Google allows (400,000). No account can add more to it.".to_string()
        }
        Verdict::NoAccess => {
            "The account cannot write into the destination folder. Add it (or its group) to the shared drive as a Content manager.".to_string()
        }
        Verdict::KeyRejected => {
            "Google would not sign the account in: its key was deleted, or the account disabled.".to_string()
        }
        Verdict::Undecided => "The test could not run.".to_string(),
    }
}

fn record(sa_path: &Path, verdict: Verdict, detail: &str, evidence: &str) {
    results().insert(
        sa_path.to_path_buf(),
        CheckResult {
            verdict,
            detail: detail.chars().take(300).collect(),
            evidence: evidence.to_string(),
            checked_at: now_secs(),
        },
    );
}

/// Holds or frees `sa_path` according to `verdict`, and keeps the result for
/// the accounts window.
fn apply(
    app: &AppHandle,
    sa_path: &Path,
    verdict: Verdict,
    detail: &str,
    evidence: &str,
    folder_id: &str,
) {
    record(sa_path, verdict, detail, evidence);
    let now = now_secs();
    match verdict {
        Verdict::CanUpload => account_limits::release(app, sa_path),
        Verdict::DailyLimit => {
            // Google frees it 24 hours after it reached the limit, which was
            // no later than the refusal that started this.
            let since = account_limits::mark_of(sa_path).map_or(now, |mark| mark.since.min(now));
            account_limits::settle(
                app,
                sa_path,
                Hold::DailyLimit,
                since + account_limits::CONFIRMED.as_secs(),
                detail,
                evidence,
            );
        }
        Verdict::ProjectQuota => account_limits::settle(
            app,
            sa_path,
            Hold::ProjectQuota,
            now + PROJECT_PAUSE.as_secs(),
            detail,
            evidence,
        ),
        Verdict::NoAccess => account_limits::settle(
            app,
            sa_path,
            Hold::NoAccess,
            now + NO_ACCESS_HOLD.as_secs(),
            detail,
            evidence,
        ),
        Verdict::KeyRejected => account_limits::settle(
            app,
            sa_path,
            Hold::KeyRejected,
            now + account_limits::CONFIRMED.as_secs(),
            detail,
            evidence,
        ),
        Verdict::StorageFull | Verdict::DriveItemLimit => {
            // Not the account's doing: holding it back would change nothing.
            account_limits::release(app, sa_path);
            *destination() = Some(DestinationProblem {
                verdict,
                detail: detail.chars().take(300).collect(),
                folder_id: folder_id.to_string(),
                checked_at: now,
            });
        }
        Verdict::RateLimited | Verdict::Undecided => {}
    }
    if verdict == Verdict::CanUpload {
        let mut problem = destination();
        if problem
            .as_ref()
            .is_some_and(|problem| problem.folder_id == folder_id)
        {
            *problem = None;
        }
    }
}

/// Tests every account in `accounts` against `folder_id` and holds or frees
/// each by what it shows. Within a project, an account refused while another
/// got through is at its own daily limit; when every account of a project is
/// refused, it is the project's quota if our uploads are running there, and
/// each account's day if nothing is. An account refused beside others that
/// got through, while uploads run, is tested again in the background, paired
/// with one of those. Reports progress as `account-check-progress` events and
/// returns how many accounts were tested.
pub async fn check_all(app: &AppHandle, accounts: Vec<Account>, folder_id: &str) -> usize {
    let total = accounts.len();
    let done = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(CHECK_PARALLEL));
    let mut tasks = Vec::with_capacity(total);
    for account in accounts.iter().cloned() {
        let (gate, done, app, folder_id) = (
            gate.clone(),
            done.clone(),
            app.clone(),
            folder_id.to_string(),
        );
        tasks.push(tauri::async_runtime::spawn(async move {
            let _permit = gate.acquire_owned().await;
            let outcome =
                Outcome::from_result(drive_api::test_upload(&account.path, &folder_id).await);
            let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = app.emit(
                "account-check-progress",
                serde_json::json!({ "done": finished, "total": total }),
            );
            (account, outcome)
        }));
    }
    let mut tested: Vec<(Account, Outcome)> = Vec::with_capacity(total);
    for task in tasks {
        if let Ok(result) = task.await {
            tested.push(result);
        }
    }

    let projects: HashSet<String> = tested
        .iter()
        .map(|(account, _)| project_of(account.email.as_deref()))
        .collect();
    for project in projects {
        let members: Vec<&(Account, Outcome)> = tested
            .iter()
            .filter(|(account, _)| project_of(account.email.as_deref()) == project)
            .collect();
        let uploaded = members
            .iter()
            .find(|(_, outcome)| *outcome == Outcome::Uploaded)
            .map(|(account, _)| account.clone());
        let quiet = quiet(&project);
        for (account, outcome) in &members {
            let other_refused = members
                .iter()
                .find(|(other, other_outcome)| {
                    other.path != account.path && other_outcome.is_limit_or_quota()
                })
                .map(|(_, other_outcome)| other_outcome.clone());
            let control = if uploaded.is_some() {
                Some(Outcome::Uploaded)
            } else {
                other_refused
            };
            let mut verdict = decide(outcome, control.as_ref(), quiet);
            if verdict == Verdict::DailyLimit && !quiet && uploaded.is_some() {
                // The quota can run out between one test and the next while
                // uploads run, so a refusal beside a success is tested again,
                // paired, before the account is held for the day.
                refused(
                    app,
                    &account.path,
                    outcome.detail(),
                    accounts.clone(),
                    folder_id,
                );
                record(
                    &account.path,
                    Verdict::Undecided,
                    outcome.detail(),
                    "A test upload was refused while other accounts of the project got through. Tested again shortly, beside one of them, to rule out the project's quota.",
                );
                continue;
            }
            if verdict == Verdict::Undecided && outcome.is_limit_or_quota() {
                verdict = Verdict::ProjectQuota;
            }
            let evidence = match (verdict, &uploaded) {
                (Verdict::DailyLimit, Some(other)) => format!(
                    "A test upload was refused while {} in the same project uploaded fine: this account's own daily limit.",
                    short_name(other)
                ),
                _ => evidence_alone(verdict, quiet, outcome.detail()),
            };
            apply(
                app,
                &account.path,
                verdict,
                outcome.detail(),
                &evidence,
                folder_id,
            );
        }
    }
    log::info!(target: "rclone", "sa.check_all accounts={total} folder={folder_id}");
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAILY: &str = "googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded";

    fn refused(cause: Cause) -> Outcome {
        Outcome::Refused(cause, String::new())
    }

    #[test]
    fn reads_what_kind_of_refusal_google_sent() {
        assert_eq!(classify(DAILY), Some(Cause::LimitOrQuota));
        assert_eq!(
            classify("Received upload limit error: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded"),
            Some(Cause::LimitOrQuota)
        );
        assert_eq!(
            classify("googleapi: Error 403: User Rate Limit Exceeded. Rate of requests for user exceed configured project quota., userRateLimitExceeded"),
            Some(Cause::RateLimited)
        );
        assert_eq!(
            classify("Error 429: Quota exceeded for quota metric 'Queries' and limit 'Queries per minute', rateLimitExceeded"),
            Some(Cause::RateLimited)
        );
        assert_eq!(
            classify("googleapi: Error 403: The user's Drive storage quota has been exceeded., storageQuotaExceeded"),
            Some(Cause::StorageFull)
        );
        assert_eq!(
            classify("Received upload limit error: googleapi: Error 403: Service Accounts do not have storage quota., storageQuotaExceeded"),
            Some(Cause::StorageFull)
        );
        assert_eq!(
            classify("Error 403: The file limit for this shared drive has been exceeded., teamDriveFileLimitExceeded"),
            Some(Cause::DriveItemLimit)
        );
        assert_eq!(
            classify("Error 403: The user does not have sufficient permissions for this file., insufficientFilePermissions"),
            Some(Cause::NoAccess)
        );
        assert_eq!(
            classify("Error 404: File not found: 1AbC., notFound"),
            Some(Cause::NoAccess)
        );
        assert_eq!(
            classify(
                r#"Google refused the service account (400 Bad Request): {"error":"invalid_grant","error_description":"Invalid JWT Signature."}"#
            ),
            Some(Cause::KeyRejected)
        );
        assert_eq!(classify("Could not reach Google Drive: timed out"), None);
    }

    #[test]
    fn refused_beside_an_account_that_uploads_is_the_account_s_own_day() {
        let limit = refused(Cause::LimitOrQuota);
        assert_eq!(
            decide(&limit, Some(&Outcome::Uploaded), false),
            Verdict::DailyLimit
        );
        assert_eq!(decide(&Outcome::Uploaded, None, false), Verdict::CanUpload);
    }

    #[test]
    fn refused_everywhere_while_uploading_is_the_project_s_quota() {
        let limit = refused(Cause::LimitOrQuota);
        assert_eq!(decide(&limit, Some(&limit), false), Verdict::ProjectQuota);
        assert_eq!(
            decide(&limit, Some(&refused(Cause::RateLimited)), false),
            Verdict::ProjectQuota
        );
        // Nothing to compare with, and our uploads use the quota: no verdict.
        assert_eq!(decide(&limit, None, false), Verdict::Undecided);
    }

    #[test]
    fn refused_while_nothing_uploads_is_the_account_s_own_day() {
        let limit = refused(Cause::LimitOrQuota);
        assert_eq!(decide(&limit, None, true), Verdict::DailyLimit);
        assert_eq!(decide(&limit, Some(&limit), true), Verdict::DailyLimit);
    }

    #[test]
    fn shared_problems_are_not_pinned_on_the_account() {
        assert_eq!(
            decide(&refused(Cause::StorageFull), None, false),
            Verdict::StorageFull
        );
        assert_eq!(
            decide(&refused(Cause::DriveItemLimit), None, true),
            Verdict::DriveItemLimit
        );
        assert_eq!(
            decide(&refused(Cause::NoAccess), None, true),
            Verdict::NoAccess
        );
        assert_eq!(
            decide(
                &Outcome::Failed("offline".into()),
                Some(&Outcome::Uploaded),
                true
            ),
            Verdict::Undecided
        );
    }

    #[test]
    fn names_the_project_an_account_belongs_to() {
        assert_eq!(
            project_of(Some(
                "sa-upload-01@sa-drive-u-ff81b3.iam.gserviceaccount.com"
            )),
            "sa-drive-u-ff81b3"
        );
        assert_eq!(project_of(None), "");
    }

    #[test]
    fn a_project_is_quiet_a_minute_after_its_last_upload() {
        let project = "quiet-test-project";
        assert!(quiet(project), "never used");
        let running = active(project);
        assert!(!quiet(project));
        drop(running);
        assert!(!quiet(project), "its minute of quota is still being used");
        activity().get_mut(project).unwrap().1 = Instant::now() - QUIET_FOR;
        assert!(quiet(project));
    }
}
