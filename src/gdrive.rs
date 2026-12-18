//! Native Google Drive sync — no external tools.
//!
//! OAuth2 installed-app flow with a loopback redirect (Google's
//! recommended pattern for desktop apps): the sign-in button opens the
//! system browser on Google's own consent page, a temporary listener on
//! 127.0.0.1 catches the redirect, and the resulting tokens live in
//! `gdrive-token.json` next to the executable — portable, so the whole
//! app folder can be copied between machines. Token refresh is silent
//! and automatic; the browser only ever appears once.
//!
//! Drive access uses the `drive.file` scope: the app can only see
//! files it created itself, which is exactly the backup tree it writes.
//! API calls are plain REST over `ureq` (sync, no tokio) on worker
//! threads, matching the rest of the codebase.
//!
//! Uploads go through the resumable-upload endpoint as a single PUT —
//! save files are small enough that chunked resume logic would be dead
//! code — with one full retry on transport failure. Mirror semantics
//! match the old rclone invocation: remote extras are moved into a
//! `<cloud-path>-archive` sibling instead of being destroyed.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use md5::Digest;
use serde::{Deserialize, Serialize};

use crate::paths::normalize;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const API: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD_API: &str = "https://www.googleapis.com/upload/drive/v3";
const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// `CREATE_NO_WINDOW` — avoids a console window flash on Windows.
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Percent-encode per RFC 3986 (unreserved characters pass through).
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// OAuth tokens plus the account label, persisted as JSON.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds when `access_token` stops being valid.
    pub expires_at: i64,
    /// Google account email — display only.
    #[serde(default)]
    pub email: String,
}

/// Where the token file lives: next to the executable (portable, same
/// philosophy as `config.yaml`).
pub fn token_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("gdrive-token.json")))
        .unwrap_or_else(|| PathBuf::from("gdrive-token.json"))
}

/// Tokens saved by a previous sign-in, if any. Used by the UI to show
/// the signed-in account without network calls.
pub fn saved_tokens() -> Option<Tokens> {
    let text = std::fs::read_to_string(token_path()).ok()?;
    let t: Tokens = serde_json::from_str(&text).ok()?;
    if t.refresh_token.is_empty() {
        return None;
    }
    Some(t)
}

