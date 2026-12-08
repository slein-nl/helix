//! The control protocol shared by the `hx-workspace` window and the `hxw`
//! command-line client.
//!
//! The window listens on a Unix domain socket (AF_UNIX, which Windows 10
//! and later support too). Each request is one line of JSON and gets one
//! line of JSON back. Every pane started by the window gets the socket path
//! in `HX_WORKSPACE_SOCKET` and its own id in `HX_WORKSPACE_PANE`, so
//! scripts and agent hooks running inside a pane can address it.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const SOCKET_ENV: &str = "HX_WORKSPACE_SOCKET";
pub const PANE_ENV: &str = "HX_WORKSPACE_PANE";

/// The protocol's version, sent with every request and response as `"v"`.
/// Bump it whenever a request or response changes shape, so an `hxw` and a
/// window from different builds say so instead of misreading each other.
pub const PROTOCOL: u32 = 1;

pub type PaneId = u64;

/// Where a new or shown pane goes relative to an existing one. The new
/// pane takes the named side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Left,
    #[default]
    Right,
    Up,
    Down,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Placement {
    /// A new tab of its own.
    Tab,
    /// Split `pane` (default: the focused pane) and take `percent` of it.
    Split {
        pane: Option<PaneId>,
        direction: Direction,
        percent: Option<u8>,
    },
    /// Running but not shown anywhere.
    Parked,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    List,
    Spawn {
        cwd: Option<PathBuf>,
        /// Program and arguments; empty starts the default shell.
        argv: Vec<String>,
        placement: Placement,
        /// Move keyboard focus to the new pane.
        focus: bool,
        /// Add the pane to the tab's stack of this name, as a new member,
        /// instead of placing it. A stack that does not exist yet is created
        /// at `placement`, which must then be a split.
        #[serde(default)]
        stack: Option<String>,
        /// Close the new pane when this pane closes.
        #[serde(default)]
        owner: Option<PaneId>,
        /// A short name for the pane, shown for its stack member.
        #[serde(default)]
        label: Option<String>,
        /// Free-form fields for scripts to find the pane by.
        #[serde(default)]
        meta: BTreeMap<String, String>,
        /// Run Helix drawn natively (`hx-pane`), with `argv` as its
        /// arguments, instead of a program in a terminal.
        #[serde(default)]
        helix: bool,
    },
    /// Move a pane (typically a parked one) beside `beside`, or into a tab
    /// of its own when `beside` is `None` and `tab` is set.
    Show {
        pane: PaneId,
        beside: Option<PaneId>,
        direction: Direction,
        percent: Option<u8>,
        tab: bool,
    },
    Park { pane: PaneId },
    Focus { pane: PaneId },
    Zoom { pane: PaneId, zoom: Option<bool> },
    SendText { pane: PaneId, text: String },
    Close { pane: PaneId },
    /// Update the session shown on the bar for the tab containing `pane`.
    /// Unset fields keep their value; an empty string clears one.
    Session {
        pane: PaneId,
        title: Option<String>,
        repo: Option<String>,
        summary: Option<String>,
        status: Option<String>,
        /// Mark the session as just prompted, moving it to the front.
        prompted: bool,
    },
    Attention { pane: PaneId, on: bool },
    /// Change which member a stack shows. `name` picks the stack in the
    /// tab of `pane`; without it, the stack containing `pane`, else the
    /// tab's only stack.
    Stack {
        pane: PaneId,
        name: Option<String>,
        op: StackOp,
    },
    /// The pane's visible text, as of its last frame.
    GetText { pane: PaneId },
    /// What to run for `pane` when the window restores its session, in
    /// place of what started it; empty forgets it. For an agent, its resume
    /// command.
    RestoreAs { pane: PaneId, argv: Vec<String> },
    /// Set fields on a pane; an empty value removes the field.
    Meta {
        pane: PaneId,
        set: BTreeMap<String, String>,
        label: Option<String>,
    },
    /// What the editor for `pane` shows: its focused document and
    /// selections. The editor is chosen as for [`Request::Open`], with no
    /// path to match.
    Editor { pane: PaneId },
    /// Open `path` (absolute) in the editor for `pane`, select `selection`
    /// (a cursor at the start without one), and show that editor. The editor
    /// is `pane` when it is a Helix pane; otherwise, of the Helix panes in
    /// its tab, the one whose directory holds `path` most closely, then one
    /// on screen, then the one shown last.
    Open {
        pane: PaneId,
        path: PathBuf,
        selection: Option<TextRange>,
        /// Move keyboard focus to the editor.
        #[serde(default)]
        focus: bool,
    },
}

/// A place in a document: zero-based line, and zero-based column in
/// characters (Unicode scalar values).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextPos {
    pub line: u32,
    pub column: u32,
}

/// A stretch of a document, `end` exclusive; a cursor has `start == end`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextRange {
    pub start: TextPos,
    pub end: TextPos,
}

/// An editor's focused document and selections.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorInfo {
    /// The Helix pane.
    pub pane: PaneId,
    pub cwd: PathBuf,
    /// `None` for a buffer with no file.
    pub path: Option<PathBuf>,
    /// The document has changes not yet written.
    pub modified: bool,
    pub selections: Vec<TextRange>,
    /// Index of the primary selection.
    pub primary: usize,
    /// The primary selection's text, empty for a cursor; long selections
    /// are cut to their first 64 KiB.
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StackOp {
    Next,
    Previous,
    /// Show the member containing the request's pane.
    Show,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// The window's [`PROTOCOL`]; missing from windows that predate it.
    #[serde(default, rename = "v")]
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<Listing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor: Option<EditorInfo>,
}

