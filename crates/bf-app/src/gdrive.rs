//! Google Drive pull: every few minutes (while a bucket is open) new or
//! modified Drive files that match the filters are downloaded and queued as
//! uploads into this bucket. Optionally the Drive copy is moved to the Drive
//! trash once its upload has completed.
//!
//! Auth is the OAuth "installed app" flow with PKCE and a loopback redirect,
//! using the owner's own Google Cloud OAuth client (Desktop type). The
//! refresh token and settings live in secure storage, per bucket, so a wipe
//! erases them.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use futures::StreamExt;
use parking_lot::{Mutex, RwLock};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use bf_core::{AppFailure, AppResult, log_warn};
use bf_data::local::app_db::TransferRow;
use bf_data::secure::VaultStateStore;

use crate::encryption::EncryptionEngine;
use crate::prefs::PrefStore;
use crate::upload::{UploadRequest, UploadService};
use crate::{SharedNotifier, now_ms};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
/// Full Drive scope: reading files the app didn't create, and trashing them.
const SCOPE: &str = "https://www.googleapis.com/auth/drive";
pub const INTERVAL_OPTIONS: [u64; 5] = [1, 5, 15, 30, 60];
const GROUP: &str = "gdrive:";
/// Uploads of files that were already in the Drive trash.
const TRASH_GROUP: &str = "gdrive-trash:";

/// Where in the Drive to look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    #[default]
    Drive,
    Trash,
    Both,
}

impl Source {
    pub const ALL: [(Source, &'static str); 3] = [(Source::Drive, "Drive"), (Source::Trash, "Trash"), (Source::Both, "Drive and trash")];

    fn query(self) -> &'static str {
        match self {
            Source::Drive => " and trashed = false",
            Source::Trash => " and trashed = true",
            Source::Both => "",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriveConfig {
    pub enabled: bool,
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: Option<String>,
    /// Folder ID or folder URL; empty = anywhere in the Drive.
    pub folder: String,
    pub source: Source,
    pub name_prefix: String,
    /// Comma-separated extensions (`jpg, pdf`); empty = all.
    pub extensions: String,
    /// Bucket prefix the files land under.
    pub remote_prefix: String,
    pub interval_minutes: u64,
    pub delete_after_fetch: bool,
    /// Newest Drive `modifiedTime` handled (RFC 3339, compares as text).
    pub cursor: Option<String>,
    /// File id → `modifiedTime` already pulled at `cursor` (dedupe on ties).
    pub seen: HashMap<String, String>,
}

impl Default for DriveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            client_id: String::new(),
            client_secret: String::new(),
            refresh_token: None,
            folder: String::new(),
            source: Source::Drive,
            name_prefix: String::new(),
            extensions: String::new(),
            remote_prefix: "gdrive/".into(),
            interval_minutes: 5,
            delete_after_fetch: false,
            cursor: None,
            seen: HashMap::new(),
        }
    }
}

/// ByteFlow's own OAuth client, compiled in by scripts/build.ps1 (from the
/// git-ignored `.google-oauth`). A desktop client's secret isn't confidential.
pub const BUILTIN_CLIENT: Option<(&str, &str)> = match (option_env!("BYTEFLOW_GOOGLE_CLIENT_ID"), option_env!("BYTEFLOW_GOOGLE_CLIENT_SECRET")) {
    (Some(id), Some(secret)) => Some((id, secret)),
    _ => None,
};

impl DriveConfig {
    pub fn connected(&self) -> bool {
        self.refresh_token.is_some()
    }

    /// The user's own client if they entered one, else the built-in one.
    /// Refresh tokens are tied to the client that issued them, so this must
    /// stay the same between `connect` and later refreshes.
    fn client(&self) -> Option<(String, String)> {
        let id = self.client_id.trim();
        if !id.is_empty() {
            return Some((id.to_string(), self.client_secret.trim().to_string()));
        }
        BUILTIN_CLIENT.map(|(i, s)| (i.to_string(), s.to_string()))
    }

    fn filters_differ(&self, o: &Self) -> bool {
        self.folder != o.folder || self.source != o.source || self.name_prefix != o.name_prefix || self.extensions != o.extensions
    }

