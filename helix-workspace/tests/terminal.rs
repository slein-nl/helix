use std::time::{Duration, Instant};

use gpui_cn::terminal::{
    Engine, EngineOptions, FrameSink, FrameSource, LocalPty, LocalTerminalOptions,
    ShellIntegration, StartOptions, TerminalInput, TerminalStatus,
};

// Exercise the PTY even on Windows builders that lack an interactive desktop.
// The child must process our input after a burst and produce a new screen.
#[test]
fn interactive_shell_responds_after_output_burst() {
    #[cfg(windows)]
    let options = LocalTerminalOptions::default().with_program(
        "powershell.exe",
        [
            "-NoProfile",
            "-NoLogo",
            "-Command",
            "[Console]::WriteLine(('output' + [Environment]::NewLine) * 20000); \
          [Console]::WriteLine('READY'); $line = [Console]::ReadLine(); \
          [Console]::WriteLine('received-' + $line)",
        ],
    );
    #[cfg(unix)]
    let options = LocalTerminalOptions::default().with_program(
        "sh",
        [
            "-c",
            "awk 'BEGIN { for (i=0;i<20000;i++) print \"output\" }'; \
                echo READY; read -r line; echo received-\"$line\"",
        ],
    );
    let engine = Engine::new(
        LocalPty::new(options.with_shell_integration(ShellIntegration::None)),
        EngineOptions::default(),
    );
    let (sink, _wake) = FrameSink::new();
    let handle = Box::new(engine)
        .start(sink.clone(), StartOptions::default())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut sent = false;
    let mut last_screen = String::new();
    loop {
        if let Some(snapshot) = sink.take() {
            last_screen = snapshot.frame.text();
            if last_screen.contains("received-ping") {
                return;
            }
            assert!(
                matches!(
                    snapshot.status,
                    TerminalStatus::Live | TerminalStatus::Starting
                ),
                "unexpected terminal status {:?}, screen {last_screen:?}",
                snapshot.status
            );
            if !sent && last_screen.contains("READY") {
                handle.input(TerminalInput::Text("ping\r".into())).unwrap();
                sent = true;
            }
            handle.request_frame();
        }
        assert!(
            Instant::now() < deadline,
            "terminal stalled, screen {last_screen:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
