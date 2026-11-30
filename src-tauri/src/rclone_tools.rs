//! Getting rclone onto the machine and configured.
//!
//! This used to be Windows-only, which left macOS and Linux users to install
//! rclone themselves with no guidance - and even then a GUI app launched from
//! Finder has a minimal `PATH`, so a Homebrew rclone is not found by name.
//! Detection covers that case; the installer covers the rest.

use serde::Serialize;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tauri::{AppHandle, Manager};

use crate::upload::rclone::build_rclone_command;

/// Name of the binary on this platform.
const RCLONE_BINARY: &str = if cfg!(windows) {
    "rclone.exe"
} else {
    "rclone"
};

/// Where the app's own copy of rclone lives, if it has been installed.
fn managed_install_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data directory: {e}"))?;
    Ok(app_data_dir.join("rclone"))
}

/// The archive rclone publishes for this platform.
fn download_url() -> Result<&'static str, String> {
    let url = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "https://downloads.rclone.org/rclone-current-windows-amd64.zip",
        ("windows", "aarch64") => "https://downloads.rclone.org/rclone-current-windows-arm64.zip",
        ("macos", "x86_64") => "https://downloads.rclone.org/rclone-current-osx-amd64.zip",
        ("macos", "aarch64") => "https://downloads.rclone.org/rclone-current-osx-arm64.zip",
        ("linux", "x86_64") => "https://downloads.rclone.org/rclone-current-linux-amd64.zip",
        ("linux", "aarch64") => "https://downloads.rclone.org/rclone-current-linux-arm64.zip",
        (os, arch) => {
            return Err(format!(
                "No rclone download is available for {os}/{arch}. Install it from https://rclone.org/downloads/ and set the path in Preferences."
            ))
        }
    };
    Ok(url)
}

/// Downloads rclone and returns the path to the extracted binary.
#[tauri::command]
pub async fn install_rclone(app: AppHandle) -> Result<String, String> {
    crate::service::ensure_unlocked(&app)?;
    let url = download_url()?;
    let install_dir = managed_install_dir(&app)?;
    std::fs::create_dir_all(&install_dir)
        .map_err(|e| format!("Failed to create rclone directory: {e}"))?;

    log::info!("Downloading rclone from {url}");
    // A stalled download used to leave the button spinning for good, and an
    // error page was saved as the zip and reported as "Invalid zip archive".
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(10 * 60))
        .build()
        .map_err(|e| format!("Failed to download rclone: {e}"))?;
    let bytes = client
        .get(url)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|e| format!("Failed to download rclone: {e}"))?
        .bytes()
        .await
        .map_err(|e| format!("Failed to read rclone download: {e}"))?;

    // Unzipping is plain file IO, kept off the async runtime.
    let rclone_binary = tokio::task::spawn_blocking(move || extract_rclone(&install_dir, &bytes))
        .await
        .map_err(|e| format!("Failed to install rclone: {e}"))??;

    // Zip archives from rclone do carry a unix mode, but the extraction above
    // writes plain files - without this the binary cannot be executed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&rclone_binary, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("Failed to make rclone executable: {e}"))?;
    }

    log::info!("rclone installed at {rclone_binary:?}");
    Ok(rclone_binary.to_string_lossy().to_string())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedRclone {
    pub path: String,
    /// First line of `rclone version`, e.g. "rclone v1.68.1".
    pub version: String,
}

