//! `hxw`: control a running hx-workspace window from a shell, a script or
//! an agent hook. Prints the window's JSON response.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::ExitCode;

use hx_workspace::{
    Direction, PANE_ENV, PaneId, Placement, Request, SOCKET_ENV, StackOp, TextPos, TextRange, call,
};

const USAGE: &str = "\
usage: hxw <command> [options]

Panes default to $HX_WORKSPACE_PANE, the pane the command runs in.

  list
  spawn [--cwd DIR] [--tab | --parked | --split DIR] [--pane ID] [--percent N]
        [--no-focus] [--stack NAME] [--owner ID] [--label L] [--meta K=V]...
        [--helix]
        [-- PROGRAM ARGS...]
  show PANE [--beside ID] [--direction DIR] [--percent N] [--tab]
  park [PANE]
  focus PANE
  zoom [PANE] [--on | --off]
  send-text [--pane ID] TEXT           TEXT '-' reads stdin, less one final line break
  close [PANE]
  get-text [PANE]                      the pane's visible text
  session [--pane ID] [--title T] [--repo R] [--summary S] [--status S] [--prompted]
  attention [--pane ID] [--off]
  stack next|previous|show [--pane ID] [--name NAME]
  meta [--pane ID] [--label L] [K=V]...     an empty V removes K
  restore-as [--pane ID] [-- PROGRAM ARGS...]   what the pane runs when the
                                       window restores its session; none forgets it
  editor [PANE]                        the editor's file and selections, as JSON
  open [--pane ID] [--focus] PATH[:LINE[:COL]] [--to LINE[:COL]]
                                       open PATH in the editor, selecting up to --to

DIR is left, right, up or down. The new pane takes that side.
Spawn without a placement splits right of the pane, or opens a tab outside one.
--stack adds the pane as a member of the tab's stack NAME, creating the stack
at the split when there is none; a new member shows only when it takes focus.
--owner closes the new pane when that pane closes.
--helix runs Helix drawn by the window (hx-pane), the arguments going to it.
editor and open use PANE when it is Helix, else a Helix pane in its tab: for
open, the one started in the directory holding PATH. LINE and COL count from 1;
editor's JSON counts from 0, as language servers do.
The window is found through $HX_WORKSPACE_SOCKET or --socket PATH.";

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("hxw: {message}");
            ExitCode::from(2)
        }
    }
}

struct Args {
    items: Vec<String>,
    position: usize,
}

impl Args {
    fn next(&mut self) -> Option<String> {
        let item = self.items.get(self.position).cloned();
        self.position += 1;
        item
    }

    fn value(&mut self, flag: &str) -> Result<String, String> {
        self.next().ok_or_else(|| format!("{flag} needs a value"))
    }

    fn rest(&mut self) -> Vec<String> {
        let rest = self.items[self.position.min(self.items.len())..].to_vec();
        self.position = self.items.len();
        rest
    }
}

/// JSON with everything outside ASCII escaped, so a reader that guesses
/// the console's code page (Windows PowerShell) still gets paths right.
fn ascii_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

fn pane_id(value: &str) -> Result<PaneId, String> {
    value
        .parse()
        .map_err(|_| format!("not a pane id: {value}"))
}

fn direction(value: &str) -> Result<Direction, String> {
    match value {
        "left" => Ok(Direction::Left),
        "right" => Ok(Direction::Right),
        "up" | "top" => Ok(Direction::Up),
        "down" | "bottom" => Ok(Direction::Down),
        _ => Err(format!("not a direction: {value}")),
    }
}

fn field(value: &str) -> Result<(String, String), String> {
    let (k, v) = value
        .split_once('=')
        .ok_or_else(|| format!("expected KEY=VALUE: {value}"))?;
    Ok((k.to_owned(), v.to_owned()))
}

fn percent(value: &str) -> Result<u8, String> {
    match value.parse::<u8>() {
        Ok(n) if (1..=99).contains(&n) => Ok(n),
        _ => Err(format!("percent must be 1 to 99: {value}")),
    }
}

/// `LINE[:COL]`, counting from 1, as a position counting from 0.
fn position(value: &str) -> Option<TextPos> {
    let (line, column) = match value.split_once(':') {
        Some((line, column)) => (line, Some(column)),
        None => (value, None),
    };
    let from_one = |v: &str| v.parse::<u32>().ok().map(|n| n.saturating_sub(1));
    Some(TextPos {
        line: from_one(line)?,
        column: match column {
            Some(c) => from_one(c)?,
            None => 0,
        },
    })
}

/// `PATH[:LINE[:COL]]` split into the path and its position. A drive
/// letter's colon stays part of the path.
fn location(value: &str) -> (&str, Option<TextPos>) {
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut path = value;
    let mut numbers = Vec::new();
    while numbers.len() < 2 {
        match path.rsplit_once(':') {
            Some((rest, n)) if is_number(n) && !rest.is_empty() => {
                numbers.insert(0, n);
                path = rest;
            }
            _ => break,
        }
    }
    if numbers.is_empty() {
        return (value, None);
    }
    (path, position(&numbers.join(":")))
}

