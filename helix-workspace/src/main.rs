#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{env, time::Duration};

use gpui_cn::terminal::{
    LocalTerminalOptions, ShellIntegration, Terminal, TerminalColors, TerminalConfig,
    TerminalState, WorkingDirectory, default_key_bindings, frame::Rgb,
};
use gpui_kit::{prelude::*, *};

struct Workspace {
    terminal: Entity<TerminalState>,
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(Terminal::new("terminal", &self.terminal))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let program = args.next();
    let mut options = LocalTerminalOptions::default()
        .with_cwd(WorkingDirectory::Path(env::current_dir()?))
        .with_abnormal_exit_runtime(Duration::ZERO);
    if let Some(program) = program {
        let arguments = args
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| "terminal arguments must be Unicode")
            })
            .collect::<Result<Vec<_>, _>>()?;
        options = options
            .with_program(program, arguments)
            .with_shell_integration(ShellIntegration::None)
            .with_login(false);
    } else if cfg!(windows) {
        options = options.with_program("powershell.exe", ["-NoLogo"]);
    }

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            gpui_cn::init(cx);
            cx.bind_keys(default_key_bindings());
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                window.set_window_title("Helix Workspace");
                cx.new(|cx| {
                    let config = TerminalConfig::default()
                        .with_colors(TerminalColors::new(Rgb(255, 255, 255), Rgb(0, 0, 0)));
                    let terminal = cx.new(|cx| TerminalState::local(options, config, window, cx));
                    terminal.read(cx).focus_handle().clone().focus(window, cx);
                    cx.observe(&terminal, |_, _, cx| cx.notify()).detach();
                    cx.on_release(|workspace: &mut Workspace, cx| {
                        workspace.terminal.update(cx, TerminalState::close);
                    })
                    .detach();
                    Workspace { terminal }
                })
            })
            .expect("could not open the GPUI terminal window");
            cx.activate(true);
        });
    Ok(())
}
