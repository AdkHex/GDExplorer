//! The one Drive API call rclone has no command for: what a file or folder is,
//! given only its ID - its name, whether it is a folder, and its size.
//!
//! A pasted link carries nothing but the ID. rclone can list a folder by ID,
//! but `lsjson --stat` of that root comes back with an empty name, so the
//! sidebar showed the bare ID of every pasted destination, and a "copy from
//! Drive link" would not know what to call the copy. This signs in as a
//! service account (the OAuth JWT-bearer flow, RS256 via ring) and asks Drive.

use base64::Engine as _;
use ring::rand::SystemRandom;
use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";
const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Deserialize)]
struct ServiceAccountKey {
    client_email: String,
    private_key: String,
    #[serde(default)]
    token_uri: Option<String>,
}

/// What Drive says an ID is.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveItem {
    pub id: String,
    pub name: String,
    pub is_folder: bool,
    /// Bytes, for a file. Drive does not total a folder.
    pub size: Option<u64>,
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The DER body of a PEM block such as the key in a service account file.
fn pem_to_der(pem: &str) -> Result<Vec<u8>, String> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|e| format!("The service account key is not valid: {e}"))
}

/// A signed JWT asking `token_uri` for a Drive token, valid for an hour from
/// `now` (Unix seconds).
fn signed_assertion(key: &ServiceAccountKey, now: u64) -> Result<String, String> {
    let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = serde_json::json!({
        "iss": key.client_email,
        "scope": DRIVE_SCOPE,
        "aud": key.token_uri.as_deref().unwrap_or(DEFAULT_TOKEN_URI),
        "iat": now,
        "exp": now + 3600,
    });
    let message = format!("{header}.{}", b64url(claims.to_string().as_bytes()));
    let der = pem_to_der(&key.private_key)?;
    let pair = RsaKeyPair::from_pkcs8(&der)
        .map_err(|e| format!("The service account key could not be used: {e}"))?;
    let mut signature = vec![0; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        message.as_bytes(),
        &mut signature,
    )
    .map_err(|_| "Could not sign in with the service account key.".to_string())?;
    Ok(format!("{message}.{}", b64url(&signature)))
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .connect_timeout(TIMEOUT)
        .build()
        .map_err(|e| format!("Could not reach Google Drive: {e}"))
}

/// Tokens by account, reused until shortly before they expire.
fn tokens() -> std::sync::MutexGuard<'static, HashMap<PathBuf, (String, Instant)>> {
    static TOKENS: std::sync::OnceLock<Mutex<HashMap<PathBuf, (String, Instant)>>> =
        std::sync::OnceLock::new();
    TOKENS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

async fn access_token(sa_path: &Path) -> Result<String, String> {
    if let Some((token, until)) = tokens().get(sa_path) {
        if Instant::now() < *until {
            return Ok(token.clone());
        }
    }
    let key: ServiceAccountKey = std::fs::read_to_string(sa_path)
        .map_err(|e| format!("Could not read the service account file: {e}"))
        .and_then(|text| {
            serde_json::from_str(&text)
                .map_err(|e| format!("The service account file is not valid: {e}"))
        })?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let assertion = signed_assertion(&key, now)?;
    // The assertion is base64url and dots only, so it needs no escaping.
    let body = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={assertion}"
    );

    #[derive(Deserialize)]
    struct TokenReply {
        access_token: String,
        #[serde(default)]
        expires_in: Option<u64>,
    }
    let response = client()?
        .post(key.token_uri.as_deref().unwrap_or(DEFAULT_TOKEN_URI))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| format!("Could not sign in to Google: {e}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let detail = response.text().await.unwrap_or_default();
        return Err(format!(
            "Google refused the service account ({status}): {}",
            detail.chars().take(300).collect::<String>()
        ));
    }
    let reply: TokenReply = response
        .json()
        .await
        .map_err(|e| format!("Could not read Google's sign-in reply: {e}"))?;
    let lifetime = Duration::from_secs(reply.expires_in.unwrap_or(3600).saturating_sub(300));
    tokens().insert(
        sa_path.to_path_buf(),
        (reply.access_token.clone(), Instant::now() + lifetime),
    );
    Ok(reply.access_token)
}

