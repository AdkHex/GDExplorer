//! Service accounts that have hit Google's daily upload limit.
//!
//! Google lets one account upload about 750 GB a day. Past that, every upload
//! on the account fails with `403 User rate limit exceeded.` until the window
//! rolls over, and the upload carries on on another account.
//!
//! Google sends that same message for a short burst of rate limiting, too -
//! and every account in one Cloud project shares the project's request quota.
//! Version 0.2.36 set an account aside for a whole day on the first such
//! error, then moved straight on to the next account, which hit the same
//! burst: all 80 accounts of one project were "at the daily limit" within a
//! minute, having uploaded nothing. So an account is now set aside in two
//! steps:
//!
//! * the first hit (a *strike*) sets it aside for `FIRST_COOLDOWN`, long
//!   enough for a burst to pass;
//! * a second hit within a day, with no successful upload in between, is the
//!   real daily limit: set aside for `CONFIRMED`.
//!
//! A successful upload clears the account's strikes. When every account is
//! set aside, `release_oldest` lets the uploads try one again now and then,
//! so a wrong mark costs minutes, not a day. A manual reset clears everything.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

const FILE_NAME: &str = "account-limits.json";

/// How long an account is set aside after its first hit.
pub const FIRST_COOLDOWN: Duration = Duration::from_secs(20 * 60);

/// How long an account is set aside once a second hit confirms the limit.
/// Google's window is a rolling day.
pub const CONFIRMED: Duration = Duration::from_secs(24 * 60 * 60);

/// Strikes older than this are forgotten.
const STRIKE_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);

/// Why and until when one account is set aside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mark {
    /// Unix seconds of the latest hit.
    pub since: u64,
    /// Unix seconds until which uploads skip the account.
    pub until: u64,
    /// Hits since the account last uploaded successfully.
    pub strikes: u32,
    /// What rclone said, for the accounts window.
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Store {
    #[serde(default)]
    marks: HashMap<String, Mark>,
    /// What 0.2.36 and 0.2.37 wrote: account path -> when it was marked, for
    /// a whole day on a single hit. Read once and turned into first strikes.
    #[serde(default, skip_serializing)]
    accounts: HashMap<String, u64>,
}

/// Every job reads the marks on each pick, and a reset has to reach a job that
/// is already running, so they live here once read from disk.
static MARKS: Mutex<Option<HashMap<String, Mark>>> = Mutex::new(None);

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

/// The marks in a stored file. A day-long mark from 0.2.36/0.2.37 becomes a
/// first strike from when it was made, so one that was a false alarm is
/// already over - those versions marked every account of a project at once.
fn parse(bytes: &[u8]) -> HashMap<String, Mark> {
    let Ok(store) = serde_json::from_slice::<Store>(bytes) else {
        return HashMap::new();
    };
    let mut marks = store.marks;
    for (account, hit_at) in store.accounts {
        marks.entry(account).or_insert(Mark {
            since: hit_at,
            until: hit_at + FIRST_COOLDOWN.as_secs(),
            strikes: 1,
            reason: String::new(),
        });
    }
    marks
}

fn read(app: &AppHandle) -> HashMap<String, Mark> {
    path(app)
        .and_then(|path| std::fs::read(path).ok())
        .map(|bytes| parse(&bytes))
        .unwrap_or_default()
}

