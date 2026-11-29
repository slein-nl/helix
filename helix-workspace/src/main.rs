#![cfg_attr(windows, windows_subsystem = "windows")]

mod config;
mod helix;
mod layout;
mod panel;
mod session;
mod workspace;

use std::env;
use std::path::PathBuf;

use gpui_cn::terminal::{
    TerminalAppearance, TerminalColors, TerminalConfig, default_key_bindings,
    frame::Rgb,
};
use gpui_kit::{prelude::*, *};
use hx_workspace::{Response, socket_path};

use workspace::{Ask, Startup, Workspace};

// Match the WezTerm and Windows Terminal profile used for comparison:
// Cascadia Mono 13pt, the Campbell palette and a steady bar cursor.
fn campbell() -> TerminalColors {
    const PALETTE: [u32; 16] = [
        0x0C0C0C, 0xC50F1F, 0x13A10E, 0xC19C00, 0x0037DA, 0x881798, 0x3A96DD, 0xCCCCCC,
        0x767676, 0xE74856, 0x16C60C, 0xF9F1A5, 0x3B78FF, 0xB4009E, 0x61D6D6, 0xF2F2F2,
    ];
    let rgb = |c: u32| Rgb((c >> 16) as u8, (c >> 8) as u8, c as u8);
    PALETTE.iter().enumerate().fold(
        TerminalColors::new(rgb(0xCCCCCC), rgb(0x0C0C0C))
            .with_cursor(rgb(0xFFFFFF))
            .with_selection(rgb(0xFFFFFF), rgb(0x0C0C0C)),
        |colors, (index, &color)| colors.with_palette_entry(index as u8, rgb(color)),
    )
}

fn cascadia() -> TerminalAppearance {
    TerminalAppearance::default()
        .with_font_family("Cascadia Mono")
        // 13pt at 96 DPI; GPUI sizes are logical pixels.
        .with_font_size(px(13.0 * 96.0 / 72.0))
        .with_padding(px(8.0))
        // No cursor shape here: the appearance's would override the one a
        // program asks for. Terminals default to a bar instead (see
        // `workspace::DefaultCursor`), and Helix sets its own.
        .with_cursor_blink(Some(false))
}

fn main() -> std::process::ExitCode {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        report(&format!("Helix Workspace stopped:\n\n{info}"));
    }));
    match start() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // The window has no console to print to.
            report(&format!("Helix Workspace could not start:\n\n{error}"));
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn report(message: &str) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            window: *mut std::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            kind: u32,
        ) -> i32;
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    const MB_ICONERROR: u32 = 0x10;
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide(message).as_ptr(),
            wide("Helix Workspace").as_ptr(),
            MB_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn report(message: &str) {
    eprintln!("{message}");
}

fn start() -> Result<(), Box<dyn std::error::Error>> {
    // hx-workspace [--config PATH] [PROGRAM ARGS...]: the first tab runs
    // PROGRAM, else the config's tab program, else the shell.
    let mut args = env::args_os().skip(1).peekable();
    let mut config_path = config::default_path();
    let mut fresh = false;
    loop {
        if args.peek().is_some_and(|a| a == "--config") {
            args.next();
            config_path = Some(PathBuf::from(args.next().ok_or("--config needs a path")?));
        } else if args.peek().is_some_and(|a| a == "--fresh") {
            // Start clean instead of restoring the last session.
            args.next();
            fresh = true;
        } else {
            break;
        }
    }
    let argv = args
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "terminal arguments must be Unicode")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let settings = config::load(config_path.as_deref());
    // A program on the command line starts a one-off window: it neither
    // restores the last session nor saves over it.
    let session = (argv.is_empty() && settings.restore).then(session::path);
    let restore = session
        .as_deref()
        .filter(|_| !fresh)
        .and_then(session::load);
    let startup = match (&settings.tab, argv.is_empty()) {
        (Some(tab), true) => Startup {
            argv: tab.argv.clone(),
            cwd: tab.cwd.clone(),
            restore,
            session,
        },
        _ => Startup {
            argv,
            cwd: None,
            restore,
            session,
        },
    };
    let launch_dir = env::current_dir()?;

    // Control requests arrive on connection threads and are answered by the
    // window on the UI thread.
    let socket = socket_path(std::process::id());
    let (ask, requests) = async_channel::unbounded::<Ask>();
    hx_workspace::serve(&socket, move |request| {
        let (reply, answer) = async_channel::bounded(1);
        if ask.send_blocking((request, reply)).is_err() {
            return Response::error("the window is closed");
        }
        answer
            .recv_blocking()
            .unwrap_or_else(|_| Response::error("the window is closed"))
    })?;

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            gpui_cn::init(cx);
            cx.bind_keys(default_key_bindings());
            panel::init(cx);
            let socket_on_close = socket.clone();
            cx.on_window_closed(move |cx, _| {
                if cx.windows().is_empty() {
                    let _ = std::fs::remove_file(&socket_on_close);
                    cx.quit();
                }
            })
            .detach();

            let config = TerminalConfig::default()
                .with_colors(campbell())
                .with_appearance(cascadia());
            // The session bar is the title bar: it draws the window buttons
            // and marks its empty space for dragging (workspace::render_top).
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Helix Workspace".into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                ..WindowOptions::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title("Helix Workspace");
                cx.new(|cx| {
                    let workspace = Workspace::new(
                        launch_dir,
                        socket,
                        settings,
                        startup,
                        config,
                        requests,
                        window,
                        cx,
                    );
                    cx.on_release(|workspace: &mut Workspace, cx| workspace.close_all(cx))
                        .detach();
                    workspace
                })
            })
            .expect("could not open the GPUI terminal window");
            cx.activate(true);
        });
    Ok(())
}
