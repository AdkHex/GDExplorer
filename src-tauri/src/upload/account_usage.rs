//! How much each service account has uploaded over the last day.
//!
//! Google lets one account upload (or copy) about 750 GB in a rolling day.
//! `account_limits` reacts once an account hits that wall; this keeps the
//! running total, so a big upload is started on an account with room for it
//! instead of one that would run dry halfway through and send the file again
//! elsewhere, and so the accounts window can show what is left.
//!
//! Only what this app uploads is counted: an account also used by another
//! tool can still hit the limit earlier, which `account_limits` then catches.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

const FILE_NAME: &str = "account-usage.json";

/// Google's allowance per account per rolling day.
pub const DAILY_LIMIT_BYTES: u64 = 750 * 1000 * 1000 * 1000;

/// Uploads are planned against this much, leaving room for what the count
/// misses (retried chunks, the odd upload from another tool).
pub const PLANNING_LIMIT_BYTES: u64 = 730 * 1000 * 1000 * 1000;

const WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// How often the totals are written to disk while uploads run.
const SAVE_EVERY: Duration = Duration::from_secs(30);

/// Account path -> bytes uploaded per minute (Unix minutes).
type Ledger = HashMap<String, BTreeMap<u64, u64>>;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Store {
    accounts: Ledger,
}

struct State {
    ledger: Ledger,
    file: Option<PathBuf>,
    saved_at: Instant,
    dirty: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn now_minute() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 60)
        .unwrap_or(0)
}

fn prune(ledger: &mut Ledger, minute: u64) {
    let oldest = minute.saturating_sub(WINDOW.as_secs() / 60);
    for minutes in ledger.values_mut() {
        *minutes = minutes.split_off(&oldest);
    }
    ledger.retain(|_, minutes| !minutes.is_empty());
}

fn total_in(ledger: &Ledger, sa_path: &str, minute: u64) -> u64 {
    let oldest = minute.saturating_sub(WINDOW.as_secs() / 60);
    ledger
        .get(sa_path)
        .map(|minutes| minutes.range(oldest..).map(|(_, bytes)| bytes).sum())
        .unwrap_or(0)
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(|| State {
        ledger: Ledger::new(),
        file: None,
        saved_at: Instant::now(),
        dirty: false,
    });
    f(state)
}

fn save(state: &mut State) {
    let Some(file) = state.file.clone() else {
        return;
    };
    prune(&mut state.ledger, now_minute());
    let store = Store {
        accounts: state.ledger.clone(),
    };
    let tmp = file.with_extension("json.tmp");
    let written = serde_json::to_vec(&store)
        .map_err(|e| e.to_string())
        .and_then(|bytes| std::fs::write(&tmp, bytes).map_err(|e| e.to_string()))
        .and_then(|()| std::fs::rename(&tmp, &file).map_err(|e| e.to_string()));
    match written {
        Ok(()) => {
            state.dirty = false;
            state.saved_at = Instant::now();
        }
        Err(err) => log::warn!(target: "rclone", "sa.usage_not_saved err={err}"),
    }
}

/// Reads the totals from disk, once per app run.
pub fn load(app: &AppHandle) {
    let file = app
        .path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join(FILE_NAME));
    with_state(|state| {
        if state.file.is_some() {
            return;
        }
        if let Some(stored) = file
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Store>(&bytes).ok())
        {
            for (account, minutes) in stored.accounts {
                let entry = state.ledger.entry(account).or_default();
                for (minute, bytes) in minutes {
                    *entry.entry(minute).or_default() += bytes;
                }
            }
        }
        prune(&mut state.ledger, now_minute());
        state.file = file;
    });
}

/// Adds `bytes` just sent on `sa_path` to its total.
pub fn record(sa_path: &Path, bytes: u64) {
    if bytes == 0 {
        return;
    }
    with_state(|state| {
        *state
            .ledger
            .entry(sa_path.to_string_lossy().to_string())
            .or_default()
            .entry(now_minute())
            .or_default() += bytes;
        state.dirty = true;
        if state.saved_at.elapsed() >= SAVE_EVERY {
            save(state);
        }
    });
}

/// Writes the totals now, if anything changed. Called as a job settles an
/// item and as the app exits.
pub fn flush() {
    with_state(|state| {
        if state.dirty {
            save(state);
        }
    });
}

/// Bytes `sa_path` has uploaded over the last day.
pub fn used(sa_path: &Path) -> u64 {
    with_state(|state| {
        total_in(
            &state.ledger,
            sa_path.to_string_lossy().as_ref(),
            now_minute(),
        )
    })
}

/// What `sa_path` can still upload today, by the planning limit.
pub fn headroom(sa_path: &Path) -> u64 {
    PLANNING_LIMIT_BYTES.saturating_sub(used(sa_path))
}

/// Unix seconds at which the oldest upload still counted for `sa_path` drops
/// out of the window - the soonest its total goes down.
pub fn eases_at(sa_path: &Path) -> Option<u64> {
    with_state(|state| {
        let minute = now_minute();
        let oldest = minute.saturating_sub(WINDOW.as_secs() / 60);
        state
            .ledger
            .get(sa_path.to_string_lossy().as_ref())
            .and_then(|minutes| minutes.range(oldest..).next())
            .map(|(first, _)| (first + WINDOW.as_secs() / 60) * 60)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_day_counts() {
        let now = 10_000_000;
        let day = WINDOW.as_secs() / 60;
        let mut ledger = Ledger::from([(
            "a.json".to_string(),
            BTreeMap::from([(now - day - 1, 500), (now - day, 7), (now - 5, 3)]),
        )]);
        assert_eq!(total_in(&ledger, "a.json", now), 10);
        assert_eq!(total_in(&ledger, "b.json", now), 0);
        prune(&mut ledger, now);
        assert_eq!(ledger["a.json"].len(), 2, "the expired minute is dropped");
    }

    #[test]
    fn the_planning_limit_leaves_room_under_googles() {
        const { assert!(PLANNING_LIMIT_BYTES < DAILY_LIMIT_BYTES) };
    }
}