/// Looks up `id` as `sa_path`. `resource_key` is the key an older link-shared
/// item needs, from the link's `resourcekey=` parameter.
pub async fn get_item(
    sa_path: &Path,
    id: &str,
    resource_key: Option<&str>,
) -> Result<DriveItem, String> {
    if !valid_id(id) {
        return Err("That is not a Drive file or folder ID.".to_string());
    }
    let token = access_token(sa_path).await?;
    let url = format!(
        "https://www.googleapis.com/drive/v3/files/{id}?fields=id,name,mimeType,size&supportsAllDrives=true"
    );
    let mut request = client()?.get(url).bearer_auth(token);
    if let Some(key) = resource_key.filter(|key| !key.is_empty()) {
        request = request.header("X-Goog-Drive-Resource-Keys", format!("{id}/{key}"));
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("Could not reach Google Drive: {e}"))?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(
            "Drive cannot find it: the link is wrong, or it is not shared with your service accounts (share it with them, or set it to \"Anyone with the link\")."
                .to_string(),
        );
    }
    if !status.is_success() {
        let detail = response.text().await.unwrap_or_default();
        return Err(format!(
            "Drive refused the lookup ({status}): {}",
            detail.chars().take(300).collect::<String>()
        ));
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FileReply {
        id: String,
        name: String,
        mime_type: String,
        #[serde(default)]
        size: Option<String>,
    }
    let file: FileReply = response
        .json()
        .await
        .map_err(|e| format!("Could not read Drive's reply: {e}"))?;
    Ok(DriveItem {
        id: file.id,
        name: file.name,
        is_folder: file.mime_type == FOLDER_MIME,
        size: file.size.and_then(|size| size.parse().ok()),
    })
}