fn save_tokens(tokens: &Tokens) -> Result<(), String> {
    let path = token_path();
    let text = serde_json::to_string_pretty(tokens).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

/// Drop the stored tokens — the next sync requires a fresh sign-in.
pub fn sign_out() {
    let _ = std::fs::remove_file(token_path());
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Open `url` in the system browser. Goes through ShellExecuteW (via
/// the `webbrowser` crate) rather than `cmd /c start` — cmd re-parses
/// the command line and the OAuth URL's `&` parameter separators are
/// cmd command separators too, so the browser would receive only the
/// fragment before the first `&` (Google then rejects the request with
/// "required parameter is missing: response_type").
fn open_browser(url: &str) {
    if webbrowser::open(url).is_ok() {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // rundll32 takes the URL as-is — no cmd metacharacter reparsing.
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
}

/// Parse `code` / `error` out of the loopback redirect's query string.
fn parse_redirect_query(query: &str) -> Result<String, String> {
    let mut code = None;
    let mut error = None;
    for pair in query.split('&') {
        if let Some(v) = pair.strip_prefix("code=") {
            code = Some(percent_decode(v));
        } else if let Some(v) = pair.strip_prefix("error=") {
            error = Some(percent_decode(v));
        }
    }
    if let Some(e) = error {
        return Err(format!("Google sign-in denied: {e}"));
    }
    code.ok_or_else(|| "redirect carried no authorization code".to_string())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Full blocking sign-in: open the browser on Google's consent page,
/// catch the loopback redirect, exchange the code for tokens, fetch the
/// account email, persist everything. Returns the tokens on success.
pub fn sign_in(client_id: &str, client_secret: &str) -> Result<Tokens, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("cannot open loopback listener: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}");

    let auth_url = format!(
        "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent",
        enc(client_id),
        enc(&redirect_uri),
        enc(SCOPE),
    );
    open_browser(&auth_url);

    // Wait for the browser redirect — non-blocking accept with a
    // deadline so a user who closes the tab doesn't hang the worker.
    listener
        .set_nonblocking(true)
        .map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() > deadline {
                    return Err("sign-in timed out — no response from the browser".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(format!("loopback listener failed: {e}")),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;

    // The first line carries everything: `GET /?code=…&scope=… HTTP/1.1`.
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(2).any(|w| w == b"\r\n") || buf.len() > 8192 {
                    break;
                }
            }
            Err(e) => return Err(format!("failed reading redirect: {e}")),
        }
    }
    let request = String::from_utf8_lossy(&buf);
    let line = request.lines().next().unwrap_or_default();
    let path = line.split_whitespace().nth(1).unwrap_or_default();
    let query = path.split('?').nth(1).unwrap_or_default();
    let result = parse_redirect_query(query);

    // Answer the browser either way so the tab isn't left hanging.
    let (html_en, html_ar) = if result.is_ok() {
        ("Sign-in successful", "تم تسجيل الدخول بنجاح")
    } else {
        ("Sign-in failed", "فشل تسجيل الدخول")
    };
    let body = format!(
        "<!doctype html><meta charset=utf-8><body style=\"font-family:sans-serif;text-align:center;padding-top:4em\">\
         <h2>{html_en}</h2><h2 dir=rtl>{html_ar}</h2><p>You can close this tab / يمكنك إغلاق هذا التبويب</p></body>"
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    drop(stream);

    let code = result?;

    // Exchange the authorization code for tokens.
    let form = format!(
        "client_id={}&client_secret={}&code={}&grant_type=authorization_code&redirect_uri={}",
        enc(client_id),
        enc(client_secret),
        enc(&code),
        enc(&redirect_uri),
    );
    let resp = ureq::post(TOKEN_URL)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .timeout(std::time::Duration::from_secs(30))
        .send_string(&form)
        .map_err(|e| format!("token exchange failed: {}", err_body(e)))?;
    let json: serde_json::Value = resp.into_json().map_err(|e| e.to_string())?;
    let access_token = json["access_token"]
        .as_str()
        .ok_or("token response carried no access_token")?
        .to_string();
    let refresh_token = json["refresh_token"]
        .as_str()
        .ok_or("token response carried no refresh_token (try signing in again)")?
        .to_string();
    let expires_in = json["expires_in"].as_i64().unwrap_or(3600);

    let mut tokens = Tokens {
        access_token,
        refresh_token,
        expires_at: now_unix() + expires_in,
        email: String::new(),
    };

    // Label the account — failure is non-fatal, tokens are what matter.
    if let Ok(resp) = ureq::get(&format!("{API}/about?fields=user"))
        .set("Authorization", &format!("Bearer {}", tokens.access_token))
        .timeout(std::time::Duration::from_secs(15))
        .call()
        && let Ok(about) = resp.into_json::<serde_json::Value>()
    {
        tokens.email = about["user"]["emailAddress"]
            .as_str()
            .unwrap_or("")
            .to_string();
    }

    save_tokens(&tokens)?;
    Ok(tokens)
}

/// Extract Google's error message out of a failed ureq call.
fn err_body(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
                let msg = json["error"]["message"].as_str().unwrap_or("");
                if !msg.is_empty() {
                    return format!("HTTP {code}: {msg}");
                }
                let desc = json["error_description"].as_str().unwrap_or("");
                if !desc.is_empty() {
                    return format!("HTTP {code}: {desc}");
                }
            }
            format!("HTTP {code}")
        }
        ureq::Error::Transport(t) => format!("network: {t}"),
    }
}

/// One Drive file/folder as the tree builder needs it.
#[derive(Clone, Debug)]
struct Entry {
    id: String,
    name: String,
    is_folder: bool,
    md5: String,
    size: u64,
    parents: Vec<String>,
}

/// In-memory mirror of everything the app can see in Drive (with the
/// `drive.file` scope that's exactly what the app itself created).
struct Tree {
    by_id: HashMap<String, Entry>,
    children: HashMap<String, Vec<String>>,
}

impl Tree {
    /// Key on the literal `"root"` alias rather than the drive root's
    /// canonical id: with the `drive.file` scope the app cannot even
    /// READ the root folder (`GET files/root` is a 404), so the real
    /// id is unknowable — and unneeded. Creation accepts the `"root"`
    /// alias as a parent, and every parent reference pointing outside
    /// the app's own visible tree is, by definition, the drive root —
    /// so normalizing those references to the alias keeps one
    /// consistent key space.
    const ROOT_KEY: &'static str = "root";

    fn build(entries: Vec<Entry>) -> Self {
        let ids: std::collections::HashSet<String> =
            entries.iter().map(|e| e.id.clone()).collect();
        let mut by_id = HashMap::new();
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        for mut e in entries {
            for p in &mut e.parents {
                if !ids.contains(p) {
                    *p = Self::ROOT_KEY.to_string();
                }
            }
            for p in &e.parents {
                children.entry(p.clone()).or_default().push(e.id.clone());
            }
            by_id.insert(e.id.clone(), e);
        }
        Self { by_id, children }
    }

    fn child_named(&self, parent: &str, name: &str, want_folder: bool) -> Option<&Entry> {
        self.children.get(parent)?.iter().find_map(|id| {
            let e = self.by_id.get(id)?;
            (e.name == name && e.is_folder == want_folder).then_some(e)
        })
    }

    fn insert(&mut self, e: Entry) {
        for p in &e.parents {
            self.children.entry(p.clone()).or_default().push(e.id.clone());
        }
        self.by_id.insert(e.id.clone(), e);
    }

    /// Every file under `root_id`, as `(relative/path, entry)` pairs —
    /// `/`-separated, folders recursed into.
    fn collect_files(&self, root_id: &str) -> Vec<(String, &Entry)> {
        let mut out = Vec::new();
        let mut stack = vec![(root_id.to_string(), String::new())];
        while let Some((id, prefix)) = stack.pop() {
            let Some(kids) = self.children.get(&id) else {
                continue;
            };
            for kid in kids {
                let Some(e) = self.by_id.get(kid) else {
                    continue;
                };
                let rel = if prefix.is_empty() {
                    e.name.clone()
                } else {
                    format!("{prefix}/{}", e.name)
                };
                if e.is_folder {
                    stack.push((e.id.clone(), rel));
                } else {
                    out.push((rel, e));
                }
            }
        }
        out
    }
}

/// Authenticated Drive client. Cloneable — parallel upload workers each
/// hold a copy and refresh tokens independently (they share the same
/// refresh token, so any worker's refresh is valid for all). The agent
/// is a connection pool: TLS handshakes to Google cost hundreds of
/// milliseconds each, and reusing connections is the difference between
/// trickle and throughput on small files.
#[derive(Clone)]
pub struct GDrive {
    client_id: String,
    client_secret: String,
    tokens: Tokens,
    agent: ureq::Agent,
}

/// Summary of one mirror-upload run, for the status line.
pub struct SyncStats {
    pub uploaded: usize,
    pub archived: usize,
    pub skipped: usize,
    pub bytes: u64,
}

/// Structured progress report — counts plus a preformatted throughput.
/// The UI decides the rendering (ring, label, ...); numbers carry no
/// locale because digits read the same in both app languages.
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub speed: String,
}

