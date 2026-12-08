//! Claude Code's IDE connection, served for each terminal pane.
//!
//! Claude Code looks for an IDE through a lock file in `~/.claude/ide`,
//! named for a WebSocket port, and connects to the one whose port it finds
//! in `CLAUDE_CODE_SSE_PORT`. Each terminal pane gets its own port, so a
//! connection always knows which pane's agent it serves, and so which
//! Helix pane is its editor (see `Workspace::editor_for`).
//!
//! Over the connection runs MCP (JSON-RPC 2.0, one message per text frame).
//! The window pushes `selection_changed` as the user moves about in the
//! editor, which Claude Code shows and sends with the next prompt, and
//! offers tools to open a file at a range and to ask what is selected.
//! Claude Code keeps those tools to itself: the model sees only
//! `getDiagnostics` and `executeCode`, which this server does not have.
//!
//! Diffs are not offered. Claude Code still tries `openDiff` for every
//! edit unless its diff tool is set to "terminal" (`/config`); when that
//! fails it asks about the edit in the terminal, but without the diff.
//!
//! The protocol is Claude Code's own and undocumented; this follows the
//! notes of claudecode.nvim (`PROTOCOL.md`), which reverse-engineers the
//! VS Code extension.

use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use hx_workspace::{EditorInfo, PaneId, Request, Response, TextPos, TextRange};
use serde_json::{Value, json};
use tungstenite::handshake::server::{ErrorResponse, Request as Upgrade, Response as Accepted};
use tungstenite::{Message, WebSocket};

/// What Claude Code is told this IDE is called.
const IDE_NAME: &str = "Helix Workspace";
const AUTH_HEADER: &str = "x-claude-code-ide-authorization";
/// How often a connection looks for selections to push, and the least time
/// between two pushes: moving through a file sends only where it stopped.
const TICK: Duration = Duration::from_millis(50);
const PUSH_EVERY: Duration = Duration::from_millis(100);

/// Answers a control request on the window's UI thread; callable from any
/// thread.
pub type Requester = Arc<dyn Fn(Request) -> Response + Send + Sync>;

/// The environment a terminal pane's programs get to find its server.
pub fn env(server: &Server) -> [(&'static str, String); 2] {
    [
        ("CLAUDE_CODE_SSE_PORT", server.port.to_string()),
        ("ENABLE_IDE_INTEGRATION", "true".into()),
    ]
}

/// One pane's server: its port, its lock file, and the agents connected.
/// Dropping it removes the lock file and disconnects them.
pub struct Server {
    port: u16,
    lock: PathBuf,
    clients: Clients,
    stop: Arc<AtomicBool>,
}

type Clients = Arc<Mutex<Vec<mpsc::Sender<String>>>>;

impl Server {
    /// Listen for `pane`'s agent, which runs in `cwd`.
    pub fn start(pane: PaneId, cwd: &Path, request: Requester) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let mut secret = [0u8; 16];
        getrandom::fill(&mut secret).map_err(io::Error::other)?;
        let token: String = secret.iter().map(|b| format!("{b:02x}")).collect();

        let dir = lock_dir().ok_or_else(|| io::Error::other("no home folder for ~/.claude"))?;
        std::fs::create_dir_all(&dir)?;
        let lock = dir.join(format!("{port}.lock"));
        let contents = json!({
            "pid": std::process::id(),
            "workspaceFolders": [plain(cwd)],
            "ideName": IDE_NAME,
            "transport": "ws",
            "authToken": token,
        });
        std::fs::write(&lock, contents.to_string())?;

        let clients = Clients::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (accepting, stopping) = (clients.clone(), stop.clone());
        let cwd = cwd.to_path_buf();
        thread::Builder::new()
            .name(format!("ide-{pane}"))
            .spawn(move || {
                for stream in listener.incoming() {
                    if stopping.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let connection = Connection {
                        pane,
                        cwd: cwd.clone(),
                        request: request.clone(),
                    };
                    let (token, clients) = (token.clone(), accepting.clone());
                    let _ = thread::Builder::new()
                        .name(format!("ide-{pane}-client"))
                        .spawn(move || connection.serve(stream, &token, &clients));
                }
            })?;
        Ok(Self {
            port,
            lock,
            clients,
            stop,
        })
    }

    /// Push the editor's selection to every agent connected.
    pub fn selection_changed(&self, editor: &EditorInfo) {
        let Some(params) = selection(editor) else {
            return;
        };
        let message = notification("selection_changed", params);
        self.clients
            .lock()
            .unwrap()
            .retain(|client| client.send(message.clone()).is_ok());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.lock);
        self.stop.store(true, Ordering::Relaxed);
        // Wake the listener so it sees the stop.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)),
            Duration::from_millis(200),
        );
        // Closes the connections, whose channels now end.
        self.clients.lock().unwrap().clear();
    }
}

