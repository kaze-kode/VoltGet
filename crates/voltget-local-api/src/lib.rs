// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's local automation API: the protocol, its pipe, its token, and a
//! client. See `docs/LOCAL-API.md`.
//!
//! * **Transport:** a named pipe, `\\.\pipe\voltget-api-v1-<user SID>`,
//!   created with a DACL that admits the current user and nobody else,
//!   refusing remote clients (the same code as the browser bridge,
//!   `voltget_browser::pipe`). A client checks the pipe is owned by its own
//!   user before it writes anything, so a pipe squatted by another account
//!   never receives the token. There is no TCP port: nothing on the network
//!   and no web page can reach it.
//! * **Authentication:** every request carries the token VoltGet keeps in
//!   `local-api.token` in its state folder under `%APPDATA%`, which Windows
//!   gives the user (and administrators) and no other account. The file
//!   takes the folder's permissions; it has none of its own. Compared in
//!   constant time.
//! * **Framing:** one JSON object per line. A request is at most
//!   [`MAX_MESSAGE`] bytes; an answer (a list of thousands of downloads)
//!   at most [`MAX_ANSWER`]. One answer per request, in order.
//!
//! The server lives in the Core (`voltget_app_api::local_api`) and calls the
//! same methods the desktop app does. Nothing the API returns carries a
//! password, cookie, token or header value, and addresses lose their user
//! information.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;
/// The longest request or answer line, in bytes.
pub const MAX_MESSAGE: usize = 1024 * 1024;
/// The longest answer a client reads: `list` of 10,000 downloads fits.
pub const MAX_ANSWER: usize = 64 * 1024 * 1024;
pub const TOKEN_FILE: &str = "local-api.token";
/// The token AI agents use (`voltget-cli mcp`), which allows them only what
/// the user has allowed. It exists while agents are turned on, and is a new
/// one each time they are.
pub const AGENT_TOKEN_FILE: &str = "local-api-agent.token";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    pub token: String,
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Self { id, result: Some(result), error: None }
    }
    pub fn err(id: u64, code: ErrorCode, message: impl Into<String>) -> Self {
        Self { id, result: None, error: Some(ApiError { code, message: message.into() }) }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
}

/// Why a request failed. Stable: the CLI's exit codes follow from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// No token, or the wrong one.
    Unauthorized,
    /// Not a request: bad JSON, a line too long, a protocol this server does
    /// not speak.
    BadRequest,
    UnknownMethod,
    /// No such download, queue or rule.
    NotFound,
    /// The request was understood and refused: bad parameters, or an action
    /// the download's state does not allow.
    Invalid,
    /// Too many requests; slow down.
    Busy,
    Internal,
}

/// The pipe's name for the current user.
pub fn pipe_name() -> io::Result<String> {
    voltget_browser::pipe::pipe_name_for("api")
}

/// The data folder's name, as Tauri's identifier made it on Windows.
pub const APP_IDENTIFIER: &str = "com.voltget.desktop";

/// VoltGet's data folder when nobody names one: `%APPDATA%\com.voltget.desktop`
/// on Windows (as before), and on Linux the XDG data folder,
/// `$XDG_DATA_HOME/com.voltget.desktop` or `~/.local/share/com.voltget.desktop`
/// (an `XDG_DATA_HOME` that is not absolute is ignored, as the XDG base
/// directory specification asks).
pub fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(APP_IDENTIFIER)
    }
    #[cfg(not(windows))]
    {
        xdg_data_home(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME")).join(APP_IDENTIFIER)
    }
}

#[cfg(not(windows))]
fn xdg_data_home(xdg: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> PathBuf {
    match xdg.map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => PathBuf::from(home.unwrap_or_default()).join(".local").join("share"),
    }
}

pub fn token_path(state_dir: &Path) -> PathBuf {
    state_dir.join(TOKEN_FILE)
}

/// The token, made the first time. 32 random bytes, hex. The file is created
/// in the state folder, which inherits the user's profile permissions.
pub fn load_or_create_token(state_dir: &Path) -> io::Result<String> {
    load_or_create(state_dir, token_path(state_dir))
}

/// The agents' token ([`AGENT_TOKEN_FILE`]), made if there is none.
pub fn load_or_create_agent_token(state_dir: &Path) -> io::Result<String> {
    load_or_create(state_dir, state_dir.join(AGENT_TOKEN_FILE))
}

/// Agents are off: their token is no more.
pub fn forget_agent_token(state_dir: &Path) {
    let _ = std::fs::remove_file(state_dir.join(AGENT_TOKEN_FILE));
}

fn load_or_create(state_dir: &Path, path: PathBuf) -> io::Result<String> {
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(t);
        }
    }
    std::fs::create_dir_all(state_dir)?;
    let mut bytes = [0u8; 32];
    use rand::RngCore;
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token = hex::encode(bytes);
    let tmp = path.with_extension("tmp");
    write_owner_only(&tmp, &token)?;
    std::fs::rename(&tmp, &path)?;
    Ok(token)
}

/// Windows: the file takes its folder's permissions (the user's profile).
#[cfg(not(unix))]
fn write_owner_only(path: &Path, text: &str) -> io::Result<()> {
    std::fs::write(path, text)
}

/// Unix: a file has permissions of its own, so the token's are the owner's
/// alone (0600) from the moment it exists, whatever the folder's are.
#[cfg(unix)]
fn write_owner_only(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(text.as_bytes())
}

