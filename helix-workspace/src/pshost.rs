//! A warm Windows PowerShell for the scripts bindings run.
//!
//! Windows PowerShell takes 0.6 to 1.5 seconds to start, and parsing a long
//! script adds more, so a binding that runs `powershell.exe -File x.ps1`
//! waits that long on every press. With `"powershell_host": true` such
//! commands run instead in one PowerShell the window keeps running, which
//! caches parsed scripts: they start in milliseconds.
//!
//! The host reads one JSON request per line on stdin (script, arguments,
//! environment, directory), runs `& script args` with all its output
//! captured, and answers with one line: a marker, then JSON with the
//! output, the error output and the exit code. `exit` in the script ends
//! only the script. Requests run one at a time; one that takes longer than
//! [`TIMEOUT`] is abandoned and the host started again.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

/// How long a request may run before the host is restarted.
const TIMEOUT: Duration = Duration::from_secs(60);
/// What starts an answer line, so stray output is never taken for one.
const MARKER: &str = "\u{1}hx-pshost ";

const HOST: &str = r#"
$ErrorActionPreference = 'Continue'
$utf8 = New-Object Text.UTF8Encoding $false
[Console]::InputEncoding = $utf8
[Console]::OutputEncoding = $utf8
$answers = [Console]::Out
function Format-Arg([string]$a) {
    # A -Name stays bare so it binds to the parameter, as -File would.
    if ($a -match '^-[A-Za-z][\w-]*:?$') { $a } else { "'" + $a.Replace("'", "''") + "'" }
}
while ($null -ne ($line = [Console]::In.ReadLine())) {
    $request = $line | ConvertFrom-Json
    foreach ($p in $request.env.PSObject.Properties) {
        [Environment]::SetEnvironmentVariable($p.Name, $p.Value)
    }
    Set-Location -LiteralPath $request.cwd
    [Environment]::CurrentDirectory = $request.cwd
    $text = '& ' + (Format-Arg $request.script) + ' ' + ((@($request.args) | ForEach-Object { Format-Arg $_ }) -join ' ')
    # What the script writes to the console itself is its output too, and
    # must not run into the answer.
    $direct = New-Object IO.StringWriter
    $err = New-Object IO.StringWriter
    $stderr = [Console]::Error
    [Console]::SetOut($direct)
    [Console]::SetError($err)
    $global:LASTEXITCODE = 0
    $out = ''
    $code = 0
    try {
        $out = & ([scriptblock]::Create($text)) *>&1 | Out-String -Width 100000
        $code = $global:LASTEXITCODE
        if ($null -eq $code) { $code = 0 }
    } catch {
        $err.WriteLine($_.ToString())
        $code = 1
    } finally {
        [Console]::SetOut($answers)
        [Console]::SetError($stderr)
    }
    $answer = @{ out = $direct.ToString() + "$out"; err = $err.ToString(); code = [int]$code } | ConvertTo-Json -Compress
    $answers.WriteLine()
    $answers.WriteLine([char]1 + 'hx-pshost ' + $answer)
    $answers.Flush()
}
"#;

/// A script to run and how.
pub struct Job {
    pub script: String,
    pub args: Vec<String>,
    /// Variables to set; `None` removes one.
    pub env: Vec<(String, Option<String>)>,
    pub cwd: PathBuf,
}

/// What the script printed and how it ended.
pub struct Reply {
    pub out: String,
    pub err: String,
    pub code: i32,
}

type Answer = async_channel::Sender<Result<Reply, String>>;

/// The running host, started on the first job (or [`PsHost::warm`]).
pub struct PsHost {
    jobs: mpsc::Sender<(Option<Job>, Option<Answer>)>,
}

impl PsHost {
    pub fn new() -> Self {
        let (jobs, queue) = mpsc::channel::<(Option<Job>, Option<Answer>)>();
        thread::Builder::new()
            .name("powershell-host".into())
            .spawn(move || {
                let mut host: Option<Running> = None;
                for (job, answer) in queue {
                    let result = match job {
                        Some(job) => run(&mut host, &job),
                        None => start_if_needed(&mut host).map(|_| Reply {
                            out: String::new(),
                            err: String::new(),
                            code: 0,
                        }),
                    };
                    if let Some(answer) = answer {
                        let _ = answer.send_blocking(result);
                    }
                }
                if let Some(mut running) = host {
                    let _ = running.child.kill();
                }
            })
            .expect("could not start the PowerShell host thread");
        Self { jobs }
    }

    /// Start PowerShell now, so the first job does not wait for it.
    pub fn warm(&self) {
        let _ = self.jobs.send((None, None));
    }

    /// Run `job`; its result arrives on the channel.
    pub fn ask(&self, job: Job) -> async_channel::Receiver<Result<Reply, String>> {
        let (answer, result) = async_channel::bounded(1);
        if self.jobs.send((Some(job), Some(answer))).is_err() {
            let (_, dead) = async_channel::bounded(1);
            return dead;
        }
        result
    }
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    answers: mpsc::Receiver<String>,
}

fn start_if_needed(host: &mut Option<Running>) -> Result<(), String> {
    if let Some(running) = host
        && matches!(running.child.try_wait(), Ok(None))
    {
        return Ok(());
    }
    *host = Some(start()?);
    Ok(())
}

