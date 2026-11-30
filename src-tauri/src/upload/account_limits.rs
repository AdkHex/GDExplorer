//! Service accounts that uploads skip for now, and why.
//!
//! Google refuses an upload with the same `403 User rate limit exceeded.` in
//! two quite different cases:
//!
//! * the account has used its 750 GB for the day - it stays refused until 24
//!   hours have passed;
//! * the Cloud project ran out of its per-minute request quota - every
//!   account in the project is refused for a minute or so. All the accounts
//!   of one project share that quota.
//!
//! The words cannot tell them apart, and treating every refusal as the daily
//! limit set all 80 accounts of a project aside for a day within a minute. So
//! a refusal only pauses the account briefly (`Hold::Unconfirmed`), and
//! `account_check` then tests it with a tiny upload, beside another account of
//! the same project: only an account refused while another one can upload -
//! or while nothing else is uploading on the project - is held for the day
//! (`Hold::DailyLimit`).
//!
//! A successful upload clears the account. When every account is set aside,
//! `release_oldest` lets the uploads try one again now and then. A manual
//! reset clears everything.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

const FILE_NAME: &str = "account-limits.json";

/// The longest an account is set aside on a refusal nobody has confirmed. The
/// test upload normally settles it within a few minutes.
pub const FIRST_COOLDOWN: Duration = Duration::from_secs(20 * 60);

/// How long an account is held once its daily limit is confirmed: Google lets
/// it upload again once 24 hours have passed.
pub const CONFIRMED: Duration = Duration::from_secs(24 * 60 * 60);

/// Strikes older than this are forgotten.
const STRIKE_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);

/// What an account is set aside for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Hold {
    /// Refused with the limit message, not yet tested: its daily limit or the
    /// project's request quota.
    #[default]
    Unconfirmed,
    /// A test upload confirmed the account's own daily limit.
    DailyLimit,
    /// A test upload was refused on every account of the project while
    /// uploads were running: the project's request quota, not this account.
    ProjectQuota,
    /// The account cannot write into the destination.
    NoAccess,
    /// Google would not sign the account in.
    KeyRejected,
}