/// A Drive link (or bare ID) as the ID it names, whether the link says it is
/// a folder or a file (`None` when it does not say), and its resource key.
pub fn parse_link(text: &str) -> Option<(String, Option<bool>, Option<String>)> {
    let text = text.trim();
    let is_id = |s: &str| {
        s.len() >= 10
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if is_id(text) {
        return Some((text.to_string(), None, None));
    }
    let url = url::Url::parse(text).ok()?;
    let host = url.host_str()?;
    if !(host == "drive.google.com" || host == "docs.google.com") {
        return None;
    }
    let resource_key = url
        .query_pairs()
        .find(|(key, _)| key == "resourcekey")
        .map(|(_, value)| value.to_string());
    let segments: Vec<&str> = url.path_segments()?.collect();
    // .../folders/ID, .../file/d/ID/view, .../open?id=ID, .../uc?id=ID
    if let Some(at) = segments.iter().position(|s| *s == "folders") {
        let id = segments.get(at + 1)?;
        return is_id(id).then(|| (id.to_string(), Some(true), resource_key));
    }
    if let Some(at) = segments.iter().position(|s| *s == "d") {
        let id = segments.get(at + 1)?;
        let is_file = segments.contains(&"file");
        return is_id(id).then(|| (id.to_string(), is_file.then_some(false), resource_key));
    }
    let id = url
        .query_pairs()
        .find(|(key, _)| key == "id")
        .map(|(_, value)| value.to_string())?;
    is_id(&id).then_some((id, None, resource_key))
}

/// Name of the file a test upload creates, and removes again at once.
pub const TEST_FILE_NAME: &str = ".gdexplorer-account-check";

const TEST_FILE_BODY: &str =
    "GDExplorer checks whether this service account can upload. Safe to delete.\n";

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Google's error reply as Google's Go client prints it - `Error 403: User
/// rate limit exceeded., userRateLimitExceeded` - which is what rclone logs,
/// so one classifier reads both.
fn describe_refusal(status: reqwest::StatusCode, body: &str) -> String {
    #[derive(Deserialize)]
    struct Reply {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        #[serde(default)]
        message: String,
        #[serde(default)]
        errors: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        #[serde(default)]
        reason: String,
    }
    match serde_json::from_str::<Reply>(body) {
        Ok(reply) => {
            let reason = reply
                .error
                .errors
                .first()
                .map(|item| item.reason.as_str())
                .unwrap_or_default();
            format!(
                "Error {}: {}, {reason}",
                status.as_u16(),
                reply.error.message
            )
        }
        Err(_) => format!(
            "Error {}: {}",
            status.as_u16(),
            body.chars().take(300).collect::<String>()
        ),
    }
}

/// Uploads a tiny file into `folder_id` as `sa_path`, then deletes it: the
/// one sure way to learn whether Google lets the account upload right now. An
/// account at its daily limit is refused even this, while one that was only
/// caught by the project's request quota gets it through once the minute has
/// passed. `Err` carries Google's refusal (see `describe_refusal`) or why the
/// test could not run.
pub async fn test_upload(sa_path: &Path, folder_id: &str) -> Result<(), String> {
    if !valid_id(folder_id) {
        return Err("No Drive folder to test the upload in.".to_string());
    }
    let token = access_token(sa_path).await?;
    let boundary = "gdexplorer-account-check-boundary";
    let metadata = serde_json::json!({
        "name": TEST_FILE_NAME,
        "parents": [folder_id],
    });
    let body = format!(
        "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Type: text/plain\r\n\r\n{TEST_FILE_BODY}\r\n--{boundary}--\r\n"
    );
    let client = client()?;
    let response = client
        .post("https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart&supportsAllDrives=true&fields=id")
        .bearer_auth(&token)
        .header(
            "Content-Type",
            format!("multipart/related; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .map_err(|e| format!("Could not reach Google Drive: {e}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(describe_refusal(status, &text));
    }

    #[derive(Deserialize)]
    struct Created {
        id: String,
    }
    let Some(id) = serde_json::from_str::<Created>(&text)
        .ok()
        .map(|created| created.id)
        .filter(|id| valid_id(id))
    else {
        return Ok(());
    };
    remove_test_file(&client, &token, &id).await;
    Ok(())
}

/// Deletes the test file, or - where the account may only trash, as a shared
/// drive's content manager - moves it to the bin. Failing both is logged and
/// otherwise ignored: the test itself has already answered.
async fn remove_test_file(client: &reqwest::Client, token: &str, id: &str) {
    let url = format!("https://www.googleapis.com/drive/v3/files/{id}?supportsAllDrives=true");
    let deleted = client
        .delete(&url)
        .bearer_auth(token)
        .send()
        .await
        .is_ok_and(|response| response.status().is_success());
    if deleted {
        return;
    }
    let trashed = client
        .patch(&url)
        .bearer_auth(token)
        .json(&serde_json::json!({ "trashed": true }))
        .send()
        .await
        .is_ok_and(|response| response.status().is_success());
    if !trashed {
        log::warn!(target: "rclone", "sa.test_file_left id={id}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey, RSA_PKCS1_2048_8192_SHA256};

    /// A throwaway 2048-bit key from `openssl genpkey`, made for the test
    /// rather than kept in the repository: ring cannot generate RSA keys, and
    /// a private key in the tree trips secret scanners. None without openssl.
    fn throwaway_key() -> Option<String> {
        let output = std::process::Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).to_string())
    }

    #[test]
    fn the_sign_in_assertion_is_a_valid_rs256_jwt() {
        let Some(test_key) = throwaway_key() else {
            eprintln!("openssl not found; skipping");
            return;
        };
        let key = ServiceAccountKey {
            client_email: "uploader@example.iam.gserviceaccount.com".to_string(),
            private_key: test_key.clone(),
            token_uri: None,
        };
        let jwt = signed_assertion(&key, 1_700_000_000).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let decode = |s: &str| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(s)
                .unwrap()
        };
        let header: serde_json::Value = serde_json::from_slice(&decode(parts[0])).unwrap();
        assert_eq!(header["alg"], "RS256");
        let claims: serde_json::Value = serde_json::from_slice(&decode(parts[1])).unwrap();
        assert_eq!(claims["iss"], key.client_email);
        assert_eq!(claims["aud"], DEFAULT_TOKEN_URI);
        assert_eq!(claims["scope"], DRIVE_SCOPE);
        assert_eq!(claims["exp"], 1_700_003_600u64);

        let der = pem_to_der(&test_key).unwrap();
        let pair = RsaKeyPair::from_pkcs8(&der).unwrap();
        let public = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pair.public().as_ref());
        let signed = format!("{}.{}", parts[0], parts[1]);
        assert!(public.verify(signed.as_bytes(), &decode(parts[2])).is_ok());
    }

    #[test]
    fn reads_every_link_shape() {
        let id = "1AbCdEfGhIjKlMnOpQrStUvWxYz012345";
        assert_eq!(
            parse_link(&format!(
                "https://drive.google.com/drive/folders/{id}?usp=sharing"
            )),
            Some((id.to_string(), Some(true), None))
        );
        assert_eq!(
            parse_link(&format!(
                "https://drive.google.com/drive/u/1/folders/{id}?resourcekey=0-abc"
            )),
            Some((id.to_string(), Some(true), Some("0-abc".to_string())))
        );
        assert_eq!(
            parse_link(&format!(
                "https://drive.google.com/file/d/{id}/view?usp=drive_link"
            )),
            Some((id.to_string(), Some(false), None))
        );
        assert_eq!(
            parse_link(&format!("https://drive.google.com/open?id={id}")),
            Some((id.to_string(), None, None))
        );
        assert_eq!(parse_link(id), Some((id.to_string(), None, None)));
        assert_eq!(parse_link("https://example.com/folders/abc"), None);
        assert_eq!(parse_link("not a link"), None);
    }

    #[test]
    fn a_refusal_reads_the_way_rclone_logs_it() {
        let body = r#"{"error":{"code":403,"message":"User rate limit exceeded.","errors":[{"message":"User rate limit exceeded.","domain":"usageLimits","reason":"userRateLimitExceeded"}]}}"#;
        assert_eq!(
            describe_refusal(reqwest::StatusCode::FORBIDDEN, body),
            "Error 403: User rate limit exceeded., userRateLimitExceeded"
        );
        assert_eq!(
            describe_refusal(reqwest::StatusCode::BAD_GATEWAY, "<html>"),
            "Error 502: <html>"
        );
    }
}