    /// Native Google Docs/Sheets/… have no bytes to download (they'd need an
    /// export), so they're never pulled.
    pub fn wanted(&self, name: &str, mime: &str) -> bool {
        if mime.starts_with("application/vnd.google-apps.") || !name.starts_with(self.name_prefix.trim()) {
            return false;
        }
        let exts: Vec<String> = self
            .extensions
            .split([',', ';', ' '])
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        exts.is_empty() || exts.contains(&ext)
    }
}

/// A folder ID, or the ID out of a `…/folders/<id>` URL. Only ID characters
/// pass, since it goes into the Drive query.
pub fn folder_id(s: &str) -> AppResult<Option<String>> {
    let s = s.trim();
    let id = s.split_once("/folders/").map_or(s, |(_, rest)| rest.split(['?', '/', '#']).next().unwrap_or(""));
    if id.is_empty() {
        return Ok(None);
    }
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(AppFailure::unknown("That doesn't look like a Drive folder ID or link."));
    }
    Ok(Some(id.to_string()))
}

#[derive(Debug, Clone, Default)]
pub struct DriveStatus {
    pub busy: bool,
    pub last_check_ms: Option<i64>,
    pub last_error: Option<String>,
    /// Files queued from Drive since the bucket was opened.
    pub pulled: usize,
}

#[derive(Deserialize)]
struct DriveFile {
    id: String,
    name: String,
    #[serde(rename = "mimeType")]
    mime: String,
    #[serde(rename = "modifiedTime")]
    modified: String,
    #[serde(default)]
    trashed: bool,
}

#[derive(Deserialize)]
struct FileList {
    #[serde(default)]
    files: Vec<DriveFile>,
    #[serde(rename = "nextPageToken")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
}

fn enc(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect::<Vec<_>>().join("&")
}

fn net(e: reqwest::Error) -> AppFailure {
    if e.is_timeout() { AppFailure::timeout("Google Drive timed out") } else { AppFailure::network("Google Drive is unreachable") }
}

async fn check(resp: reqwest::Response, what: &str) -> AppResult<reqwest::Response> {
    let st = resp.status();
    if st.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    log_warn!("gdrive {what}: HTTP {} {}", st.as_u16(), body.chars().take(300).collect::<String>());
    Err(match st.as_u16() {
        400 | 401 => AppFailure::permission(format!("Google Drive refused the request ({what}). Reconnect the account.")),
        403 => AppFailure::permission(format!("Google Drive denied access ({what}).")),
        404 => AppFailure::not_found(format!("Google Drive: not found ({what}).")),
        _ => AppFailure::network(format!("Google Drive error {} ({what}).", st.as_u16())),
    })
}

pub struct DriveService {
    vault: Arc<VaultStateStore>,
    key: String,
    uploads: Arc<UploadService>,
    prefs: Arc<PrefStore>,
    enc: Arc<EncryptionEngine>,
    temp: PathBuf,
    notifier: SharedNotifier,
    cfg: RwLock<DriveConfig>,
    token: Mutex<Option<(String, Instant)>>,
    status: RwLock<DriveStatus>,
    poll_lock: tokio::sync::Mutex<()>,
    wake: tokio::sync::Notify,
}

