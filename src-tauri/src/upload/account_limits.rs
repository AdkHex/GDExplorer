//! Service accounts that have hit Google's daily upload limit.
//!
//! Google lets one account upload about 750 GB a day. Past that, every upload
//! on the account fails with `403 User rate limit exceeded.` until the window
//! rolls over. rclone used to sit retrying that error and then fail, so a job
//! stopped as soon as the account it happened to be on ran dry. An account
//! found there is now set aside for `TTL`: the upload carries on at once on the
//! next account, and later jobs do not start on it either.
//!
//! A manual retry clears every mark (`clear`), because only the user knows
//! when a limit has lifted early or new accounts have been added.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

const FILE_NAME: &str = "account-limits.json";

/// How long an account is set aside. Google's window is a rolling day.
pub const TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Account path -> when it hit the limit, as Unix seconds.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Store {
    accounts: HashMap<String, u64>,
}

/// Every job reads the marks on each pick, and a reset has to reach a job that
/// is already running, so they live here once read from disk.
static LIMITS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join(FILE_NAME))
}

fn read(app: &AppHandle) -> HashMap<String, u64> {
    path(app)
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Store>(&bytes).ok())
        .map(|store| store.accounts)
        .unwrap_or_default()
}

fn write(app: &AppHandle, accounts: &HashMap<String, u64>) {
    let Some(path) = path(app) else { return };
    let store = Store {
        accounts: accounts.clone(),
    };
    let tmp = path.with_extension("json.tmp");
    let written = serde_json::to_vec_pretty(&store)
        .map_err(|e| e.to_string())
        .and_then(|bytes| std::fs::write(&tmp, bytes).map_err(|e| e.to_string()))
        .and_then(|()| std::fs::rename(&tmp, &path).map_err(|e| e.to_string()));
    if let Err(err) = written {
        log::warn!(target: "rclone", "sa.limits_not_saved err={err}");
    }
}

/// Drops marks older than `TTL` as of `now`.
fn prune(accounts: &mut HashMap<String, u64>, now: u64) {
    let oldest = now.saturating_sub(TTL.as_secs());
    accounts.retain(|_, hit_at| *hit_at >= oldest);
}

fn is_limited_in(accounts: &HashMap<String, u64>, sa_path: &Path, now: u64) -> bool {
    accounts
        .get(sa_path.to_string_lossy().as_ref())
        .is_some_and(|hit_at| *hit_at >= now.saturating_sub(TTL.as_secs()))
}

fn with_limits<R>(app: Option<&AppHandle>, f: impl FnOnce(&mut HashMap<String, u64>) -> R) -> R {
    let mut guard = LIMITS.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let mut accounts = app.map(read).unwrap_or_default();
        prune(&mut accounts, now_secs());
        *guard = Some(accounts);
    }
    f(guard.as_mut().expect("loaded above"))
}

/// Reads the marks from disk, once per app run. Called as a job starts.
pub fn load(app: &AppHandle) {
    with_limits(Some(app), |_| ());
}

/// Wakes every upload waiting for an account to come free: the limits were
/// cleared by hand. See `clear`.
pub fn cleared() -> &'static tokio::sync::Notify {
    static CLEARED: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    CLEARED.get_or_init(tokio::sync::Notify::new)
}

/// Unix seconds at which `sa_path` may upload again, while it is set aside.
pub fn limited_until(sa_path: &Path) -> Option<u64> {
    with_limits(None, |accounts| {
        let now = now_secs();
        accounts
            .get(sa_path.to_string_lossy().as_ref())
            .map(|hit_at| hit_at + TTL.as_secs())
            .filter(|until| *until > now)
    })
}

/// Whether `sa_path` hit the daily limit within the last `TTL`.
pub fn is_limited(sa_path: &Path) -> bool {
    with_limits(None, |accounts| {
        is_limited_in(accounts, sa_path, now_secs())
    })
}

/// Records that `sa_path` has just hit the daily limit.
pub fn mark(app: &AppHandle, sa_path: &Path) {
    let snapshot = with_limits(Some(app), |accounts| {
        let now = now_secs();
        prune(accounts, now);
        accounts.insert(sa_path.to_string_lossy().to_string(), now);
        accounts.clone()
    });
    write(app, &snapshot);
    log::warn!(
        target: "rclone",
        "sa.daily_limit sa={} limited={}",
        sa_path.to_string_lossy(),
        snapshot.len()
    );
}

/// Forgets every mark, so the next upload may use any account again.
/// Returns how many accounts were set aside.
pub fn clear(app: &AppHandle) -> usize {
    let cleared = with_limits(Some(app), |accounts| {
        prune(accounts, now_secs());
        let count = accounts.len();
        accounts.clear();
        count
    });
    write(app, &HashMap::new());
    log::info!(target: "rclone", "sa.limits_cleared accounts={cleared}");
    self::cleared().notify_waiters();
    cleared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_lasts_a_day() {
        let now = 1_000_000;
        let accounts = HashMap::from([
            ("fresh.json".to_string(), now - 60),
            ("stale.json".to_string(), now - TTL.as_secs() - 1),
        ]);
        assert!(is_limited_in(&accounts, Path::new("fresh.json"), now));
        assert!(!is_limited_in(&accounts, Path::new("stale.json"), now));
        assert!(!is_limited_in(&accounts, Path::new("other.json"), now));
    }

    #[test]
    fn pruning_drops_only_expired_marks() {
        let now = 1_000_000;
        let mut accounts = HashMap::from([
            ("fresh.json".to_string(), now - 60),
            ("stale.json".to_string(), now - TTL.as_secs() - 1),
        ]);
        prune(&mut accounts, now);
        assert_eq!(accounts.len(), 1);
        assert!(accounts.contains_key("fresh.json"));
    }
}