/// Finds a usable rclone without making the user hunt for it.
///
/// Order matters: the app's own copy first (it is the one this app installed),
/// then the bare name for anything already on `PATH`, then the places package
/// managers put it. A GUI app on macOS inherits a minimal `PATH`, so a Homebrew
/// install is invisible by name and only the explicit paths find it.
#[tauri::command]
pub async fn detect_rclone(app: AppHandle) -> Result<Option<DetectedRclone>, String> {
    crate::service::ensure_unlocked(&app)?;
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(dir) = managed_install_dir(&app) {
        if let Some(path) = find_rclone_binary(&dir) {
            candidates.push(path);
        }
    }

    candidates.push(PathBuf::from(RCLONE_BINARY));

    #[cfg(windows)]
    {
        for base in [
            std::env::var_os("ProgramFiles").map(PathBuf::from),
            std::env::var_os("LOCALAPPDATA").map(|v| PathBuf::from(v).join("Programs")),
            std::env::var_os("USERPROFILE").map(|v| PathBuf::from(v).join("scoop\\shims")),
            Some(PathBuf::from("C:\\ProgramData\\chocolatey\\bin")),
        ]
        .into_iter()
        .flatten()
        {
            candidates.push(base.join("rclone").join(RCLONE_BINARY));
            candidates.push(base.join(RCLONE_BINARY));
        }
    }

    #[cfg(unix)]
    {
        for dir in [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/snap/bin",
        ] {
            candidates.push(PathBuf::from(dir).join(RCLONE_BINARY));
        }
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(PathBuf::from(home).join(".local/bin").join(RCLONE_BINARY));
        }
    }

    for candidate in candidates {
        let path = candidate.to_string_lossy().to_string();
        if let Some(version) = probe_rclone(&path).await {
            log::info!("Detected rclone at {path}");
            return Ok(Some(DetectedRclone { path, version }));
        }
    }

    Ok(None)
}

/// Runs `<path> version`, returning the version line when the binary works.
async fn probe_rclone(path: &str) -> Option<String> {
    let args = vec!["version".to_string()];
    let mut command = build_rclone_command(path, &args);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .ok()?
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(stdout.lines().next().unwrap_or("rclone").trim().to_string())
}

/// Creates (or updates) the rclone remote this app uploads through.
///
/// The remote has to exist even though every transfer passes an explicit
/// `--drive-service-account-file`: rclone resolves `remote:` from its own
/// config first.
#[tauri::command]
pub async fn configure_rclone_remote(
    app: AppHandle,
    rclone_path: String,
    remote_name: String,
    service_account_folder: String,
) -> Result<(), String> {
    crate::service::ensure_unlocked(&app)?;
    let service_account_file = pick_service_account_file(&service_account_folder)?
        .to_string_lossy()
        .to_string();

    // `config create` replaces a remote of the same name without a word, so a
    // personal OAuth remote called "gdrive" lost its token. Every upload
    // passes `--drive-service-account-file` itself, so an existing Drive
    // remote already works as it is and is left untouched.
    match existing_remote_type(&rclone_path, &remote_name).await? {
        Some(kind) if kind == "drive" => {
            log::info!("rclone remote {remote_name} already exists; leaving it as it is");
            return Ok(());
        }
        Some(kind) => {
            return Err(format!(
                "Your rclone config already has a remote called \"{remote_name}\" of type \"{kind}\". Choose another remote name in Preferences, for example \"gdexplorer\"."
            ))
        }
        None => {}
    }

    let create_args = vec![
        "config".to_string(),
        "create".to_string(),
        remote_name.clone(),
        "drive".to_string(),
        "service_account_file".to_string(),
        service_account_file.clone(),
        "scope".to_string(),
        "drive".to_string(),
        "--non-interactive".to_string(),
    ];

    let created = run_config_command(&rclone_path, &create_args).await?;
    if created.status.success() {
        return Ok(());
    }

    // `config create` fails when the remote already exists, which is the
    // common case on a second run - point it at the current credentials.
    let update_args = vec![
        "config".to_string(),
        "update".to_string(),
        remote_name,
        "service_account_file".to_string(),
        service_account_file,
        "--non-interactive".to_string(),
    ];

    let updated = run_config_command(&rclone_path, &update_args).await?;
    if updated.status.success() {
        return Ok(());
    }

    let detail = crate::upload::rclone::describe_command_failure(&updated);
    Err(if detail.is_empty() {
        "Failed to configure rclone remote.".to_string()
    } else {
        format!("Failed to configure rclone remote: {detail}")
    })
}

/// The type of the remote called `name` in the user's rclone config, if any.
async fn existing_remote_type(rclone_path: &str, name: &str) -> Result<Option<String>, String> {
    let args = vec!["config".to_string(), "dump".to_string()];
    let output = run_config_command(rclone_path, &args).await?;
    if !output.status.success() {
        // No config file yet reads as "no remotes".
        return Ok(None);
    }
    Ok(remote_type_in_dump(&output.stdout, name))
}