impl DriveService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        vault: Arc<VaultStateStore>,
        bucket_id: &str,
        uploads: Arc<UploadService>,
        prefs: Arc<PrefStore>,
        enc: Arc<EncryptionEngine>,
        temp: PathBuf,
        notifier: SharedNotifier,
    ) -> Arc<Self> {
        let key = format!("gdrive_{bucket_id}");
        let cfg = vault.pref(&key).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Arc::new(Self {
            vault,
            key,
            uploads,
            prefs,
            enc,
            temp,
            notifier,
            cfg: RwLock::new(cfg),
            token: Mutex::new(None),
            status: RwLock::new(DriveStatus::default()),
            poll_lock: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
        })
    }

    pub fn config(&self) -> DriveConfig {
        self.cfg.read().clone()
    }
    pub fn status(&self) -> DriveStatus {
        self.status.read().clone()
    }

    /// Mutate and persist. Changing a filter starts over (everything that
    /// now matches is pulled).
    pub fn update(&self, f: impl FnOnce(&mut DriveConfig)) -> AppResult<()> {
        let mut c = self.config();
        let old = c.clone();
        f(&mut c);
        if c.filters_differ(&old) {
            c.cursor = None;
            c.seen.clear();
        }
        let json = serde_json::to_string(&c).map_err(|_| AppFailure::unknown("drive settings"))?;
        self.vault.set_pref(&self.key, Some(&json))?;
        *self.cfg.write() = c;
        self.wake.notify_one();
        self.notifier.changed();
        Ok(())
    }

    pub fn disconnect(&self) -> AppResult<()> {
        *self.token.lock() = None;
        self.update(|c| {
            c.refresh_token = None;
            c.enabled = false;
        })
    }

    /// Background loop for the session's lifetime.
    pub fn start(self: &Arc<Self>, cancel: CancellationToken) {
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let cfg = me.config();
                if cfg.enabled && cfg.connected() {
                    let _ = me.poll().await;
                }
                let wait = Duration::from_secs(cfg.interval_minutes.max(1) * 60);
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(wait) => {}
                    _ = me.wake.notified() => {}
                }
            }
        });
    }

    // ------------------------------------------------------------- auth --

    /// Sign in: `open` gets the consent URL to show in the browser; Google
    /// redirects back to a one-shot listener on 127.0.0.1.
    pub async fn connect(&self, open: impl FnOnce(&str) + Send) -> AppResult<()> {
        let cfg = self.config();
        let (id, secret) = cfg.client().ok_or_else(|| AppFailure::unknown("Enter your OAuth client ID first."))?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| AppFailure::io("sign-in listener", e))?;
        let port = listener.local_addr().map_err(|e| AppFailure::io("sign-in listener", e))?.port();
        let redirect = format!("http://127.0.0.1:{port}");
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let verifier = b64.encode(rand::random::<[u8; 32]>());
        let challenge = b64.encode(Sha256::digest(verifier.as_bytes()));
        let state = crate::new_id();
        let url = format!(
            "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={challenge}&code_challenge_method=S256&access_type=offline&prompt=consent&state={state}",
            enc(&id),
            enc(&redirect),
            enc(SCOPE)
        );
        open(&url);
        let code = tokio::time::timeout(Duration::from_secs(300), accept_code(&listener, &state))
            .await
            .map_err(|_| AppFailure::timeout("Google sign-in timed out."))??;
        let body = form(&[
            ("code", &code),
            ("client_id", &id),
            ("client_secret", &secret),
            ("redirect_uri", &redirect),
            ("grant_type", "authorization_code"),
            ("code_verifier", &verifier),
        ]);
        let t: TokenResponse = self.token_request(body).await?;
        let refresh = t.refresh_token.ok_or_else(|| AppFailure::unknown("Google didn't return a refresh token."))?;
        *self.token.lock() = Some((t.access_token, Instant::now() + Duration::from_secs(t.expires_in.saturating_sub(60))));
        self.update(|c| c.refresh_token = Some(refresh))
    }

    async fn token_request(&self, body: String) -> AppResult<TokenResponse> {
        let resp = crate::update::client(Duration::from_secs(30))?
            .post(TOKEN_URL)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(net)?;
        let bytes = check(resp, "sign-in").await?.bytes().await.map_err(net)?;
        serde_json::from_slice(&bytes).map_err(|_| AppFailure::unknown("Google sign-in: unreadable reply"))
    }

    async fn access_token(&self) -> AppResult<String> {
        if let Some((t, exp)) = self.token.lock().as_ref()
            && Instant::now() < *exp
        {
            return Ok(t.clone());
        }
        let cfg = self.config();
        let (id, secret) = cfg.client().ok_or_else(|| AppFailure::permission("Google Drive isn't connected."))?;
        let rt = cfg.refresh_token.ok_or_else(|| AppFailure::permission("Google Drive isn't connected."))?;
        let body = form(&[
            ("refresh_token", &rt),
            ("client_id", &id),
            ("client_secret", &secret),
            ("grant_type", "refresh_token"),
        ]);
        let t = self.token_request(body).await?;
        *self.token.lock() = Some((t.access_token.clone(), Instant::now() + Duration::from_secs(t.expires_in.saturating_sub(60))));
        Ok(t.access_token)
    }

    // ------------------------------------------------------------- pull --

    /// One pass. Returns how many files were queued.
    pub async fn poll(&self) -> AppResult<usize> {
        let _g = self.poll_lock.lock().await;
        self.status.write().busy = true;
        self.notifier.changed();
        let r = self.poll_inner().await;
        {
            let mut st = self.status.write();
            st.busy = false;
            st.last_check_ms = Some(now_ms());
            match &r {
                Ok(n) => {
                    st.pulled += n;
                    st.last_error = None;
                }
                Err(e) => st.last_error = Some(bf_core::failures_ui::message_for(e)),
            }
        }
        self.notifier.changed();
        r
    }

    async fn poll_inner(&self) -> AppResult<usize> {
        let cfg = self.config();
        let token = self.access_token().await?;
        let http = crate::update::client(Duration::from_secs(60))?;
        let mut q = format!("mimeType != 'application/vnd.google-apps.folder'{}", cfg.source.query());
        if let Some(f) = folder_id(&cfg.folder)? {
            q += &format!(" and '{f}' in parents");
        }
        if let Some(c) = &cfg.cursor {
            // `>=`: files sharing the cursor's timestamp are deduped by `seen`.
            q += &format!(" and modifiedTime >= '{c}'");
        }
        let mut files = vec![];
        let mut page: Option<String> = None;
        loop {
            let mut url = format!(
                "{FILES_URL}?q={}&fields={}&pageSize=1000&orderBy=modifiedTime&spaces=drive",
                enc(&q),
                enc("nextPageToken,files(id,name,mimeType,modifiedTime,trashed)")
            );
            if let Some(p) = &page {
                url += &format!("&pageToken={}", enc(p));
            }
            let resp = http.get(&url).bearer_auth(&token).send().await.map_err(net)?;
            let bytes = check(resp, "list files").await?.bytes().await.map_err(net)?;
            let list: FileList = serde_json::from_slice(&bytes).map_err(|_| AppFailure::unknown("Google Drive: unreadable file list"))?;
            files.extend(list.files);
            match list.next {
                Some(n) => page = Some(n),
                None => break,
            }
        }
        files.sort_by(|a, b| a.modified.cmp(&b.modified));

        let encrypt = self.prefs.get().encrypt_new_uploads && self.enc.has_key();
        let prefix = crate::sync::normalize_prefix(&cfg.remote_prefix);
        let mut queued = 0;
        let mut result = Ok(());
        for f in files {
            let done = self.cfg.read().seen.get(&f.id) == Some(&f.modified);
            if !done && cfg.wanted(&f.name, &f.mime) {
                if let Err(e) = self.pull_one(&http, &token, &f, &prefix, encrypt).await {
                    result = Err(e);
                    break;
                }
                queued += 1;
            }
            self.advance(&f);
        }
        self.persist();
        result.map(|_| queued)
    }

    async fn pull_one(&self, http: &reqwest::Client, token: &str, f: &DriveFile, prefix: &str, encrypt: bool) -> AppResult<()> {
        let local = self.temp.join(&f.id);
        let resp = http.get(format!("{FILES_URL}/{}?alt=media", enc(&f.id))).bearer_auth(token).send().await.map_err(net)?;
        let resp = check(resp, "download").await?;
        let mut file = tokio::fs::File::create(&local).await.map_err(|e| AppFailure::io("save Drive file", e))?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(net)?;
            file.write_all(&chunk).await.map_err(|e| AppFailure::io("save Drive file", e))?;
        }
        file.flush().await.map_err(|e| AppFailure::io("save Drive file", e))?;
        drop(file);
        // Drive allows "/" in names; keys don't get surprise folders.
        let name = f.name.replace(['/', '\\'], "_");
        let req = UploadRequest { local_path: local, remote_key: format!("{prefix}{name}"), delete_source: false, group_id: Some(format!("{}{}", if f.trashed { TRASH_GROUP } else { GROUP }, f.id)) };
        let rep = self.uploads.enqueue(vec![req], encrypt).await;
        match rep.failures.into_iter().next() {
            Some((_, msg)) => Err(AppFailure::unknown(msg)),
            None => Ok(()),
        }
    }

    /// Move the cursor past `f` and forget entries older than the cursor
    /// (the next listing can't return them).
    fn advance(&self, f: &DriveFile) {
        let mut c = self.cfg.write();
        if c.cursor.as_deref() != Some(f.modified.as_str()) {
            c.cursor = Some(f.modified.clone());
            let cur = f.modified.clone();
            c.seen.retain(|_, m| *m >= cur);
        }
        c.seen.insert(f.id.clone(), f.modified.clone());
    }

    fn persist(&self) {
        let json = serde_json::to_string(&*self.cfg.read()).unwrap_or_default();
        if let Err(e) = self.vault.set_pref(&self.key, Some(&json)) {
            log_warn!("gdrive state: {}", e.developer_message());
        }
    }

    /// Transfer hook: the upload landed in R2, so the downloaded copy goes,
    /// and with "delete after fetch" the Drive file goes to the Drive trash
    /// (or, if it was already there, is deleted for good).
    pub async fn on_upload_completed(&self, row: &TransferRow) {
        let g = row.group_id.as_deref().unwrap_or("");
        let (id, in_trash) = match (g.strip_prefix(GROUP), g.strip_prefix(TRASH_GROUP)) {
            (Some(id), _) => (id, false),
            (_, Some(id)) => (id, true),
            _ => return,
        };
        let _ = tokio::fs::remove_file(self.temp.join(id)).await;
        if !self.config().delete_after_fetch {
            return;
        }
        if let Err(e) = self.remove(id, in_trash).await {
            self.status.write().last_error = Some(format!("Couldn't remove a file from Drive: {}", bf_core::failures_ui::message_for(&e)));
            self.notifier.changed();
        }
    }

    async fn remove(&self, id: &str, permanently: bool) -> AppResult<()> {
        let token = self.access_token().await?;
        let http = crate::update::client(Duration::from_secs(30))?;
        let url = format!("{FILES_URL}/{}", enc(id));
        let req = if permanently {
            http.delete(url)
        } else {
            http.patch(url).header(reqwest::header::CONTENT_TYPE, "application/json").body(r#"{"trashed":true}"#)
        };
        let resp = req.bearer_auth(token).send().await.map_err(net)?;
        check(resp, if permanently { "delete" } else { "trash" }).await.map(|_| ())
    }
}