/// Where Claude Code looks for lock files.
fn lock_dir() -> Option<PathBuf> {
    let config = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
            PathBuf::from(home).join(".claude")
        }
    };
    Some(config.join("ide"))
}

/// Remove lock files this window's crashed predecessors left behind.
pub fn remove_stale_locks() {
    let Some(entries) = lock_dir().and_then(|dir| std::fs::read_dir(dir).ok()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "lock") {
            continue;
        }
        let Some(lock) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        let pid = lock["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
        if lock["ideName"] == IDE_NAME && pid.is_some_and(|pid| !running(pid)) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(windows)]
fn running(pid: u32) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(process: *mut std::ffi::c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is checked before use and closed after.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut code = 0;
        let ok = GetExitCodeProcess(process, &mut code);
        CloseHandle(process);
        ok == 0 || code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn running(pid: u32) -> bool {
    !Path::new("/proc").exists() || Path::new(&format!("/proc/{pid}")).exists()
}

/// One agent connected for a pane.
struct Connection {
    pane: PaneId,
    cwd: PathBuf,
    request: Requester,
}

impl Connection {
    fn serve(self, stream: TcpStream, token: &str, clients: &Clients) {
        let authorize = |upgrade: &Upgrade, mut accepted: Accepted| -> Result<Accepted, ErrorResponse> {
            let given = upgrade.headers().get(AUTH_HEADER).map(|v| v.as_bytes());
            if given.is_some_and(|given| same(given, token.as_bytes())) {
                // Claude Code asks for a subprotocol ("mcp") and refuses a
                // connection that does not take one: take the first it offers.
                let offered = upgrade
                    .headers()
                    .get("sec-websocket-protocol")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.split(',').next())
                    .map(str::trim)
                    .and_then(|p| p.parse().ok());
                if let Some(protocol) = offered {
                    accepted.headers_mut().insert("sec-websocket-protocol", protocol);
                }
                Ok(accepted)
            } else {
                let mut refused = ErrorResponse::new(Some("unauthorized".into()));
                *refused.status_mut() = tungstenite::http::StatusCode::UNAUTHORIZED;
                Err(refused)
            }
        };
        let Ok(mut socket) = tungstenite::accept_hdr(stream, authorize) else {
            return;
        };
        if socket.get_ref().set_read_timeout(Some(TICK)).is_err() {
            return;
        }
        let (push, pushed) = mpsc::channel();
        clients.lock().unwrap().push(push.clone());
        self.run(&mut socket, &push, &pushed);
        let _ = socket.close(None);
        let _ = socket.flush();
    }

    fn run(
        &self,
        socket: &mut WebSocket<TcpStream>,
        push: &mpsc::Sender<String>,
        pushed: &mpsc::Receiver<String>,
    ) {
        // Selections waiting to go out: only the newest matters.
        let mut waiting: Option<String> = None;
        let mut last_push = Instant::now() - PUSH_EVERY;
        loop {
            loop {
                match pushed.try_recv() {
                    Ok(message) => waiting = Some(message),
                    Err(mpsc::TryRecvError::Empty) => break,
                    // The pane closed.
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            }
            if last_push.elapsed() >= PUSH_EVERY
                && let Some(message) = waiting.take()
            {
                if socket.send(Message::text(message)).is_err() {
                    return;
                }
                last_push = Instant::now();
            }
            match socket.read() {
                Ok(Message::Text(text)) => {
                    let Ok(message) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    if let Some(reply) = self.answer(&message, push)
                        && socket.send(Message::text(reply.to_string())).is_err()
                    {
                        return;
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    // Sends pongs queued by a ping read before.
                    if socket.flush().is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }

    /// The reply to a JSON-RPC message; `None` for notifications.
    fn answer(&self, message: &Value, push: &mpsc::Sender<String>) -> Option<Value> {
        let method = message["method"].as_str().unwrap_or_default();
        let Some(id) = message.get("id").cloned() else {
            // Connected: show the agent what is selected already.
            if matches!(method, "notifications/initialized" | "ide_connected")
                && let Some(params) = self.editor().as_ref().and_then(selection)
            {
                let _ = push.send(notification("selection_changed", params));
            }
            return None;
        };
        let params = &message["params"];
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-03-26"),
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": IDE_NAME, "version": env!("CARGO_PKG_VERSION") },
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => self
                .call(params["name"].as_str().unwrap_or_default(), &params["arguments"])
                .map(|text| json!({ "content": [{ "type": "text", "text": text }] })),
            "resources/list" => Ok(json!({ "resources": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message },
            }),
        })
    }

    /// Run a tool; its result is the text of a text content block.
    fn call(&self, tool: &str, arguments: &Value) -> Result<String, (i64, String)> {
        let invalid = |what: &str| (-32602, format!("Invalid params: {what}"));
        match tool {
            "openFile" => {
                let path = arguments["filePath"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| invalid("filePath is required"))?;
                self.open_file(&self.resolve(path), arguments)
            }
            "getCurrentSelection" | "getLatestSelection" => {
                let found = self.editor().as_ref().and_then(selection);
                Ok(match found {
                    Some(mut found) => {
                        found["success"] = true.into();
                        found
                    }
                    None => json!({ "success": false, "message": "No active editor found" }),
                }
                .to_string())
            }
            "getOpenEditors" => {
                let tabs: Vec<Value> = self
                    .editor()
                    .and_then(|editor| {
                        let path = editor.path?;
                        Some(json!({
                            "uri": file_url(&path),
                            "isActive": true,
                            "label": path.file_name().map(|n| n.to_string_lossy()),
                            "languageId": "",
                            "isDirty": editor.modified,
                        }))
                    })
                    .into_iter()
                    .collect();
                Ok(json!({ "tabs": tabs }).to_string())
            }
            "getWorkspaceFolders" => {
                let mut folders = vec![self.cwd.clone()];
                if let Some(editor) = self.editor()
                    && !folders.contains(&editor.cwd)
                {
                    folders.push(editor.cwd);
                }
                let folders: Vec<Value> = folders
                    .iter()
                    .map(|dir| {
                        json!({
                            "name": dir.file_name().map_or(plain(dir), |n| n.to_string_lossy().into_owned()),
                            "uri": file_url(dir),
                            "path": plain(dir),
                        })
                    })
                    .collect();
                Ok(json!({
                    "success": true,
                    "folders": folders,
                    "rootPath": plain(&self.cwd),
                })
                .to_string())
            }
            "checkDocumentDirty" => {
                let path = arguments["filePath"]
                    .as_str()
                    .ok_or_else(|| invalid("filePath is required"))?;
                let path = self.resolve(path);
                Ok(match self.editor().filter(|e| e.path.as_deref().is_some_and(|p| same_path(p, &path))) {
                    Some(editor) => json!({
                        "success": true,
                        "filePath": plain(&path),
                        "isDirty": editor.modified,
                        "isUntitled": false,
                    }),
                    None => json!({
                        "success": false,
                        "message": format!("Document not open: {}", plain(&path)),
                    }),
                }
                .to_string())
            }
            // Claude Code tidies diff tabs whether or not it opened any.
            "closeAllDiffTabs" => Ok("CLOSED_0_DIFF_TABS".into()),
            "close_tab" => Ok("TAB_CLOSED".into()),
            _ => Err((-32601, format!("unknown tool: {tool}"))),
        }
    }

    fn open_file(&self, path: &Path, arguments: &Value) -> Result<String, (i64, String)> {
        let failed = |what: String| (-32000, format!("File operation error: {what}"));
        let text = std::fs::read(path)
            .map_err(|e| failed(format!("{}: {e}", plain(path))))?;
        let text = String::from_utf8_lossy(&text);
        let lines: Vec<&str> = text
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();
        let (selection, said) = place(&lines, arguments)?;
        let response = (self.request)(Request::Open {
            pane: self.pane,
            path: path.to_path_buf(),
            selection: Some(selection),
            // Never take the keyboard from the agent being typed to.
            focus: false,
        });
        if let Some(error) = response.error {
            return Err(failed(error));
        }
        Ok(if arguments["makeFrontmost"].as_bool().unwrap_or(true) {
            said
        } else {
            json!({
                "success": true,
                "filePath": plain(path),
                "languageId": "",
                "lineCount": lines.len(),
            })
            .to_string()
        })
    }

    /// `path` from the agent, relative to where it runs, with the
    /// platform's separators.
    fn resolve(&self, path: &str) -> PathBuf {
        let path = if cfg!(windows) { path.replace('/', "\\") } else { path.to_owned() };
        self.cwd.join(path)
    }

    /// The pane's editor, as it last reported.
    fn editor(&self) -> Option<EditorInfo> {
        (self.request)(Request::Editor { pane: self.pane }).editor
    }
}

/// Where `openFile` puts the selection, and what it tells the agent.
/// Lines in the arguments count from 1; positions from 0.
fn place(lines: &[&str], arguments: &Value) -> Result<(TextRange, String), (i64, String)> {
    let at = |line: usize, column: usize| TextPos {
        line: line as u32,
        column: column as u32,
    };
    let to_end = arguments["selectToEndOfLine"].as_bool().unwrap_or(false);
    let line_end = |line: usize| at(line, lines[line].chars().count());

    if let Some(start_text) = arguments["startText"].as_str().filter(|t| !t.is_empty()) {
        let Some(start) = find(lines, start_text, at(0, 0)) else {
            return Ok((TextRange::default(), format!("Opened file, but text \"{start_text}\" not found")));
        };
        let after = advance(start, start_text);
        return Ok(match arguments["endText"].as_str().filter(|t| !t.is_empty()) {
            Some(end_text) => match find(lines, end_text, after) {
                Some(found) => {
                    let end = if to_end {
                        line_end(found.line as usize)
                    } else {
                        advance(found, end_text)
                    };
                    (
                        TextRange { start, end },
                        format!("Opened file and selected text from \"{start_text}\" to \"{end_text}\""),
                    )
                }
                None => (
                    TextRange { start, end: after },
                    format!("Opened file and positioned at \"{start_text}\" (end text \"{end_text}\" not found)"),
                ),
            },
            None => {
                let end = if to_end { line_end(start.line as usize) } else { after };
                (
                    TextRange { start, end },
                    format!("Opened file and selected text \"{start_text}\""),
                )
            }
        });
    }

    let line = |key: &str| -> Result<Option<usize>, (i64, String)> {
        match arguments.get(key).filter(|v| !v.is_null()) {
            None => Ok(None),
            Some(v) => v
                .as_u64()
                .filter(|&n| n >= 1)
                .map(|n| Some(n as usize - 1))
                .ok_or_else(|| (-32602, format!("Invalid params: {key} must be a line number from 1"))),
        }
    };
    let Some(start) = line("startLine")? else {
        return Ok((TextRange::default(), "Opened file".into()));
    };
    if start >= lines.len() {
        return Err((
            -32602,
            format!("Invalid params: startLine {} is past the end ({} lines)", start + 1, lines.len()),
        ));
    }
    let end = line("endLine")?.unwrap_or(start).clamp(start, lines.len() - 1);
    Ok((
        TextRange {
            start: at(start, 0),
            end: line_end(end),
        },
        if end == start {
            format!("Opened file and selected line {}", start + 1)
        } else {
            format!("Opened file and selected lines {} to {}", start + 1, end + 1)
        },
    ))
}

/// The first place at or after `from` where `needle` (on one line) starts.
fn find(lines: &[&str], needle: &str, from: TextPos) -> Option<TextPos> {
    let needle = needle.lines().next().unwrap_or(needle);
    lines
        .iter()
        .enumerate()
        .skip(from.line as usize)
        .find_map(|(index, line)| {
            let skip = if index == from.line as usize {
                line.char_indices().nth(from.column as usize).map_or(line.len(), |(i, _)| i)
            } else {
                0
            };
            let byte = skip + line[skip..].find(needle)?;
            Some(TextPos {
                line: index as u32,
                column: line[..byte].chars().count() as u32,
            })
        })
}

/// Just past `text` (its first line) placed at `at`.
fn advance(at: TextPos, text: &str) -> TextPos {
    let first = text.lines().next().unwrap_or(text);
    TextPos {
        line: at.line,
        column: at.column + first.chars().count() as u32,
    }
}

/// What `selection_changed` and `getCurrentSelection` say: the primary
/// selection, lines and characters from 0, its end exclusive.
fn selection(editor: &EditorInfo) -> Option<Value> {
    let path = editor.path.as_deref()?;
    let range = editor.selections.get(editor.primary).copied().unwrap_or_default();
    let pos = |p: TextPos| json!({ "line": p.line, "character": p.column });
    Some(json!({
        "text": editor.text,
        "filePath": plain(path),
        "fileUrl": file_url(path),
        "selection": {
            "start": pos(range.start),
            "end": pos(range.end),
            "isEmpty": range.start == range.end,
        },
    }))
}

fn notification(method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string()
}

fn tools() -> Value {
    let path = json!({ "type": "string", "description": "Absolute path of the file" });
    let none = json!({ "type": "object", "properties": {}, "additionalProperties": false });
    json!([
        {
            "name": "openFile",
            "description": "Open a file in the editor beside the agent, selecting a range",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filePath": path,
                    "preview": { "type": "boolean", "default": false },
                    "startLine": { "type": "integer", "minimum": 1, "description": "First line to select, from 1" },
                    "endLine": { "type": "integer", "minimum": 1, "description": "Last line to select, from 1" },
                    "startText": { "type": "string", "description": "Text the selection starts with" },
                    "endText": { "type": "string", "description": "Text the selection ends with, after startText" },
                    "selectToEndOfLine": { "type": "boolean", "default": false },
                    "makeFrontmost": { "type": "boolean", "default": true },
                },
                "required": ["filePath"],
                "additionalProperties": false,
            },
        },
        {
            "name": "getCurrentSelection",
            "description": "The selection in the editor beside the agent",
            "inputSchema": none,
        },
        {
            "name": "getLatestSelection",
            "description": "The latest selection in the editor beside the agent",
            "inputSchema": none,
        },
        {
            "name": "getOpenEditors",
            "description": "The file open in the editor beside the agent",
            "inputSchema": none,
        },
        {
            "name": "getWorkspaceFolders",
            "description": "The folders the agent and its editor work in",
            "inputSchema": none,
        },
        {
            "name": "checkDocumentDirty",
            "description": "Whether a file has unsaved changes in the editor",
            "inputSchema": {
                "type": "object",
                "properties": { "filePath": path },
                "required": ["filePath"],
                "additionalProperties": false,
            },
        },
    ])
}

/// Compare a secret without leaking how much of it matched.
fn same(given: &[u8], expected: &[u8]) -> bool {
    given.len() == expected.len()
        && given.iter().zip(expected).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

fn same_path(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| {
        let p = plain(p).replace('\\', "/");
        if cfg!(windows) { p.to_lowercase() } else { p }
    };
    key(a) == key(b)
}

/// A path as text, without Windows' `\\?\` prefix.
fn plain(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

/// A `file://` URL for an absolute path.
fn file_url(path: &Path) -> String {
    let path = plain(path).replace('\\', "/");
    let mut url = String::from(if path.starts_with('/') { "file://" } else { "file:///" });
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b':' => {
                url.push(byte as char)
            }
            _ => url.push_str(&format!("%{byte:02X}")),
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &[&str] = &["fn main() {", "    let x = 1;", "    println!(\"{x}\");", "}"];

    fn range(r: TextRange) -> (u32, u32, u32, u32) {
        (r.start.line, r.start.column, r.end.line, r.end.column)
    }

    #[test]
    fn open_file_selects_lines_from_one() {
        let (r, _) = place(FILE, &json!({ "startLine": 2, "endLine": 3 })).unwrap();
        assert_eq!(range(r), (1, 0, 2, 20));
        let (r, _) = place(FILE, &json!({ "startLine": 4, "endLine": 99 })).unwrap();
        assert_eq!(range(r), (3, 0, 3, 1));
        assert!(place(FILE, &json!({ "startLine": 5 })).is_err());
        assert!(place(FILE, &json!({ "startLine": 0 })).is_err());
    }

    #[test]
    fn open_file_selects_between_texts() {
        let (r, _) = place(FILE, &json!({ "startText": "let x", "endText": "}" })).unwrap();
        // The first "}" after "let x" is inside the format string.
        assert_eq!(range(r), (1, 4, 2, 17));
        let (r, _) = place(FILE, &json!({ "startText": "let", "selectToEndOfLine": true })).unwrap();
        assert_eq!(range(r), (1, 4, 1, 14));
        let (r, said) = place(FILE, &json!({ "startText": "nowhere" })).unwrap();
        assert_eq!(range(r), (0, 0, 0, 0));
        assert!(said.contains("not found"));
    }

    #[test]
    fn file_urls_escape_what_they_must() {
        assert_eq!(
            file_url(Path::new(r"C:\Users\A B\x#1.rs")),
            "file:///C:/Users/A%20B/x%231.rs"
        );
        assert_eq!(file_url(Path::new(r"\\?\C:\a")), "file:///C:/a");
    }
}