/// The `type` of `name` in the JSON `rclone config dump` prints.
fn remote_type_in_dump(dump: &[u8], name: &str) -> Option<String> {
    let remotes: serde_json::Value = serde_json::from_slice(dump).ok()?;
    let remote = remotes.get(name)?;
    Some(
        remote
            .get("type")
            .and_then(|kind| kind.as_str())
            .unwrap_or_default()
            .to_string(),
    )
}

async fn run_config_command(
    rclone_path: &str,
    args: &[String],
) -> Result<std::process::Output, String> {
    let mut command = build_rclone_command(rclone_path, args);
    tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .map_err(|_| "rclone config did not finish in time.".to_string())?
        .map_err(|e| format!("Failed to run rclone: {e}"))
}

fn pick_service_account_file(folder: &str) -> Result<PathBuf, String> {
    let entries = std::fs::read_dir(folder)
        .map_err(|e| format!("Failed to read service account folder: {e}"))?;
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
        return Ok(path);
    }

    Err("No service account JSON files found in the selected folder.".to_string())
}

/// Unzips the rclone download into `install_dir` and returns the binary it
/// contained.
///
/// Every release unzips into its own `rclone-vX.Y.Z-...` folder, and the
/// binary used to be found by walking the whole install folder, which on
/// Windows lists names alphabetically - so after an upgrade it kept returning
/// the old version. The binary is now taken from this archive's own entries,
/// and older release folders are removed where nothing holds them open.
fn extract_rclone(install_dir: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let zip_path = install_dir.join("rclone.zip");
    let mut zip_file =
        File::create(&zip_path).map_err(|e| format!("Failed to create rclone zip file: {e}"))?;
    zip_file
        .write_all(bytes)
        .map_err(|e| format!("Failed to write rclone zip file: {e}"))?;

    let file = File::open(&zip_path).map_err(|e| format!("Failed to open zip: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("Invalid zip archive: {e}"))?;

    let mut extracted_binary = None;
    let mut release_dirs = std::collections::HashSet::new();
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip entry: {e}"))?;
        let Some(name) = entry.enclosed_name() else {
            continue;
        };
        if let Some(std::path::Component::Normal(top)) = name.components().next() {
            release_dirs.insert(top.to_os_string());
        }
        let outpath = install_dir.join(name);
        if entry.is_dir() {
            std::fs::create_dir_all(&outpath)
                .map_err(|e| format!("Failed to create directory: {e}"))?;
        } else {
            if let Some(parent) = outpath.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create directory: {e}"))?;
            }
            let mut outfile =
                File::create(&outpath).map_err(|e| format!("Failed to write file: {e}"))?;
            let mut buffer = Vec::new();
            entry
                .read_to_end(&mut buffer)
                .map_err(|e| format!("Failed to read zip entry: {e}"))?;
            outfile
                .write_all(&buffer)
                .map_err(|e| format!("Failed to write zip entry: {e}"))?;
            if outpath
                .file_name()
                .is_some_and(|file| file.eq_ignore_ascii_case(RCLONE_BINARY))
            {
                extracted_binary = Some(outpath);
            }
        }
    }

    // The zip is only a staging file; leaving ~20 MB behind on every install
    // adds up.
    let _ = std::fs::remove_file(&zip_path);

    // Older releases: best effort, since a running rclone holds its folder.
    if let Ok(entries) = std::fs::read_dir(install_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let is_release = name.to_string_lossy().starts_with("rclone-v");
            if is_release && !release_dirs.contains(&name) && entry.path().is_dir() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    extracted_binary
        .or_else(|| find_rclone_binary(install_dir))
        .ok_or_else(|| format!("Failed to locate {RCLONE_BINARY} after extraction."))
}

fn find_rclone_binary(root: &Path) -> Option<PathBuf> {
    for entry in walkdir::WalkDir::new(root).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.file_name().eq_ignore_ascii_case(RCLONE_BINARY) {
            return Some(entry.into_path());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_remotes_type_from_the_config_dump() {
        let dump = br#"{"gdrive":{"type":"drive","token":"{}"},"photos":{"type":"s3"}}"#;
        assert_eq!(
            remote_type_in_dump(dump, "gdrive").as_deref(),
            Some("drive")
        );
        assert_eq!(remote_type_in_dump(dump, "photos").as_deref(), Some("s3"));
        assert_eq!(remote_type_in_dump(dump, "missing"), None);
        assert_eq!(remote_type_in_dump(b"{}", "gdrive"), None);
    }
}