fn write(app: &AppHandle, marks: &HashMap<String, Mark>) {
    let Some(path) = path(app) else { return };
    let store = Store {
        marks: marks.clone(),
        accounts: HashMap::new(),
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

/// Drops marks whose last hit is older than `STRIKE_MEMORY` and that no
/// longer hold the account back.
fn prune(marks: &mut HashMap<String, Mark>, now: u64) {
    let oldest = now.saturating_sub(STRIKE_MEMORY.as_secs());
    marks.retain(|_, mark| mark.since >= oldest || mark.until > now);
}

/// Records a hit on an existing mark (or none), as of `now`.
fn strike(previous: Option<&Mark>, now: u64, reason: &str) -> Mark {
    let strikes = previous
        .filter(|mark| mark.since >= now.saturating_sub(STRIKE_MEMORY.as_secs()))
        .map_or(1, |mark| mark.strikes + 1);
    let hold = if strikes >= 2 {
        CONFIRMED
    } else {
        FIRST_COOLDOWN
    };
    Mark {
        since: now,
        until: now + hold.as_secs(),
        strikes,
        reason: reason.chars().take(300).collect(),
    }
}

fn with_marks<R>(app: Option<&AppHandle>, f: impl FnOnce(&mut HashMap<String, Mark>) -> R) -> R {
    let mut guard = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let mut marks = app.map(read).unwrap_or_default();
        prune(&mut marks, now_secs());
        *guard = Some(marks);
    }
    f(guard.as_mut().expect("loaded above"))
}

fn key(sa_path: &Path) -> String {
    sa_path.to_string_lossy().to_string()
}

/// Reads the marks from disk, once per app run. Called as a job starts.
pub fn load(app: &AppHandle) {
    with_marks(Some(app), |_| ());
}

/// Wakes every upload waiting for an account to come free: the limits were
/// cleared by hand. See `clear`.
pub fn cleared() -> &'static tokio::sync::Notify {
    static CLEARED: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    CLEARED.get_or_init(tokio::sync::Notify::new)
}

/// The mark holding `sa_path` back right now, if any.
pub fn mark_of(sa_path: &Path) -> Option<Mark> {
    with_marks(None, |marks| {
        let now = now_secs();
        marks
            .get(&key(sa_path))
            .filter(|mark| mark.until > now)
            .cloned()
    })
}

/// Unix seconds at which `sa_path` may upload again, while it is set aside.
pub fn limited_until(sa_path: &Path) -> Option<u64> {
    mark_of(sa_path).map(|mark| mark.until)
}

/// Whether uploads skip `sa_path` right now.
pub fn is_limited(sa_path: &Path) -> bool {
    mark_of(sa_path).is_some()
}

/// Records that `sa_path` was refused with the daily-limit error. Returns how
/// long it is set aside.
pub fn mark(app: &AppHandle, sa_path: &Path, reason: &str) -> Duration {
    let (mark, snapshot) = with_marks(Some(app), |marks| {
        let now = now_secs();
        prune(marks, now);
        let mark = strike(marks.get(&key(sa_path)), now, reason);
        marks.insert(key(sa_path), mark.clone());
        (mark, marks.clone())
    });
    write(app, &snapshot);
    let hold = Duration::from_secs(mark.until - mark.since);
    log::warn!(
        target: "rclone",
        "sa.daily_limit sa={} strikes={} set_aside_min={} reason={}",
        sa_path.to_string_lossy(),
        mark.strikes,
        hold.as_secs() / 60,
        mark.reason
    );
    hold
}

/// The account uploaded fine: whatever hit it before was not the daily limit.
pub fn note_success(app: &AppHandle, sa_path: &Path) {
    let snapshot = with_marks(Some(app), |marks| {
        marks.remove(&key(sa_path)).map(|_| marks.clone())
    });
    if let Some(snapshot) = snapshot {
        write(app, &snapshot);
        log::info!(
            target: "rclone",
            "sa.limit_strikes_cleared sa={}",
            sa_path.to_string_lossy()
        );
    }
}

/// How many accounts were hit within the last `window`. Several at once is a
/// burst of rate limiting across the project, not each account's daily limit.
pub fn recent_hits(window: Duration) -> usize {
    with_marks(None, |marks| {
        let oldest = now_secs().saturating_sub(window.as_secs());
        marks.values().filter(|mark| mark.since >= oldest).count()
    })
}