fn start() -> Result<Running, String> {
    let encoded: String = {
        let wide: Vec<u8> = HOST.encode_utf16().flat_map(u16::to_le_bytes).collect();
        base64(&wide)
    };
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NoLogo", "-NonInteractive", "-ExecutionPolicy", "Bypass"])
        .args(["-EncodedCommand", &encoded])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("powershell.exe: {e}"))?;
    let stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (lines, answers) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            // Anywhere in the line: a program the script ran may have
            // written to the console without ending its line.
            if let Some(at) = line.find(MARKER)
                && lines.send(line[at + MARKER.len()..].to_owned()).is_err()
            {
                break;
            }
        }
    });
    Ok(Running {
        child,
        stdin,
        answers,
    })
}

fn run(host: &mut Option<Running>, job: &Job) -> Result<Reply, String> {
    start_if_needed(host)?;
    let running = host.as_mut().expect("just started");
    let env: serde_json::Map<String, Value> = job
        .env
        .iter()
        .map(|(name, value)| (name.clone(), value.clone().map_or(Value::Null, Value::String)))
        .collect();
    let request = json!({
        "script": job.script,
        "args": job.args,
        "env": env,
        "cwd": job.cwd.to_string_lossy(),
    });
    let sent = writeln!(running.stdin, "{request}").and_then(|()| running.stdin.flush());
    let answer = match sent {
        Ok(()) => running.answers.recv_timeout(TIMEOUT).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => format!("{} took over a minute", job.script),
            mpsc::RecvTimeoutError::Disconnected => "PowerShell exited".to_owned(),
        }),
        Err(e) => Err(format!("PowerShell: {e}")),
    };
    let answer = match answer {
        Ok(answer) => answer,
        Err(e) => {
            // Start afresh next time.
            if let Some(mut running) = host.take() {
                let _ = running.child.kill();
            }
            return Err(e);
        }
    };
    let value: Value = serde_json::from_str(&answer).map_err(|e| format!("PowerShell answered badly: {e}"))?;
    Ok(Reply {
        out: value["out"].as_str().unwrap_or_default().to_owned(),
        err: value["err"].as_str().unwrap_or_default().to_owned(),
        code: value["code"].as_i64().unwrap_or(0) as i32,
    })
}

/// The script and its arguments when `argv` runs a script with Windows
/// PowerShell and nothing the host would do differently: only
/// `-NoProfile`, `-NoLogo`, `-NonInteractive`, `-ExecutionPolicy X` and
/// `-WindowStyle X` before `-File`.
pub fn script_of(argv: &[String]) -> Option<(String, Vec<String>)> {
    let (program, args) = argv.split_first()?;
    let name = std::path::Path::new(program).file_name()?.to_string_lossy().to_lowercase();
    if name != "powershell.exe" && name != "powershell" {
        return None;
    }
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_lowercase().as_str() {
            "-noprofile" | "-nologo" | "-noninteractive" => {}
            "-executionpolicy" | "-windowstyle" => {
                args.next()?;
            }
            "-file" => {
                let script = args.next()?.clone();
                return Some((script, args.cloned().collect()));
            }
            _ => return None,
        }
    }
    None
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(TABLE[(n >> shift) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn only_plain_script_runs_are_taken() {
        assert_eq!(
            script_of(&argv("powershell.exe -NoProfile -ExecutionPolicy Bypass -File a.ps1 key send -Json")),
            Some(("a.ps1".into(), argv("key send -Json")))
        );
        assert_eq!(script_of(&argv("C:/x/POWERSHELL.EXE -File a.ps1")), Some(("a.ps1".into(), vec![])));
        assert_eq!(script_of(&argv("powershell.exe -NoExit -File a.ps1")), None);
        assert_eq!(script_of(&argv("powershell.exe -Command a")), None);
        assert_eq!(script_of(&argv("pwsh -File a.ps1")), None);
    }

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b"M"), "TQ==");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"Man"), "TWFu");
    }

    /// Runs Windows PowerShell; `cargo test -- --ignored` on Windows.
    #[test]
    #[ignore]
    fn the_host_runs_scripts_and_survives_their_exit() {
        let dir = std::env::temp_dir().join(format!("pshost-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("t.ps1");
        std::fs::write(
            &script,
            "param([Parameter(Position=0)][string]$A, [switch]$Json)\r\n\
             [Console]::Out.Write('direct ')\r\n\
             \"a=$A json=$Json x=$env:PSHOST_TEST\"\r\n\
             if ($A -eq 'fail') { [Console]::Error.WriteLine('bad'); exit 3 }\r\n",
        )
        .unwrap();
        let host = PsHost::new();
        let job = |args: &str, value: Option<&str>| Job {
            script: script.to_string_lossy().into_owned(),
            args: argv(args),
            env: vec![("PSHOST_TEST".into(), value.map(str::to_owned))],
            cwd: dir.clone(),
        };
        let reply = host.ask(job("it's -Json", Some("1"))).recv_blocking().unwrap().unwrap();
        // Writing to the console directly, without a line break, neither
        // gets lost nor spoils the answer.
        assert_eq!(reply.out.trim(), "direct a=it's json=True x=1");
        let reply = host.ask(job("fail", None)).recv_blocking().unwrap().unwrap();
        assert_eq!(
            (reply.out.trim(), reply.err.trim(), reply.code),
            ("direct a=fail json=False x=", "bad", 3)
        );
        let reply = host.ask(job("again", None)).recv_blocking().unwrap().unwrap();
        assert_eq!(reply.code, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