fn run() -> Result<ExitCode, String> {
    let mut args = Args {
        items: std::env::args().skip(1).collect(),
        position: 0,
    };
    let mut socket = std::env::var_os(SOCKET_ENV).map(PathBuf::from);
    let mut command = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = Some(args.value("--socket")?.into()),
            "-h" | "--help" | "help" => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            _ => {
                command = Some(arg);
                break;
            }
        }
    }
    let Some(command) = command else {
        eprintln!("{USAGE}");
        return Ok(ExitCode::from(2));
    };
    let own_pane = std::env::var(PANE_ENV).ok().and_then(|v| v.parse().ok());
    let request = parse(&command, &mut args, own_pane)?;
    let socket = socket.ok_or_else(|| {
        format!("no window: run inside hx-workspace or set {SOCKET_ENV} or --socket")
    })?;
    let response = call(&socket, &request)
        .map_err(|e| match e.kind() {
            // A version mismatch, already explained.
            std::io::ErrorKind::Other => e.to_string(),
            _ => format!("could not reach {}: {e}", socket.display()),
        })?;
    if let Some(error) = &response.error {
        eprintln!("hxw: {error}");
        return Ok(ExitCode::FAILURE);
    }
    if let Some(list) = &response.list {
        let json = serde_json::to_string_pretty(list).unwrap_or_default();
        println!("{}", ascii_json(&json));
    } else if let Some(editor) = &response.editor {
        let json = serde_json::to_string_pretty(editor).unwrap_or_default();
        println!("{}", ascii_json(&json));
    } else if let Some(text) = &response.text {
        println!("{text}");
    } else if let Some(pane) = response.pane {
        println!("{pane}");
    }
    Ok(ExitCode::SUCCESS)
}