impl GDrive {
    /// Build a client from saved tokens. `None` when the user has
    /// never signed in (or signed out).
    pub fn load(client_id: &str, client_secret: &str) -> Option<Self> {
        let tokens = saved_tokens()?;
        Some(Self {
            client_id: client_id.trim().to_string(),
            client_secret: client_secret.trim().to_string(),
            tokens,
            agent: ureq::AgentBuilder::new().build(),
        })
    }

    /// A usable access token, refreshing first when expired-ish.
    fn access_token(&mut self) -> Result<String, String> {
        if now_unix() < self.tokens.expires_at - 120 {
            return Ok(self.tokens.access_token.clone());
        }
        let form = format!(
            "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
            enc(&self.client_id),
            enc(&self.client_secret),
            enc(&self.tokens.refresh_token),
        );
        let resp = self.agent.post(TOKEN_URL)
            .set("Content-Type", "application/x-www-form-urlencoded")
            .timeout(std::time::Duration::from_secs(30))
            .send_string(&form)
            .map_err(|e| format!("token refresh failed (sign in again?): {}", err_body(e)))?;
        let json: serde_json::Value = resp.into_json().map_err(|e| e.to_string())?;
        let access = json["access_token"]
            .as_str()
            .ok_or("refresh response carried no access_token")?
            .to_string();
        let expires_in = json["expires_in"].as_i64().unwrap_or(3600);
        self.tokens.access_token = access;
        self.tokens.expires_at = now_unix() + expires_in;
        // Google can rotate the refresh token; honor it when it does.
        if let Some(rt) = json["refresh_token"].as_str()
            && !rt.is_empty()
        {
            self.tokens.refresh_token = rt.to_string();
        }
        let _ = save_tokens(&self.tokens);
        Ok(self.tokens.access_token.clone())
    }

