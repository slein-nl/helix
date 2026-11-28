# Helix agent workspace

Build a keyboard-driven GPUI window where a developer can edit in Helix,
switch between running agents, and review the right worktree while other
agents continue to produce output. Windows is the primary performance target.

## Implementation order

1. **Prove the terminal on Windows.** Put one real terminal in an opt-in GPUI
   executable. Launch PowerShell and Claude Code through ConPTY, process
   terminal output with libghostty-vt, and paint visible rows. Exercise
   typing, clipboard paste, Ctrl+C, resizing, scrollback and full-screen
   redraws. Compare against WezTerm on the same Windows machine. Check UI
   latency during bursts as well as time to drain the output.
2. **Embed Helix beside the terminal.** Reuse the existing editor worker,
   `FrameFrontend` and input events. Port the frame painter to GPUI, including
   font settings, cursor and scroll animation, search, IME, and clipboard.
   Route keys to the focused pane. Keep the existing frontends usable during
   development.
3. **Switch between sessions and review changes.** Launch two agents in
   different worktrees of one repo. Give each a native title, attention
   indicator and keyboard shortcut for returning to it. Record its starting
   revision. Teach the changed-files picker to accept a worktree and revision
   explicitly so review includes committed and uncommitted changes and
   switching agents preserves the editor's cwd, buffers and selections.
4. **Port the work profile and restore sessions.** Add configurable launch,
   resume and named commands with explicit arguments, environments and
   working directories. Give scripts a small event interface for titles,
   attention, edited paths and provider session IDs. Store resume IDs,
   review bases and worktree paths. Model hiding a pane, ending a process and
   removing a worktree as distinct operations.

## Workflow scope

A session can launch in a shared directory and discover one or more repos
through edits. Keep the host's session identity, the provider's resume ID and
the worktree under review distinct. The work profile can delegate worktree
placement, junctions, test-slot ownership and builds to existing scripts.
A plain shell should work without a profile or hooks.

Start with commands and session events. Revisit a plugin language or an ACP
client when a workflow calls for native conversation or tool-call views.
Inventory the actual WezTerm Lua and pane-management bindings before claiming
workflow parity. The initial environment export covered the Windows Terminal
settings and Claude hooks.

The end-to-end test is to edit smoothly while two agents work on different
branches, jump to the one requesting input, review its changes, then return
to the original buffer and cursor position.

## Run the terminal prototype

`hx-workspace` opens one GPUI terminal in the launching directory. With no
arguments it starts Windows PowerShell on Windows or the user's shell on
Unix. Pass an executable followed by its arguments to launch another program
directly, including paths with spaces. The session ends when the window
closes. A child that exits leaves its output and exit status visible.

The prototype is a separate Cargo workspace. Its locked dependencies use
the GPUI backend from `gpui-kit`, the terminal element from `gpui-cn`,
libghostty-vt 1.0.1 and `portable-pty`. The element owns scrollback,
selection, key encoding, clipboard and resizing. The terminal engine drains
the PTY on background threads and hands the UI the latest available frame.
[Terminal component](https://docs.rs/gpui-cn/0.9.0/gpui_cn/terminal/index.html)

### Windows

The manual **Windows workspace terminal** action builds a release executable,
exercises a real PowerShell child under ConPTY, and packages the executable
and redraw probe. To build on a Windows x64 machine with stable Rust and the
Visual Studio C++ tools and Windows SDK installed, open an x64 Developer
PowerShell in the checkout and run:

```powershell
cd helix-workspace
$env:GHOSTTY_VT_PREBUILT_MSVC = '1'
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = 'rust-lld'
cargo build --locked --release --target x86_64-pc-windows-msvc
cargo test --locked --release --target x86_64-pc-windows-msvc --test terminal
.\target\x86_64-pc-windows-msvc\release\hx-workspace.exe
```

The build uses the checksum-verified prebuilt Ghostty static library and
compiles the GPUI shaders with the SDK. The executable can run from another
directory. For example, from your worktree, run `hx-workspace.exe claude
--resume` with the executable on your PATH. If your installation of Claude
uses a PowerShell shim, launch the default shell and type `claude --resume`.

### Linux

Use stable Rust and Zig 0.17.x on PATH for the source build of libghostty-vt.
GPUI needs its Linux graphics and text dependencies and a working graphical
session. The first build downloads Cargo crates and pinned Ghostty sources.

```sh
cd helix-workspace
cargo run --locked --release
cargo run --locked --release -- claude --resume
```

### Compare on the target Windows machine

1. Open the same PowerShell executable and profile in WezTerm and
   `hx-workspace`, at the same terminal dimensions, on the same display.
   Use a release build. Record the Windows build, display refresh rate,
   terminal versions and PowerShell version.
2. From the `helix-workspace` directory run `.\probes\redraw.ps1 -Frames
   10000` in each. It draws up to 100 columns by 32 rows in the alternate
   screen and echoes the last key at the top during the burst. Match the
   reported dimensions. Alternate hosts across at least three runs. The
   elapsed time measures the producer's writes and backpressure. Measure
   key-to-visible delay separately, e.g. by recording the key and screen
   together at high frame rate. Increase the frame count for a longer run.
3. Paste a multiline prompt with Ctrl+Shift+V, interrupt a long-running
   command with Ctrl+C, resize, then revisit earlier output with Shift+PageUp
   and Shift+End. Run the actual Claude CLI and repeat with streaming output,
   a long conversation and an interactive prompt.

### Prototype measurements (2026-11-28)

The Linux release build ran PowerShell 7.7.0 and rendered the real Claude
Code 2.1.332 onboarding screen with an empty profile. Interactive checks
covered Unicode clipboard paste, interrupting a two-minute sleep, resizing
the child PTY, scrollback, alternate-screen redraws, and closing a running
shell and its background child.

The following comparison used private X11, software Vulkan, 110×36 terminal
cells and the same PowerShell executable. WezTerm was the Arch package at
revision `76b606ec5` with its WebGPU backend. Each host ran three times.
For input latency an external X11 client sent 30 alternating keys per phase
and sampled the window until a colored marker changed. The busy phase
repainted 24 rows continuously. Values are medians across the three runs.

| Measurement | hx-workspace | WezTerm |
| --- | ---: | ---: |
| Idle key to visible marker, median | 12.4 ms | 26.6 ms |
| Busy key to visible marker, median | 12.0 ms | 27.6 ms |
| Busy key to visible marker, 95th percentile | 17.9 ms | 42.9 ms |
| Producer time for 10,000 redraws at 100×32 | 357 ms | 1,144 ms |

These results describe the virtual Linux display. The Windows x64 GNU
release executable was cross-built with the pinned Ghostty library and all
18 GPUI shaders compiled to DXBC with vkd3d. The native Windows build uses
the SDK shader compiler. A Wine smoke test stopped at GPUI initialization
because Wine lacks the required Direct Manipulation API. Native ConPTY
throughput, input latency on the work display, and a signed-in Claude
streaming session still need the Windows comparison.