/// Lets uploads try the account among `accounts` that was set aside longest
/// ago, keeping its strikes: if it is refused again the second strike holds it
/// for a day; if it uploads, `note_success` clears it. Returns that account.
pub fn release_oldest(accounts: &[PathBuf]) -> Option<PathBuf> {
    with_marks(None, |marks| {
        let now = now_secs();
        let oldest = accounts
            .iter()
            .filter_map(|path| {
                marks
                    .get(&key(path))
                    .filter(|mark| mark.until > now)
                    .map(|mark| (path, mark.since))
            })
            .min_by_key(|(_, since)| *since)
            .map(|(path, _)| path.clone())?;
        if let Some(mark) = marks.get_mut(&key(&oldest)) {
            mark.until = now;
        }
        Some(oldest)
    })
}

/// Forgets every mark, so the next upload may use any account again.
/// Returns how many accounts were set aside.
pub fn clear(app: &AppHandle) -> usize {
    let cleared = with_marks(Some(app), |marks| {
        let now = now_secs();
        let count = marks.values().filter(|mark| mark.until > now).count();
        marks.clear();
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
    fn a_first_hit_is_a_short_pause_and_a_second_is_the_day() {
        let now = 1_000_000;
        let first = strike(None, now, "User rate limit exceeded.");
        assert_eq!(first.strikes, 1);
        assert_eq!(first.until - now, FIRST_COOLDOWN.as_secs());

        let later = now + 30 * 60;
        let second = strike(Some(&first), later, "again");
        assert_eq!(second.strikes, 2);
        assert_eq!(second.until - later, CONFIRMED.as_secs());

        // A hit long after the last one starts over.
        let next_day = later + STRIKE_MEMORY.as_secs() + 1;
        assert_eq!(strike(Some(&second), next_day, "").strikes, 1);
    }

    #[test]
    fn day_long_marks_from_the_last_version_become_first_strikes() {
        let hit_at = 1_000_000;
        let old = format!(r#"{{"accounts":{{"/sa/1.json":{hit_at}}}}}"#);
        let marks = parse(old.as_bytes());
        let mark = &marks["/sa/1.json"];
        assert_eq!(mark.strikes, 1);
        assert_eq!(mark.until, hit_at + FIRST_COOLDOWN.as_secs());

        let current = serde_json::to_vec(&Store {
            marks: marks.clone(),
            accounts: HashMap::new(),
        })
        .unwrap();
        assert_eq!(parse(&current), marks);
        assert!(parse(b"not json").is_empty());
    }

    #[test]
    fn with_every_account_set_aside_the_oldest_is_tried_again() {
        let now = now_secs();
        let older = PathBuf::from("/limits-test/older.json");
        let newer = PathBuf::from("/limits-test/newer.json");
        with_marks(None, |marks| {
            for (path, since) in [(&older, now - 600), (&newer, now - 60)] {
                marks.insert(
                    key(path),
                    Mark {
                        since,
                        until: since + CONFIRMED.as_secs(),
                        strikes: 2,
                        reason: String::new(),
                    },
                );
            }
        });
        assert!(is_limited(&older) && is_limited(&newer));
        assert_eq!(
            release_oldest(&[newer.clone(), older.clone()]),
            Some(older.clone())
        );
        assert!(!is_limited(&older), "free to try");
        assert!(is_limited(&newer));
        // It keeps its strikes, so a refusal now holds it for the day again.
        let kept = with_marks(None, |marks| marks[&key(&older)].clone());
        assert_eq!(strike(Some(&kept), now, "").strikes, 3);
    }

    #[test]
    fn old_strikes_that_hold_nothing_are_dropped() {
        let now = 10_000_000;
        let mut marks = HashMap::from([
            (
                "recent".to_string(),
                Mark {
                    since: now - 60,
                    until: now - 1,
                    strikes: 1,
                    reason: String::new(),
                },
            ),
            (
                "stale".to_string(),
                Mark {
                    since: now - STRIKE_MEMORY.as_secs() - 1,
                    until: now - 10,
                    strikes: 1,
                    reason: String::new(),
                },
            ),
        ]);
        prune(&mut marks, now);
        assert!(marks.contains_key("recent"), "its strike still counts");
        assert!(!marks.contains_key("stale"));
    }
}