    /// GET JSON, with one silent retry after a token refresh on 401.
    fn get_json(&mut self, url: &str) -> Result<serde_json::Value, String> {
        for attempt in 0..2 {
            let token = self.access_token()?;
            let result = self.agent.get(url)
                .set("Authorization", &format!("Bearer {token}"))
                .timeout(std::time::Duration::from_secs(30))
                .call();
            match result {
                Ok(resp) => return resp.into_json().map_err(|e| e.to_string()),
                Err(ureq::Error::Status(401, _)) if attempt == 0 => {
                    // Force a refresh regardless of the local clock —
                    // the token was revoked or expired early.
                    self.tokens.expires_at = 0;
                }
                Err(e) => return Err(err_body(e)),
            }
        }
        Err("unauthorized".to_string())
    }

    /// Every file and folder visible to the app, all pages.
    fn list_all(&mut self) -> Result<Vec<Entry>, String> {
        let fields = enc("nextPageToken,files(id,name,mimeType,size,md5Checksum,parents)");
        let mut out = Vec::new();
        let mut page_token = String::new();
        loop {
            let mut url = format!(
                "{API}/files?q={}&fields={}&pageSize=1000&spaces=drive",
                enc("trashed = false"),
                fields,
            );
            if !page_token.is_empty() {
                url.push_str(&format!("&pageToken={}", enc(&page_token)));
            }
            let json = self.get_json(&url)?;
            for f in json["files"].as_array().cloned().unwrap_or_default() {
                let mime = f["mimeType"].as_str().unwrap_or("");
                out.push(Entry {
                    id: f["id"].as_str().unwrap_or("").to_string(),
                    name: f["name"].as_str().unwrap_or("").to_string(),
                    is_folder: mime == FOLDER_MIME,
                    md5: f["md5Checksum"].as_str().unwrap_or("").to_string(),
                    size: f["size"]
                        .as_str()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0),
                    parents: f["parents"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|p| p.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                });
            }
            match json["nextPageToken"].as_str() {
                Some(t) if !t.is_empty() => page_token = t.to_string(),
                _ => break,
            }
        }
        Ok(out)
    }

    /// Create a folder under `parent`, returning its entry.
    fn create_folder(&mut self, name: &str, parent: &str) -> Result<Entry, String> {
        let token = self.access_token()?;
        let body = serde_json::json!({
            "name": name,
            "mimeType": FOLDER_MIME,
            "parents": [parent],
        });
        let resp = self.agent.post(&format!("{API}/files"))
            .set("Authorization", &format!("Bearer {token}"))
            .timeout(std::time::Duration::from_secs(30))
            .send_json(body)
            .map_err(err_body)?;
        let json: serde_json::Value = resp.into_json().map_err(|e| e.to_string())?;
        Ok(Entry {
            id: json["id"]
                .as_str()
                .ok_or("folder creation returned no id")?
                .to_string(),
            name: name.to_string(),
            is_folder: true,
            md5: String::new(),
            size: 0,
            parents: vec![parent.to_string()],
        })
    }

    /// Resolve `segments` (a `/`-split cloud path) to a folder id,
    /// creating missing folders on the way. `root` is the canonical
    /// root-folder id the tree keys on.
    fn ensure_path(
        &mut self,
        tree: &mut Tree,
        root: &str,
        segments: &[&str],
    ) -> Result<String, String> {
        let mut current = root.to_string();
        for seg in segments {
            if seg.trim().is_empty() {
                continue;
            }
            let next = match tree.child_named(&current, seg, true) {
                Some(e) => e.id.clone(),
                None => {
                    let e = self.create_folder(seg, &current)?;
                    let id = e.id.clone();
                    tree.insert(e);
                    id
                }
            };
            current = next;
        }
        Ok(current)
    }

    /// Find a folder by path without creating anything.
    fn find_path(tree: &Tree, root: &str, segments: &[&str]) -> Option<String> {
        let mut current = root.to_string();
        for seg in segments {
            if seg.trim().is_empty() {
                continue;
            }
            current = tree.child_named(&current, seg, true)?.id.clone();
        }
        Some(current)
    }