fn parse(command: &str, args: &mut Args, own: Option<PaneId>) -> Result<Request, String> {
    let need = |pane: Option<PaneId>| pane.ok_or("no pane given and not running in one");
    Ok(match command {
        "list" => Request::List,
        "spawn" => {
            let mut cwd = None;
            let mut placement = None;
            let mut split_dir = None;
            let mut target = own;
            let mut pct = None;
            let mut focus = true;
            let mut stack = None;
            let mut owner = None;
            let mut label = None;
            let mut meta = BTreeMap::new();
            let mut helix = false;
            let mut argv = Vec::new();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--cwd" => cwd = Some(PathBuf::from(args.value("--cwd")?)),
                    "--tab" => placement = Some(Placement::Tab),
                    "--parked" => placement = Some(Placement::Parked),
                    "--split" => split_dir = Some(direction(&args.value("--split")?)?),
                    "--pane" => target = Some(pane_id(&args.value("--pane")?)?),
                    "--percent" => pct = Some(percent(&args.value("--percent")?)?),
                    "--no-focus" => focus = false,
                    "--stack" => stack = Some(args.value("--stack")?),
                    "--helix" => helix = true,
                    "--owner" => owner = Some(pane_id(&args.value("--owner")?)?),
                    "--label" => label = Some(args.value("--label")?),
                    "--meta" => {
                        let (k, v) = field(&args.value("--meta")?)?;
                        meta.insert(k, v);
                    }
                    "--" => {
                        argv = args.rest();
                        break;
                    }
                    // An option this hxw does not know (say, from a newer
                    // script) must fail, not start a program named after it.
                    other if other.starts_with('-') => {
                        return Err(format!("unknown option: {other} (put the program after --)"));
                    }
                    other => {
                        argv.push(other.to_owned());
                        argv.extend(args.rest());
                        break;
                    }
                }
            }
            let placement = match (placement, split_dir) {
                (Some(p), None) => p,
                (Some(_), Some(_)) => return Err("--split cannot go with --tab or --parked".into()),
                (None, Some(direction)) => Placement::Split {
                    pane: target,
                    direction,
                    percent: pct,
                },
                (None, None) if target.is_some() => Placement::Split {
                    pane: target,
                    direction: Direction::Right,
                    percent: pct,
                },
                (None, None) => Placement::Tab,
            };
            Request::Spawn {
                cwd,
                argv,
                placement,
                focus,
                stack,
                owner,
                label,
                meta,
                helix,
            }
        }
        "show" => {
            let pane = pane_id(&args.value("show")?)?;
            let mut beside = None;
            let mut dir = Direction::Right;
            let mut pct = None;
            let mut tab = false;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--beside" => beside = Some(pane_id(&args.value("--beside")?)?),
                    "--direction" => dir = direction(&args.value("--direction")?)?,
                    "--percent" => pct = Some(percent(&args.value("--percent")?)?),
                    "--tab" => tab = true,
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            if beside.is_none() && !tab {
                beside = own;
            }
            Request::Show {
                pane,
                beside,
                direction: dir,
                percent: pct,
                tab,
            }
        }
        "park" | "close" | "focus" | "zoom" | "get-text" => {
            let mut pane = own;
            let mut zoom = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--on" => zoom = Some(true),
                    "--off" => zoom = Some(false),
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    other => pane = Some(pane_id(other)?),
                }
            }
            let pane = need(pane)?;
            match command {
                "park" => Request::Park { pane },
                "close" => Request::Close { pane },
                "focus" => Request::Focus { pane },
                "get-text" => Request::GetText { pane },
                _ => Request::Zoom { pane, zoom },
            }
        }
        "send-text" => {
            let mut pane = own;
            let mut text = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    _ => text = Some(arg),
                }
            }
            let mut text = text.ok_or("send-text needs TEXT")?;
            if text == "-" {
                text.clear();
                std::io::stdin()
                    .read_to_string(&mut text)
                    .map_err(|e| format!("reading stdin: {e}"))?;
                // Windows PowerShell pipes a byte order mark first, which the
                // shell in the pane would take as part of the command.
                if let Some(rest) = text.strip_prefix('\u{feff}') {
                    text = rest.to_owned();
                }
                // A shell piping text adds a line break, which would press Enter.
                if text.ends_with("\r\n") {
                    text.truncate(text.len() - 2);
                } else if text.ends_with('\n') {
                    text.pop();
                }
            }
            Request::SendText {
                pane: need(pane)?,
                text,
            }
        }
        "session" => {
            let mut pane = own;
            let (mut title, mut repo, mut summary, mut status) = (None, None, None, None);
            let mut prompted = false;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    "--title" => title = Some(args.value("--title")?),
                    "--repo" => repo = Some(args.value("--repo")?),
                    "--summary" => summary = Some(args.value("--summary")?),
                    "--status" => status = Some(args.value("--status")?),
                    "--prompted" => prompted = true,
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            Request::Session {
                pane: need(pane)?,
                title,
                repo,
                summary,
                status,
                prompted,
            }
        }
        "attention" => {
            let mut pane = own;
            let mut on = true;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    "--off" => on = false,
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            Request::Attention {
                pane: need(pane)?,
                on,
            }
        }
        "stack" => {
            let op = match args.next().as_deref() {
                Some("next") => StackOp::Next,
                Some("previous" | "prev") => StackOp::Previous,
                Some("show") => StackOp::Show,
                _ => return Err("stack needs next, previous or show".into()),
            };
            let mut pane = own;
            let mut name = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    "--name" => name = Some(args.value("--name")?),
                    other => pane = Some(pane_id(other)?),
                }
            }
            Request::Stack {
                pane: need(pane)?,
                name,
                op,
            }
        }
        "restore-as" => {
            let mut pane = own;
            let mut argv = Vec::new();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    "--" => {
                        argv = args.rest();
                        break;
                    }
                    other => return Err(format!("unknown option: {other} (put the program after --)")),
                }
            }
            Request::RestoreAs {
                pane: need(pane)?,
                argv,
            }
        }
        "meta" => {
            let mut pane = own;
            let mut label = None;
            let mut set = BTreeMap::new();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    "--label" => label = Some(args.value("--label")?),
                    other => {
                        let (k, v) = field(other)?;
                        set.insert(k, v);
                    }
                }
            }
            Request::Meta {
                pane: need(pane)?,
                set,
                label,
            }
        }
        "editor" => {
            let mut pane = own;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    other => pane = Some(pane_id(other)?),
                }
            }
            Request::Editor { pane: need(pane)? }
        }
        "open" => {
            let mut pane = own;
            let mut focus = false;
            let mut target = None;
            let mut to = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pane" => pane = Some(pane_id(&args.value("--pane")?)?),
                    "--focus" => focus = true,
                    "--to" => to = Some(args.value("--to")?),
                    _ => target = Some(arg),
                }
            }
            let target = target.ok_or("open needs PATH")?;
            let (path, start) = location(&target);
            let start = start.unwrap_or_default();
            let end = match to {
                Some(to) => position(&to).ok_or_else(|| format!("--to needs LINE[:COL]: {to}"))?,
                None => start,
            };
            let path = std::path::absolute(path).map_err(|e| format!("{target}: {e}"))?;
            Request::Open {
                pane: need(pane)?,
                path,
                selection: Some(TextRange { start, end }),
                focus,
            }
        }
        other => return Err(format!("unknown command: {other}\n\n{USAGE}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_split_off_line_and_column() {
        let at = |line, column| Some(TextPos { line, column });
        assert_eq!(location(r"C:\repo\a.rs"), (r"C:\repo\a.rs", None));
        assert_eq!(location(r"C:\repo\a.rs:12"), (r"C:\repo\a.rs", at(11, 0)));
        assert_eq!(location("src/a.rs:12:5"), ("src/a.rs", at(11, 4)));
        assert_eq!(location("a.rs:x:5"), ("a.rs:x", at(4, 0)));
        assert_eq!(position("7"), at(6, 0));
        assert_eq!(position("0:0"), at(0, 0));
        assert_eq!(position("x"), None);
    }
}