/// Wait for Google's redirect and pull the code out of it.
async fn accept_code(listener: &tokio::net::TcpListener, state: &str) -> AppResult<String> {
    loop {
        let (mut sock, _) = listener.accept().await.map_err(|e| AppFailure::io("sign-in listener", e))?;
        let mut buf = vec![0u8; 8192];
        let mut n = 0;
        while n < buf.len() {
            match sock.read(&mut buf[n..]).await {
                Ok(0) | Err(_) => break,
                Ok(k) => n += k,
            }
            if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let req = String::from_utf8_lossy(&buf[..n]);
        let target = req.lines().next().and_then(|l| l.split(' ').nth(1)).unwrap_or("");
        let params = parse_query(target);
        if params.get("state").map(String::as_str) != Some(state) {
            // A favicon request or a stray connection.
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            continue;
        }
        let ok = params.contains_key("code");
        let msg = if ok { "ByteFlow is connected to Google Drive. You can close this tab." } else { "Google sign-in was cancelled. You can close this tab." };
        let page = format!("<!doctype html><meta charset=utf-8><title>ByteFlow</title><p style=\"font:16px sans-serif;margin:3em\">{msg}</p>");
        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
        let _ = sock.write_all(resp.as_bytes()).await;
        return params.get("code").cloned().ok_or_else(|| AppFailure::permission("Google sign-in was cancelled."));
    }
}

fn parse_query(target: &str) -> HashMap<String, String> {
    let q = target.split_once('?').map_or("", |(_, q)| q);
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), percent_decode_str(&v.replace('+', " ")).decode_utf8_lossy().into_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_client_wins_over_builtin() {
        let own = DriveConfig { client_id: " me.apps ".into(), client_secret: "s".into(), ..Default::default() };
        assert_eq!(own.client(), Some(("me.apps".into(), "s".into())));
        let none = DriveConfig::default();
        assert_eq!(none.client(), BUILTIN_CLIENT.map(|(i, s)| (i.to_string(), s.to_string())));
    }

    #[test]
    fn filters() {
        let c = DriveConfig { name_prefix: "scan_".into(), extensions: ".PDF, jpg".into(), ..Default::default() };
        assert!(c.wanted("scan_1.pdf", "application/pdf"));
        assert!(c.wanted("scan_2.JPG", "image/jpeg"));
        assert!(!c.wanted("scan_3.png", "image/png"));
        assert!(!c.wanted("other.pdf", "application/pdf"));
        assert!(!c.wanted("scan_doc", "application/vnd.google-apps.document"));
        assert_eq!(Source::Trash.query(), " and trashed = true");
        let all = DriveConfig::default();
        assert!(all.wanted("anything", "application/octet-stream"));
    }

    #[test]
    fn folder_ids() {
        assert_eq!(folder_id("").unwrap(), None);
        assert_eq!(folder_id(" 1AbC-d_9 ").unwrap().as_deref(), Some("1AbC-d_9"));
        assert_eq!(folder_id("https://drive.google.com/drive/folders/1AbC?usp=sharing").unwrap().as_deref(), Some("1AbC"));
        assert!(folder_id("x' or name contains 'y").is_err());
    }

    #[test]
    fn redirect_query() {
        let p = parse_query("/?state=abc&code=4%2F0Ab-x&scope=a+b");
        assert_eq!(p["code"], "4/0Ab-x");
        assert_eq!(p["state"], "abc");
        assert_eq!(p["scope"], "a b");
    }
}