    /// Resumable-upload session + one whole-file PUT. `method` is POST
    /// for creation, PATCH for content replacement (Drive's protocol
    /// distinguishes them). Returns the new file id on creation (empty
    /// string for content-only updates).
    fn upload_bytes(
        &mut self,
        method: &str,
        session_url: &str,
        meta: serde_json::Value,
        bytes: &[u8],
    ) -> Result<String, String> {
        let token = self.access_token()?;
        let resp = self.agent.request(method, session_url)
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json; charset=UTF-8")
            .set("X-Upload-Content-Type", "application/octet-stream")
            .set("X-Upload-Content-Length", &bytes.len().to_string())
            .timeout(std::time::Duration::from_secs(30))
            .send_json(meta)
            .map_err(err_body)?;
        let session = resp
            .header("Location")
            .ok_or("upload session came back without a Location")?
            .to_string();

        // Whole file in one PUT. Retried once — a dropped connection
        // mid-file is the common failure on big saves.
        for attempt in 0..2 {
            let token = self.access_token()?;
            let put = self.agent.put(&session)
                .set("Authorization", &format!("Bearer {token}"))
                .set("Content-Type", "application/octet-stream")
                .timeout(std::time::Duration::from_secs(600))
                .send_bytes(bytes);
            match put {
                Ok(resp) => {
                    let json: serde_json::Value = resp.into_json().unwrap_or_default();
                    return Ok(json["id"].as_str().unwrap_or("").to_string());
                }
                Err(e) if attempt == 0 => {
                    log::warn!("upload failed once, retrying: {}", err_body(e));
                    continue;
                }
                Err(e) => return Err(err_body(e)),
            }
        }
        unreachable!()
    }

    /// Create `name` under `parent` with `bytes` as content.
    fn create_file(&mut self, name: &str, parent: &str, bytes: &[u8]) -> Result<String, String> {
        let meta = serde_json::json!({ "name": name, "parents": [parent] });
        self.upload_bytes(
            "POST",
            &format!("{UPLOAD_API}/files?uploadType=resumable"),
            meta,
            bytes,
        )
    }

    /// Replace the content of an existing remote file.
    fn update_file(&mut self, id: &str, bytes: &[u8]) -> Result<(), String> {
        self.upload_bytes(
            "PATCH",
            &format!("{UPLOAD_API}/files/{id}?uploadType=resumable"),
            serde_json::json!({}),
            bytes,
        )?;
        Ok(())
    }