pub fn read_token(state_dir: &Path) -> io::Result<String> {
    Ok(std::fs::read_to_string(token_path(state_dir))?.trim().to_string())
}

/// Compare two tokens without leaking where they differ.
pub fn tokens_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Why a call did not produce an answer.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// VoltGet is not running (no pipe), or its token could not be read.
    #[error("VoltGet is not running: {0}")]
    NotRunning(String),
    #[error("{}", .0.message)]
    Api(ApiError),
    #[error("the connection to VoltGet failed: {0}")]
    Io(#[from] io::Error),
    #[error("VoltGet sent something that is not an answer: {0}")]
    Protocol(String),
}

/// The connection a client holds: the named pipe on Windows, the Unix
/// socket in `$XDG_RUNTIME_DIR/voltget` on Linux (`voltget_browser::pipe`).
type Conn = voltget_browser::pipe::Client;

/// One connection to the running VoltGet.
pub struct Client {
    reader: tokio::io::BufReader<tokio::io::ReadHalf<Conn>>,
    writer: tokio::io::WriteHalf<Conn>,
    token: String,
    next: u64,
}

impl Client {
    /// Connect, reading the token from `state_dir`.
    pub async fn connect(state_dir: &Path) -> Result<Self, ClientError> {
        let token = read_token(state_dir).map_err(|e| ClientError::NotRunning(format!("no API token in {} ({e})", state_dir.display())))?;
        Self::connect_with(token).await
    }

    /// Connect as an agent: with the agents' token, and never another.
    pub async fn connect_agent(state_dir: &Path) -> Result<Self, ClientError> {
        let token = std::fs::read_to_string(state_dir.join(AGENT_TOKEN_FILE))
            .map_err(|_| ClientError::NotRunning("AI agents are turned off in VoltGet, or it has not been started since they were turned on".into()))?;
        Self::connect_with(token.trim().to_string()).await
    }

    async fn connect_with(token: String) -> Result<Self, ClientError> {
        let pipe = Self::open().await?;
        let (r, w) = tokio::io::split(pipe);
        Ok(Self { reader: tokio::io::BufReader::new(r), writer: w, token, next: 1 })
    }

    async fn open() -> Result<Conn, ClientError> {
        let name = pipe_name()?;
        match voltget_browser::pipe::connect(&name, Duration::from_secs(2)).await {
            Ok(p) => Ok(p),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(ClientError::NotRunning("its local API is not listening".into())),
            Err(e) => Err(ClientError::Io(e)),
        }
    }

    /// Call `method` and wait for its answer.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let id = self.next;
        self.next += 1;
        let req = Request { v: PROTOCOL_VERSION, token: self.token.clone(), id, method: method.to_string(), params };
        let mut line = serde_json::to_vec(&req).map_err(|e| ClientError::Protocol(e.to_string()))?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await?;
        let mut answer = String::new();
        let n = (&mut self.reader).take(MAX_ANSWER as u64 + 1).read_line(&mut answer).await?;
        if n == 0 {
            return Err(ClientError::Protocol("VoltGet closed the connection".into()));
        }
        let resp: Response = serde_json::from_str(answer.trim_end()).map_err(|e| ClientError::Protocol(e.to_string()))?;
        if resp.id != id {
            return Err(ClientError::Protocol("an answer to another request".into()));
        }
        match (resp.result, resp.error) {
            (_, Some(e)) => Err(ClientError::Api(e)),
            (Some(v), None) => Ok(v),
            (None, None) => Ok(Value::Null),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_token_file_is_its_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("voltget-token-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let token = load_or_create_token(&dir).unwrap();
        assert_eq!(std::fs::metadata(token_path(&dir)).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load_or_create_token(&dir).unwrap(), token, "kept, not remade");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn the_data_folder_follows_xdg_and_ignores_a_relative_one() {
        assert_eq!(xdg_data_home(Some("/x/data".into()), Some("/home/u".into())), PathBuf::from("/x/data"));
        assert_eq!(xdg_data_home(Some("rel".into()), Some("/home/u".into())), PathBuf::from("/home/u/.local/share"));
        assert_eq!(xdg_data_home(None, Some("/home/u".into())), PathBuf::from("/home/u/.local/share"));
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(tokens_equal("abcd", "abcd"));
        assert!(!tokens_equal("abcd", "abce"));
        assert!(!tokens_equal("abcd", "abc"));
        assert!(!tokens_equal("", ""));
    }

    #[test]
    fn the_token_is_made_once_and_kept() {
        let dir = std::env::temp_dir().join(format!("voltget-api-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = load_or_create_token(&dir).unwrap();
        let b = load_or_create_token(&dir).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
        std::fs::write(token_path(&dir), "short").unwrap();
        let c = load_or_create_token(&dir).unwrap();
        assert_ne!(c, a, "a damaged token is replaced");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_pipe_name_is_per_user() {
        let n = pipe_name().unwrap();
        #[cfg(windows)]
        assert!(n.starts_with(r"\\.\pipe\voltget-api-v1-S-1-"), "{n}");
        // Linux: a socket in the user's own runtime folder, which the system makes per user
        #[cfg(target_os = "linux")]
        assert!(n.ends_with("/voltget/api-v1.sock") && std::path::Path::new(&n).is_absolute(), "{n}");
    }
}