impl Response {
    pub fn ok() -> Self {
        Self::default()
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            ..Self::default()
        }
    }

    pub fn pane(pane: PaneId) -> Self {
        Self {
            pane: Some(pane),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    pub panes: Vec<PaneInfo>,
    /// Tabs in session-bar order, most recently prompted first.
    pub tabs: Vec<TabInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaneInfo {
    pub id: PaneId,
    /// The tab showing the pane, `None` when parked.
    pub tab: Option<u64>,
    pub title: String,
    pub cwd: Option<PathBuf>,
    /// The newest process in the pane's tree, such as `hx` or `dotnet`
    /// started from the shell, or the shell itself at its prompt.
    pub foreground: Option<Foreground>,
    /// Something other than a shell is in front: the pane is running a
    /// command rather than waiting at a prompt.
    pub busy: bool,
    pub alive: bool,
    pub focused: bool,
    pub owner: Option<PaneId>,
    pub label: String,
    pub meta: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Foreground {
    pub pid: u32,
    pub name: String,
    pub shell: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabInfo {
    pub id: u64,
    pub active: bool,
    pub panes: Vec<PaneId>,
    pub title: String,
    pub repo: String,
    pub summary: String,
    pub status: String,
    pub attention: bool,
    pub stacks: Vec<StackInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StackInfo {
    pub name: String,
    /// The panes of each member, in order.
    pub members: Vec<Vec<PaneId>>,
    pub current: usize,
}

/// Where a window with process id `pid` listens.
pub fn socket_path(pid: u32) -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
    }
    .unwrap_or_else(std::env::temp_dir);
    base.join("hx-workspace").join(format!("gui-{pid}.sock"))
}

#[cfg(windows)]
pub use uds_windows::{UnixListener, UnixStream};

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener, UnixStream};

/// Send one request and wait for its response. A window speaking another
/// version of the protocol is an error, as is one that predates versions.
pub fn call(socket: &Path, request: &Request) -> io::Result<Response> {
    let mut stream = UnixStream::connect(socket)?;
    let mut message = serde_json::to_value(request)?;
    message["v"] = PROTOCOL.into();
    let mut line = message.to_string();
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    if reply.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the workspace closed the connection",
        ));
    }
    let response: Response = serde_json::from_str(&reply)?;
    if response.version != PROTOCOL {
        return Err(io::Error::other(format!(
            "hxw speaks protocol version {PROTOCOL} and the window {}: use the \
             hxw.exe next to the running hx-workspace.exe, or restart the window",
            version_name(response.version)
        )));
    }
    Ok(response)
}

fn version_name(version: u32) -> String {
    match version {
        0 => "an older version".into(),
        v => format!("version {v}"),
    }
}

/// Longest socket path AF_UNIX takes (`sun_path` is 108 bytes, with the
/// terminating NUL).
const SOCKET_PATH_MAX: usize = 107;

/// Listen on `socket` and hand each request to `handle`, which runs on the
/// connection's thread and blocks until the window answers.
pub fn serve(
    socket: &Path,
    handle: impl Fn(Request) -> Response + Clone + Send + 'static,
) -> io::Result<()> {
    let length = socket.as_os_str().len();
    if length > SOCKET_PATH_MAX {
        return Err(io::Error::other(format!(
            "the control socket path {} is {length} characters, more than the \
             {SOCKET_PATH_MAX} a Unix socket allows; point LOCALAPPDATA \
             (XDG_RUNTIME_DIR elsewhere) at a shorter folder",
            socket.display()
        )));
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A socket left by a window that crashed.
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)?;
    std::thread::Builder::new()
        .name("hx-workspace-ipc".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let handle = handle.clone();
                std::thread::spawn(move || {
                    let _ = connection(stream, handle);
                });
            }
        })?;
    Ok(())
}

fn connection(stream: UnixStream, handle: impl Fn(Request) -> Response) -> io::Result<()> {
    let mut writer = stream.try_clone()?;
    for line in BufReader::new(stream).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let mut response = answer(&line, &handle);
        response.version = PROTOCOL;
        let mut out = serde_json::to_string(&response)?;
        out.push('\n');
        writer.write_all(out.as_bytes())?;
        writer.flush()?;
    }
    Ok(())
}

fn answer(line: &str, handle: &impl Fn(Request) -> Response) -> Response {
    let mut message: serde_json::Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(error) => return Response::error(format!("bad request: {error}")),
    };
    let version = message
        .as_object_mut()
        .and_then(|fields| fields.remove("v"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    if version != PROTOCOL {
        return Response::error(format!(
            "this window speaks protocol version {PROTOCOL} and hxw {}: use the \
             hxw.exe next to the running hx-workspace.exe",
            version_name(version)
        ));
    }
    match serde_json::from_value::<Request>(message) {
        Ok(request) => handle(request),
        Err(error) => Response::error(format!("bad request: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo(request: Request) -> Response {
        match request {
            Request::Focus { pane } => Response::pane(pane),
            _ => Response::ok(),
        }
    }

    #[test]
    fn versions_must_match() {
        let ok = answer(r#"{"cmd":"focus","pane":3,"v":1}"#, &echo);
        assert_eq!(ok.pane, Some(3));
        let old = answer(r#"{"cmd":"focus","pane":3}"#, &echo);
        assert!(old.error.unwrap().contains("an older version"));
        let newer = answer(r#"{"cmd":"focus","pane":3,"v":99}"#, &echo);
        assert!(newer.error.unwrap().contains("version 99"));
    }

    #[test]
    fn long_socket_paths_are_refused() {
        let long = std::env::temp_dir().join("x".repeat(120)).join("gui.sock");
        let error = serve(&long, echo).unwrap_err();
        assert!(error.to_string().contains("shorter folder"));
    }
}