    /// Move a file to a different folder (the archive, in practice).
    fn move_file(&mut self, id: &str, from_parent: &str, to_parent: &str) -> Result<(), String> {
        let token = self.access_token()?;
        let url = format!(
            "{API}/files/{id}?addParents={}&removeParents={}",
            enc(to_parent),
            enc(from_parent),
        );
        self.agent.request("PATCH", &url)
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(30))
            .send_string("{}")
            .map_err(err_body)?;
        Ok(())
    }

    /// Permanently delete a file or folder (folder contents go with it).
    fn delete_entry(&mut self, id: &str) -> Result<(), String> {
        let token = self.access_token()?;
        self.agent.delete(&format!("{API}/files/{id}"))
            .set("Authorization", &format!("Bearer {token}"))
            .timeout(std::time::Duration::from_secs(30))
            .call()
            .map_err(err_body)?;
        Ok(())
    }

    /// Local MD5 as lowercase hex — same encoding Drive reports.
    fn local_md5(path: &Path) -> Option<String> {
        let mut file = std::fs::File::open(path).ok()?;
        let mut hasher = md5::Md5::new();
        let mut buf = [0u8; 65536];
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => hasher.update(&buf[..n]),
                Err(_) => return None,
            }
        }
        Some(hex_lower(&hasher.finalize()))
    }

    /// Mirror `local` into `<drive>/<cloud_path>`: upload new and
    /// changed files, and — matching the old rclone `--backup-dir`
    /// safety net — MOVE remote extras into the `<cloud_path>-archive`
    /// sibling instead of deleting them. Blocking; call from a worker.
    pub fn mirror_upload(
        &mut self,
        local: &Path,
        cloud_path: &str,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<SyncStats, String> {
        if !local.is_dir() {
            std::fs::create_dir_all(local).map_err(|e| e.to_string())?;
        }
        progress(Progress {
            done: 0,
            total: 0,
            speed: "…".to_string(),
        });
        let entries = self.list_all()?;
        let mut tree = Tree::build(entries);
        let drive_root = Tree::ROOT_KEY;

        let segments: Vec<&str> = cloud_path
            .split('/')
            .filter(|s| !s.trim().is_empty())
            .collect();
        let root_id = self.ensure_path(&mut tree, &drive_root, &segments)?;

        // Remote view: rel path -> entry, limited to the backup tree.
        let mut remote_files: HashMap<String, Entry> = HashMap::new();
        for (rel, e) in tree.collect_files(&root_id) {
            remote_files.insert(rel, e.clone());
        }

        // Local view.
        let mut local_files: HashMap<String, PathBuf> = HashMap::new();
        for entry in walkdir::WalkDir::new(local).into_iter().flatten() {
            if entry.file_type().is_file() {
                let rel = normalize(
                    &entry
                        .path()
                        .strip_prefix(local)
                        .unwrap_or(entry.path())
                        .to_string_lossy(),
                );
                local_files.insert(rel, entry.path().to_path_buf());
            }
        }

        let total = local_files.len();
        progress(Progress {
            done: 0,
            total,
            speed: "…".to_string(),
        });

        // Phase 1 — plan. NO hashing here: hashing every file up front
        // meant minutes of silent disk grinding before the first byte
        // moved. Workers hash instead — in parallel, overlapped with
        // uploads, so progress starts within seconds.
        struct UploadTask {
            rel: String,
            local_path: PathBuf,
            size: u64,
            parent_dir: String,
            remote_id: Option<String>,
            remote_md5: String,
            remote_size: u64,
        }

        let mut plan: Vec<UploadTask> = Vec::new();
        for (rel, local_path) in &local_files {
            let remote = remote_files.get(rel);
            let size = std::fs::metadata(local_path).map(|m| m.len()).unwrap_or(0);
            plan.push(UploadTask {
                rel: rel.clone(),
                local_path: local_path.clone(),
                size,
                parent_dir: rel
                    .rfind('/')
                    .map(|pos| rel[..pos].to_string())
                    .unwrap_or_default(),
                remote_id: remote.map(|e| e.id.clone()),
                remote_md5: remote.map(|e| e.md5.clone()).unwrap_or_default(),
                remote_size: remote.map(|e| e.size).unwrap_or(0),
            });
        }

        // Phase 2 — folders before files, sequentially. Sorted paths
        // put every parent before its children, and folder creation is
        // rare enough that parallelizing it would only risk duplicates.
        let mut folder_ids: HashMap<String, String> = HashMap::new();
        let mut dirs: Vec<String> = plan
            .iter()
            .map(|t| t.parent_dir.clone())
            .filter(|d| !d.is_empty())
            .collect();
        dirs.sort();
        dirs.dedup();
        for dir in &dirs {
            let segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
            let mut base = root_id.clone();
            let mut prefix = String::new();
            for seg in segs {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(seg);
                if let Some(id) = folder_ids.get(&prefix) {
                    base = id.clone();
                    continue;
                }
                let next = match tree.child_named(&base, seg, true) {
                    Some(e) => e.id.clone(),
                    None => {
                        let e = self.create_folder(seg, &base)?;
                        let id = e.id.clone();
                        tree.insert(e);
                        id
                    }
                };
                folder_ids.insert(prefix.clone(), next.clone());
                base = next;
            }
        }

        // Phase 3 — parallel upload. Four workers: enough to hide
        // per-file latency and open several TCP streams (a single one
        // rarely fills the uplink), few enough to stay far under
        // Drive's per-user rate limits. Largest files first so no
        // worker is left grinding a big save while the others idle.
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        plan.sort_by(|a, b| b.size.cmp(&a.size));
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(plan)));
        let up_done = Arc::new(AtomicUsize::new(0));
        let skip_done = Arc::new(AtomicUsize::new(0));
        let up_bytes = Arc::new(AtomicU64::new(0));
        let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let started = std::time::Instant::now();

        let worker_count = 4.min(queue.lock().unwrap().len());
        let mut handles = Vec::new();
        for _ in 0..worker_count {
            let queue = Arc::clone(&queue);
            let up_done = Arc::clone(&up_done);
            let skip_done = Arc::clone(&skip_done);
            let up_bytes = Arc::clone(&up_bytes);
            let first_err = Arc::clone(&first_err);
            let folder_ids = folder_ids.clone();
            let root_id = root_id.clone();
            let mut client = self.clone();
            handles.push(std::thread::spawn(move || loop {
                if first_err.lock().unwrap().is_some() {
                    break;
                }
                let task = queue.lock().unwrap().pop_front();
                let Some(task) = task else { break };
                // Hash from the bytes already read for upload — one
                // disk pass total, and hashing spreads across workers.
                let result: Result<bool, String> = match std::fs::read(&task.local_path) {
                    Ok(bytes) => {
                        let fresh = task.remote_id.is_some()
                            && task.remote_size == bytes.len() as u64
                            && task.remote_md5 == hex_lower(&md5::Md5::digest(&bytes));
                        if fresh {
                            Ok(false)
                        } else {
                            match &task.remote_id {
                                Some(id) => client.update_file(id, &bytes).map(|_| true),
                                None => {
                                    let parent = if task.parent_dir.is_empty() {
                                        root_id.as_str()
                                    } else {
                                        folder_ids
                                            .get(&task.parent_dir)
                                            .map(|s| s.as_str())
                                            .unwrap_or(&root_id)
                                    };
                                    let name = task.rel.rsplit('/').next().unwrap_or(&task.rel);
                                    client.create_file(name, parent, &bytes).map(|_| true)
                                }
                            }
                        }
                    }
                    Err(e) => Err(format!("{}: {e}", task.rel)),
                };
                match result {
                    Ok(true) => {
                        up_done.fetch_add(1, Ordering::Relaxed);
                        up_bytes.fetch_add(task.size, Ordering::Relaxed);
                    }
                    Ok(false) => {
                        skip_done.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        let mut guard = first_err.lock().unwrap();
                        if guard.is_none() {
                            *guard = Some(e);
                        }
                        break;
                    }
                }
            }));
        }

        // Report from the sync thread while workers grind — polling
        // atomics keeps the callback single-threaded.
        while handles.iter().any(|h| !h.is_finished()) {
            progress(Progress {
                done: skip_done.load(Ordering::Relaxed) + up_done.load(Ordering::Relaxed),
                total,
                speed: fmt_speed(up_bytes.load(Ordering::Relaxed), started.elapsed().as_secs_f64()),
            });
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        for h in handles {
            let _ = h.join();
        }
        if let Some(e) = first_err.lock().unwrap().clone() {
            return Err(e);
        }

        let mut stats = SyncStats {
            uploaded: up_done.load(Ordering::Relaxed),
            archived: 0,
            skipped: skip_done.load(Ordering::Relaxed),
            bytes: up_bytes.load(Ordering::Relaxed),
        };

        log::info!(
            "upload phase done: {} uploaded, {} up-to-date, {} bytes in {:.1}s",
            stats.uploaded,
            stats.skipped,
            stats.bytes,
            started.elapsed().as_secs_f64()
        );

        // Remote extras: mirror semantics would delete them — archive
        // them instead, preserving their relative paths.
        let extras: Vec<(String, Entry)> = remote_files
            .iter()
            .filter(|(rel, _)| !local_files.contains_key(*rel))
            .map(|(rel, e)| (rel.clone(), e.clone()))
            .collect();
        if !extras.is_empty() {
            let archive_name = format!("{cloud_path}-archive");
            let archive_segments: Vec<&str> = archive_name
                .split('/')
                .filter(|s| !s.trim().is_empty())
                .collect();
            let archive_root = self.ensure_path(&mut tree, &drive_root, &archive_segments)?;
            let arch_total = extras.len();
            let mut arch_done = 0;
            for (rel, e) in extras {
                arch_done += 1;
                progress(Progress {
                    done: arch_done,
                    total: arch_total,
                    speed: "…".to_string(),
                });
                let dest_parent = if let Some(pos) = rel.rfind('/') {
                    let dir = &rel[..pos];
                    let cache_key = format!("@archive/{dir}");
                    match folder_ids.get(&cache_key) {
                        Some(id) => id.clone(),
                        None => {
                            let segs: Vec<&str> =
                                dir.split('/').filter(|s| !s.is_empty()).collect();
                            let mut base = archive_root.clone();
                            for seg in segs {
                                let next = match tree.child_named(&base, seg, true) {
                                    Some(x) => x.id.clone(),
                                    None => {
                                        let x = self.create_folder(seg, &base)?;
                                        let id = x.id.clone();
                                        tree.insert(x);
                                        id
                                    }
                                };
                                base = next;
                            }
                            folder_ids.insert(cache_key, base.clone());
                            base
                        }
                    }
                } else {
                    archive_root.clone()
                };
                // Any of the file's current parents inside the backup
                // tree — extras have exactly one in practice.
                let from = e
                    .parents
                    .first()
                    .cloned()
                    .unwrap_or_else(|| root_id.clone());
                self.move_file(&e.id, &from, &dest_parent)?;
                stats.archived += 1;
            }
        }

        Ok(stats)
    }

    /// Download the whole cloud backup tree into `local`, additively —
    /// files already present with matching hashes are skipped, and
    /// nothing local is ever deleted. This is the after-a-format
    /// recovery path. Returns how many files came down.
    pub fn download_all(
        &mut self,
        cloud_path: &str,
        local: &Path,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<usize, String> {
        progress(Progress {
            done: 0,
            total: 0,
            speed: "…".to_string(),
        });
        let entries = self.list_all()?;
        let tree = Tree::build(entries);
        let drive_root = Tree::ROOT_KEY;
        let segments: Vec<&str> = cloud_path
            .split('/')
            .filter(|s| !s.trim().is_empty())
            .collect();
        let root_id = Self::find_path(&tree, &drive_root, &segments).ok_or_else(|| {
            "nothing in the cloud yet — the backup folder doesn't exist".to_string()
        })?;

        let files = tree.collect_files(&root_id);
        let total = files.len();
        let mut downloaded = 0;
        let mut done = 0;
        let mut dl_bytes = 0u64;
        let started = std::time::Instant::now();
        for (rel, e) in files {
            done += 1;
            let dest = local.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if dest.is_file()
                && dest.metadata().map(|m| m.len()).unwrap_or(0) == e.size
                && Self::local_md5(&dest).as_deref() == Some(e.md5.as_str())
            {
                continue;
            }
            progress(Progress {
                done,
                total,
                speed: fmt_speed(dl_bytes, started.elapsed().as_secs_f64()),
            });
            if let Some(dir) = dest.parent() {
                std::fs::create_dir_all(dir).map_err(|e2| e2.to_string())?;
            }
            let token = self.access_token()?;
            let resp = self.agent.get(&format!("{API}/files/{}?alt=media", e.id))
                .set("Authorization", &format!("Bearer {token}"))
                .timeout(std::time::Duration::from_secs(600))
                .call()
                .map_err(err_body)?;
            let mut reader = resp.into_reader();
            let mut file =
                std::fs::File::create(&dest).map_err(|e2| format!("{}: {e2}", dest.display()))?;
            std::io::copy(&mut reader, &mut file).map_err(|e2| format!("{rel}: {e2}"))?;
            downloaded += 1;
            dl_bytes += e.size;
        }
        Ok(downloaded)
    }

    /// Delete the game's folder inside the backup path AND inside the
    /// archive sibling — explicit user deletion, so even the safety
    /// copies go. A missing folder is not an error.
    pub fn purge_game(&mut self, cloud_path: &str, game_folder: &str) -> Result<(), String> {
        let entries = self.list_all()?;
        let tree = Tree::build(entries);
        let drive_root = Tree::ROOT_KEY;
        let mut errs = vec![];
        for base in [cloud_path.to_string(), format!("{cloud_path}-archive")] {
            let segments: Vec<&str> = base.split('/').filter(|s| !s.trim().is_empty()).collect();
            let mut chain = segments;
            chain.push(game_folder);
            if let Some(id) = Self::find_path(&tree, &drive_root, &chain)
                && let Err(e) = self.delete_entry(&id)
            {
                errs.push(format!("{base}/{game_folder}: {e}"));
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
        }
    }
}

/// Human-readable throughput: average `bytes` over `secs`.
fn fmt_speed(bytes: u64, secs: f64) -> String {
    if secs < 1.0 || bytes == 0 {
        return "…".to_string();
    }
    let bps = bytes as f64 / secs;
    if bps >= 1_048_576.0 {
        format!("{:.1} MB/s", bps / 1_048_576.0)
    } else {
        format!("{:.0} KB/s", bps / 1024.0)
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