/// Why and until when one account is set aside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mark {
    /// Unix seconds of the latest hit.
    pub since: u64,
    /// Unix seconds until which uploads skip the account.
    pub until: u64,
    /// Refusals since the account last uploaded successfully.
    pub strikes: u32,
    /// What Google said, for the accounts window.
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub hold: Hold,
    /// How the app knows, in a sentence, for the accounts window.
    #[serde(default)]
    pub evidence: String,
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
/// short pause from when it was made, and so does a mark 0.2.38 held for a
/// day on a second refusal: neither was ever tested, and those versions set
/// every account of a project aside at once.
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
            hold: Hold::Unconfirmed,
            evidence: String::new(),
        });
    }
    for mark in marks.values_mut() {
        if mark.hold == Hold::Unconfirmed {
            mark.until = mark.until.min(mark.since + FIRST_COOLDOWN.as_secs());
        }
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

/// Records a refusal on an existing mark (or none), as of `now`. However
/// often it happens, a refusal alone only pauses the account: what it means
/// is for the test upload to say. A verdict still in force is kept.
fn strike(previous: Option<&Mark>, now: u64, reason: &str) -> Mark {
    if let Some(mark) = previous.filter(|mark| mark.hold != Hold::Unconfirmed && mark.until > now) {
        return mark.clone();
    }
    let strikes = previous
        .filter(|mark| mark.since >= now.saturating_sub(STRIKE_MEMORY.as_secs()))
        .map_or(1, |mark| mark.strikes + 1);
    Mark {
        since: now,
        until: now + FIRST_COOLDOWN.as_secs(),
        strikes,
        reason: reason.chars().take(300).collect(),
        hold: Hold::Unconfirmed,
        evidence: String::new(),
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

/// Records that `sa_path` was refused with the limit message, pausing it until
/// a test upload says what it was. Returns how long it is set aside.
pub fn mark(app: &AppHandle, sa_path: &Path, reason: &str) -> Duration {
    let (mark, snapshot) = with_marks(Some(app), |marks| {
        let now = now_secs();
        prune(marks, now);
        let mark = strike(marks.get(&key(sa_path)), now, reason);
        marks.insert(key(sa_path), mark.clone());
        (mark, marks.clone())
    });
    write(app, &snapshot);
    let hold = Duration::from_secs(mark.until.saturating_sub(now_secs()));
    log::warn!(
        target: "rclone",
        "sa.refused sa={} strikes={} hold={:?} set_aside_min={} reason={}",
        sa_path.to_string_lossy(),
        mark.strikes,
        mark.hold,
        hold.as_secs() / 60,
        mark.reason
    );
    hold
}

/// Records what a test said about `sa_path`: holds it for `hold` until
/// `until` (Unix seconds), with `evidence` saying how the app knows. Keeps the
/// time of the refusal it explains, and what Google said then.
pub fn settle(
    app: &AppHandle,
    sa_path: &Path,
    hold: Hold,
    until: u64,
    reason: &str,
    evidence: &str,
) {
    let snapshot = with_marks(Some(app), |marks| {
        let now = now_secs();
        let entry = marks.entry(key(sa_path)).or_insert(Mark {
            since: now,
            until,
            strikes: 1,
            reason: String::new(),
            hold,
            evidence: String::new(),
        });
        entry.until = until;
        entry.hold = hold;
        entry.evidence = evidence.chars().take(300).collect();
        if !reason.is_empty() {
            entry.reason = reason.chars().take(300).collect();
        }
        marks.clone()
    });
    write(app, &snapshot);
    log::warn!(
        target: "rclone",
        "sa.settled sa={} hold={hold:?} until={until} evidence={evidence}",
        sa_path.to_string_lossy()
    );
}

/// A test upload went through: whatever refused `sa_path` was not its daily
/// limit. Wakes uploads waiting for an account.
pub fn release(app: &AppHandle, sa_path: &Path) {
    let snapshot = with_marks(Some(app), |marks| {
        marks.remove(&key(sa_path)).map(|_| marks.clone())
    });
    if let Some(snapshot) = snapshot {
        write(app, &snapshot);
        log::info!(
            target: "rclone",
            "sa.released sa={}",
            sa_path.to_string_lossy()
        );
        cleared().notify_waiters();
    }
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
/// ago, keeping its strikes: if it is refused again it is tested again; if it
/// uploads, `note_success` clears it. Returns that account.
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

/// Holds `sa_path` for a day, as a confirmed limit, without an app to save it
/// with. For other modules' tests.
#[cfg(test)]
pub fn hold_for_test(sa_path: &Path) {
    with_marks(None, |marks| {
        let now = now_secs();
        marks.insert(
            key(sa_path),
            Mark {
                since: now,
                until: now + CONFIRMED.as_secs(),
                strikes: 1,
                reason: String::new(),
                hold: Hold::DailyLimit,
                evidence: String::new(),
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark_with(since: u64, until: u64, strikes: u32, hold: Hold) -> Mark {
        Mark {
            since,
            until,
            strikes,
            reason: String::new(),
            hold,
            evidence: String::new(),
        }
    }

    #[test]
    fn a_refusal_alone_never_holds_an_account_for_the_day() {
        let now = 1_000_000;
        let first = strike(None, now, "User rate limit exceeded.");
        assert_eq!(first.strikes, 1);
        assert_eq!(first.hold, Hold::Unconfirmed);
        assert_eq!(first.until - now, FIRST_COOLDOWN.as_secs());

        // 0.2.38 held the account for a day here; now only a test can.
        let later = now + 30 * 60;
        let second = strike(Some(&first), later, "again");
        assert_eq!(second.strikes, 2);
        assert_eq!(second.until - later, FIRST_COOLDOWN.as_secs());

        // A hit long after the last one starts over.
        let next_day = later + STRIKE_MEMORY.as_secs() + 1;
        assert_eq!(strike(Some(&second), next_day, "").strikes, 1);
    }

    #[test]
    fn a_confirmed_limit_is_not_shortened_by_another_refusal() {
        let now = 1_000_000;
        let confirmed = mark_with(
            now - 60,
            now - 60 + CONFIRMED.as_secs(),
            1,
            Hold::DailyLimit,
        );
        assert_eq!(strike(Some(&confirmed), now, "again"), confirmed);
        // Once it has run out, a refusal is a fresh, untested one.
        let after = confirmed.until + 1;
        assert_eq!(strike(Some(&confirmed), after, "").hold, Hold::Unconfirmed);
    }

    #[test]
    fn untested_day_long_marks_from_earlier_versions_become_short_pauses() {
        let hit_at = 1_000_000;
        let old = format!(r#"{{"accounts":{{"/sa/1.json":{hit_at}}}}}"#);
        let marks = parse(old.as_bytes());
        let mark = &marks["/sa/1.json"];
        assert_eq!(mark.strikes, 1);
        assert_eq!(mark.until, hit_at + FIRST_COOLDOWN.as_secs());

        // 0.2.38 held a second refusal for a day, untested.
        let held = format!(
            r#"{{"marks":{{"/sa/2.json":{{"since":{hit_at},"until":{},"strikes":2,"reason":"x"}}}}}}"#,
            hit_at + CONFIRMED.as_secs()
        );
        let mark = &parse(held.as_bytes())["/sa/2.json"];
        assert_eq!(mark.hold, Hold::Unconfirmed);
        assert_eq!(mark.until, hit_at + FIRST_COOLDOWN.as_secs());

        // A confirmed one keeps its day.
        let mut confirmed = HashMap::new();
        confirmed.insert(
            "/sa/3.json".to_string(),
            mark_with(hit_at, hit_at + CONFIRMED.as_secs(), 1, Hold::DailyLimit),
        );
        let stored = serde_json::to_vec(&Store {
            marks: confirmed.clone(),
            accounts: HashMap::new(),
        })
        .unwrap();
        assert_eq!(parse(&stored), confirmed);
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
                    mark_with(since, since + CONFIRMED.as_secs(), 1, Hold::DailyLimit),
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
        // It keeps its strikes; a refusal now is tested again.
        let kept = with_marks(None, |marks| marks[&key(&older)].clone());
        let again = strike(Some(&kept), now, "");
        assert_eq!(again.strikes, 2);
        assert_eq!(again.hold, Hold::Unconfirmed);
    }

    #[test]
    fn old_strikes_that_hold_nothing_are_dropped() {
        let now = 10_000_000;
        let mut marks = HashMap::from([
            (
                "recent".to_string(),
                mark_with(now - 60, now - 1, 1, Hold::Unconfirmed),
            ),
            (
                "stale".to_string(),
                mark_with(
                    now - STRIKE_MEMORY.as_secs() - 1,
                    now - 10,
                    1,
                    Hold::Unconfirmed,
                ),
            ),
        ]);
        prune(&mut marks, now);
        assert!(marks.contains_key("recent"), "its strike still counts");
        assert!(!marks.contains_key("stale"));
    }
}
