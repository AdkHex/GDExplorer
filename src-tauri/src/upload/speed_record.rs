//! The best rates this machine has ever sustained, kept across runs.
//!
//! They are the yardsticks `speed_watch` needs for a lone file: with nothing
//! else running there is no other process to compare with, and without a
//! record a single upload on a throttled account crawls for its whole length.
//!
//! Two are kept. The whole-job (link) record can be many accounts' worth, so a
//! lone process is held to the single-process record instead; see the module
//! docs of `speed_watch`.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

const FILE_NAME: &str = "speed-record.json";

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SpeedRecord {
    /// Best whole-job rate.
    pub best_bytes_per_sec: f64,
    /// Best rate of one rclone process, which is one service account.
    pub best_process_bytes_per_sec: f64,
}

fn path(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join(FILE_NAME))
}

/// The recorded bests, or zeros when there are none yet. Never fails: a
/// missing or unreadable record simply means the lone-file rule waits for a
/// new one.
pub fn load(app: &AppHandle) -> SpeedRecord {
    let Some(path) = path(app) else {
        return SpeedRecord::default();
    };
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SpeedRecord>(&bytes).ok())
        .map(|record| SpeedRecord {
            best_bytes_per_sec: record.best_bytes_per_sec.max(0.0),
            best_process_bytes_per_sec: record.best_process_bytes_per_sec.max(0.0),
        })
        .unwrap_or_default()
}

/// Writes the record when either rate has improved on what is stored.
pub fn save(app: &AppHandle, best: SpeedRecord) {
    let stored = load(app);
    let merged = SpeedRecord {
        best_bytes_per_sec: stored.best_bytes_per_sec.max(best.best_bytes_per_sec),
        best_process_bytes_per_sec: stored
            .best_process_bytes_per_sec
            .max(best.best_process_bytes_per_sec),
    };
    if merged == stored {
        return;
    }
    let Some(path) = path(app) else { return };
    let tmp = path.with_extension("json.tmp");
    let written = serde_json::to_vec_pretty(&merged)
        .map_err(|e| e.to_string())
        .and_then(|bytes| std::fs::write(&tmp, bytes).map_err(|e| e.to_string()))
        .and_then(|()| std::fs::rename(&tmp, &path).map_err(|e| e.to_string()));
    match written {
        Ok(()) => log::info!(
            target: "rclone",
            "speed.record_saved bytes_per_sec={:.0} process_bytes_per_sec={:.0}",
            merged.best_bytes_per_sec,
            merged.best_process_bytes_per_sec
        ),
        Err(err) => log::warn!(target: "rclone", "speed.record_not_saved err={err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_from_an_older_version_still_loads() {
        // Before the process record existed only the link record was written.
        let old: SpeedRecord = serde_json::from_str(r#"{"bestBytesPerSec": 1234.0}"#).unwrap();
        assert_eq!(old.best_bytes_per_sec, 1234.0);
        assert_eq!(old.best_process_bytes_per_sec, 0.0);
    }
}
