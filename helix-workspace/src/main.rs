#![cfg_attr(windows, windows_subsystem = "windows")]

mod config;
mod folder_picker;
mod folders;
mod helix;
mod ide;
mod layout;
mod panel;
mod pshost;
mod session;
mod theme;
mod workspace;

use std::env;
use std::path::PathBuf;

use gpui_cn::terminal::{
    TerminalAppearance, TerminalColors, TerminalConfig, default_key_bindings, frame::Rgb,
};
use gpui_kit::{prelude::*, *};
use hx_workspace::{Response, socket_path};

use workspace::{Ask, Startup, Workspace};

// The terminals' colours and font, from the config's appearance (by
// default Cascadia Mono 13pt and Windows Terminal's Campbell palette).
fn colors(theme: &theme::Theme) -> TerminalColors {
    let rgb = |c: u32| Rgb((c >> 16) as u8, (c >> 8) as u8, c as u8);
    theme.palette.iter().enumerate().fold(
        TerminalColors::new(rgb(theme.foreground), rgb(theme.background))
            .with_cursor(rgb(theme.cursor_color))
            .with_selection(
                rgb(theme.selection_background),
                rgb(theme.selection_foreground),
            ),
        |colors, (index, &color)| colors.with_palette_entry(index as u8, rgb(color)),
    )
}

fn appearance(theme: &theme::Theme) -> TerminalAppearance {
    let appearance = TerminalAppearance::default()
        .with_font_family(theme.font_family.clone())
        // Points at 96 DPI; GPUI sizes are logical pixels.
        .with_font_size(px(theme.font_size * 96.0 / 72.0))
        .with_padding(px(theme.padding))
        // No cursor shape here: the appearance's would override the one a
        // program asks for. Terminals start with the theme's instead (see
        // `workspace::DefaultCursor`), and Helix sets its own.
        .with_cursor_blink(Some(theme.cursor_blink));
    resolve_grid_font(appearance)
}

// Resolve Linux font aliases before GPUI measures and paints either grid.
fn resolve_grid_font(appearance: TerminalAppearance) -> TerminalAppearance {
    #[cfg(target_os = "linux")]
    if let Some((family, weight)) = appearance
        .font_family()
        .and_then(|name| system_grid_font(name))
    {
        return appearance.with_font_family(family).with_font_weight(weight);
    }
    appearance
}

#[cfg(target_os = "linux")]
fn system_grid_font(name: &str) -> Option<(String, FontWeight)> {
    // Escape the family as a literal Fontconfig pattern component. When a
    // configured family is missing, let the system choose its monospace face.
    let mut pattern = String::new();
    for ch in name.chars() {
        if matches!(ch, '\\' | ':' | ',' | '-') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push_str(",monospace");
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{family[0]}\n%{weight}\n", "--", &pattern])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let mut lines = text.lines();
    let family = lines.next()?.to_owned();
    let weight: i32 = lines.next()?.parse().ok()?;
    // Fontconfig uses its own weight scale. GPUI takes OpenType weights.
    let weights: [(i32, u16); 12] = [
        (0, 100),
        (40, 200),
        (50, 300),
        (55, 350),
        (75, 380),
        (80, 400),
        (100, 500),
        (180, 600),
        (200, 700),
        (205, 800),
        (210, 900),
        (215, 1000),
    ];
    let (_, weight) = weights
        .into_iter()
        .min_by_key(|(fc, _)| weight.abs_diff(*fc))?;
    Some((family, FontWeight(f32::from(weight))))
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
    let mut args = args.collect::<Vec<_>>();
    let launch_dir = env::current_dir()?;
    let settings = config::load(config_path.as_deref());
    let dir = match args.as_slice() {
        [flag, path] if flag == "--workspace" => Some(folders::root(&PathBuf::from(path))?),
        [flag, ..] if flag == "--workspace" => {
            return Err("--workspace requires one directory".into());
        }
        [path] if PathBuf::from(path).is_dir() => Some(folders::root(&PathBuf::from(path))?),
        _ => None,
    };
    let (selected_profile, profile_child) = std::sync::mpsc::channel();
    let startup = if let Some(dir) = dir {
        if let Some(child) = folders::launch_profile(&settings, &dir, fresh)? {
            return wait_for_profile(child);
        }
        Startup::Folder { dir, fresh }
    } else if args.is_empty() {
        let session = settings.restore.then(session::path);
        if let Some(tab) = &settings.tab {
            Startup::Program {
                argv: tab.argv.clone(),
                cwd: tab.cwd.clone(),
                session,
                fresh,
            }
        } else if env::var_os("HX_WORKSPACE_SESSION").is_some() {
            Startup::Program {
                argv: vec![],
                cwd: None,
                session,
                fresh,
            }
        } else {
            Startup::Picker {
                fresh,
                selected_profile,
            }
        }
    } else {
        if args.first().is_some_and(|s| s == "--") {
            args.remove(0);
        }
        let argv = args
            .into_iter()
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| "terminal arguments must be Unicode")
            })
            .collect::<Result<_, _>>()?;
        Startup::Program {
            argv,
            cwd: None,
            session: None,
            fresh,
        }
    };

    // Control requests arrive on connection threads and are answered by the
    // window on the UI thread.
    let socket = socket_path(std::process::id());
    let (ask, requests) = async_channel::unbounded::<Ask>();
    let requester: ide::Requester = std::sync::Arc::new(move |request| {
        let (reply, answer) = async_channel::bounded(1);
        if ask.send_blocking((request, reply)).is_err() {
            return Response::error("the window is closed");
        }
        answer
            .recv_blocking()
            .unwrap_or_else(|_| Response::error("the window is closed"))
    });
    let serving = requester.clone();
    hx_workspace::serve(&socket, move |request| serving(request))?;
    ide::remove_stale_locks();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            gpui_cn::init(cx);
            cx.bind_keys(default_key_bindings());
            panel::init(cx);
            helix::init(cx);
            let socket_on_close = socket.clone();
            cx.on_window_closed(move |cx, _| {
                if cx.windows().is_empty() {
                    let _ = std::fs::remove_file(&socket_on_close);
                    cx.quit();
                }
            })
            .detach();

            let config = TerminalConfig::default()
                .with_colors(colors(&settings.theme))
                .with_appearance(appearance(&settings.theme));
            // The session bar is the title bar: it draws the window buttons
            // and marks its empty space for dragging (workspace::render_top).
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Helix Workspace".into()),
                    appears_transparent: !settings.theme.system_titlebar,
                    traffic_light_position: None,
                }),
                ..WindowOptions::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title("Helix Workspace");
                cx.new(|cx| {
                    let workspace = Workspace::new(
                        launch_dir, socket, settings, startup, config, requests, requester, window,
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
    if let Ok(child) = profile_child.try_recv() {
        return wait_for_profile(child);
    }
    Ok(())
}

fn wait_for_profile(mut child: std::process::Child) -> Result<(), Box<dyn std::error::Error>> {
    let status = child.wait()?;
    if !status.success() {
        return Err(format!("Workspace launcher exited with {status}").into());
    }
    Ok(())
}
