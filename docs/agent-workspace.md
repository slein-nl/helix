# Helix agent workspace

Build a keyboard-driven GPUI window where a developer can edit in Helix,
switch between running agents, and review the right worktree while other
agents continue to produce output. Windows is the primary performance target.

## Implementation order

Reach workflow parity with Helix and lazygit running as TUIs in terminal
panes first. That removes the Windows terminal bottleneck early and matches
how the WezTerm flow already works. Embed Helix natively afterwards.

1. **Prove the terminal on Windows.** Put one real terminal in an opt-in GPUI
   executable. Launch PowerShell and Claude Code through ConPTY, process
   terminal output with libghostty-vt, and paint visible rows. Exercise
   typing, clipboard paste, Ctrl+C, resizing, scrollback and full-screen
   redraws. Compare against WezTerm on the same Windows machine. Check UI
   latency during bursts as well as time to drain the output. Test with both
   the inbox ConPTY and a sideloaded `conpty.dll` and `OpenConsole.exe` (as
   WezTerm ships), so the comparison measures the renderer and not the
   console host. *Status:* builds and passes the ConPTY test on Windows.
   Navigating a picker in `hx` shows no lag on an idle machine. The case that
   lagged in WezTerm, a streaming agent while navigating Helix, needs several
   panes in one window (step 2).
2. **Panes, parking and a control interface.** Several terminals in one
   window: splits, zoom, focus by direction, and parked panes that keep
   running and keep their state while hidden (`gpui-cn` parks idle terminals
   already). Expose the host through `hx-workspace cli` over a named pipe,
   with verbs covering what `ucn-task` uses from `wezterm cli`: spawn, show,
   park, focus, send-text, list, set-title and attention. Give panes ids that
   survive a restart, so state no longer has to be keyed by GUI pid. Repeat
   the step 1 comparison with an agent streaming in one pane while navigating
   Helix in another.

   Replace static tabs with a **session bar** across the top: one card per
   tab, most recently prompted first, showing the repo, a short summary and
   the status (working, waiting for input, idle, exited), with attention
   marked until visited. Scripts set these fields through the CLI, so the
   bar works for any agent and falls back to the terminal title for a plain
   shell.

   *Status:* splits, zoom, directional focus, parking, the session bar and
   `hxw` work; each terminal renders as its own cached view so output in one
   pane does not repaint the others. Dividers drag with the mouse and move
   with Ctrl+Alt+Shift+H/J/K/L. The window saves its arrangement as it
   changes and restores it on start (see Session restore below).
3. **Port the work profile.** One tab per agent session. The agent runs in
   the shared root, and each repo it edits gets a Helix + lazygit pair whose
   cwd is that repo, so `<space>f` and `<space>g` stay scoped to it. Pairs
   are discovered from edits through the Claude hook, cycled and fuzzy-picked
   per tab, and parked when not shown. Each tab has a terminal that follows
   the shown repo while idle (foreground process from `gpui-cn`'s Windows
   process tree). Attention comes from bell, OSC notifications and hooks.
   Claude hooks feed the session bar: `UserPromptSubmit` marks the session
   prompted and working and starts the Haiku summary (as `set-tab-summary.ps1`
   does now), `Notification` marks it waiting, `Stop` marks it idle, and
   edits set the repo.
   Pickers are external commands that print JSON items (as `ucn-task sessions
   -Json` does), re-run on every open, with an action per item. Store resume
   IDs and worktree paths. Model hiding a pane, ending a process and removing
   a worktree as distinct operations.

   *Status:* the host has stacks, owned panes, pane metadata, a config file
   with `run` and `pick` bindings, and gpui-cn's command palette as the
   picker. `ucn-task.ps1` drives hx-workspace through `hxw` beside its WezTerm
   path, and the Claude hooks set the session bar's repo, summary and status.
   Every binding in the table below is ported. A resumed session rebuilds its
   pairs from the transcript rather than adopting the closed tab's parked
   panes, since those now close with their agent.
4. **Embed Helix natively.** Reuse the existing editor worker,
   `FrameFrontend` and input events. Port the frame painter to GPUI, including
   font settings, cursor and scroll animation, search, IME, and clipboard.
   The workflow needs one editor per repo, each with its own cwd, language
   servers, buffers and selections, with the shown one following the active
   pair. Helix keeps global state (cwd, config and theme loaders, job and
   event registries), so keep one Helix process per repo, as now. Each runs
   `FrameFrontend` and streams frames (cells plus the layout used for scroll
   animation) over a socket; the workspace paints them in GPUI and sends input
   back. That is the terminal panes' model with a richer protocol: the
   workspace draws, the process owns its state, and a crashing editor cannot
   take the window down.
   Optionally record a review base per repo so `<space>g` can include changes
   the agent has already committed.

   *Status (first slice):* `hx-pane` (in `helix-term`) runs the editor loop
   with `FrameFrontend`, writing frames to stdout and reading input from
   stdin in `helix-pane-protocol`'s binary format: whole frames with a
   per-frame style table, latest frame wins when the window reads slowly.
   Frames carry the editor's `FrameLayout` (views, their scroll anchors and
   row anchors, and the primary cursor with its theme style), since Helix
   leaves that cursor out of the cells in frame mode. In the window,
   `HelixPane` is its own GPUI view: it paints the cells (one shaped line
   per style run, glyphs forced to the cell width), and ports `hx-gui`'s
   animation: a view that scrolled slides by pixels with the rows that left
   it drawn from the previous frame, and the cursor glides between cells.
   Workspace panes are a terminal or a Helix pane behind one `PaneView`, so
   stacks, parking, owners and focus apply to both. `hxw spawn --helix --
   <files>` starts one; `ucn-task` uses it for pairs when `hx-pane` sits
   beside `hx-workspace` (`UCN_HX_NATIVE=0` opts out). The editor's `[gui]`
   `font-family`, `font-size` and `font-feature` apply to its pane, sent
   whenever they change; ligatures stay off unless a feature turns them on.
   Still to port from `hx-gui`: IME composition. Images from the fork's
   graphics support can travel as image placements.
5. **Native overview.** Replace the Textual overview (`ucn-task overview`),
   which is slow to start and to search, with a native view: repos,
   worktrees, uncommitted changes and the sessions that edited each, with
   the same keys. The data gathering (transcript scanning, TaskApp phases)
   moves behind a cached index the window can query instead of a Python
   process per open.
   *Status:* the window has a general **panel**: a tree with details, a
   search box and key hints drawn over the panes, toggled by a binding
   `{ "panel": { "command": [...] } }`. Its content comes from a provider
   program that keeps running between openings and speaks JSON lines
   (`src/panel.rs` documents the messages), so opening, moving and
   searching never wait for a process to start. The work environment's
   provider, `ucn-overview` (Rust, in `env/ucn-task/overview`), ports the
   overview: git state read in parallel, sessions from the transcripts
   (sharing `ucn-task`'s cache), Uniconta phases over MCP, transcript
   search with ripgrep, and the same keys and warnings. A refresh takes
   about a second and shows behind the last tree; a search, half a second.

**Next (planned, not started):** drive agents over the Agent Client
Protocol instead of embedding Claude Code as a terminal program, and give
each workspace one long-running server with a standard protocol in place of
the scripts. See [agent-harness.md](agent-harness.md).

## Workflow scope

A session launches in a shared directory (so the agent sees shared
instructions such as `CLAUDE.md`) and discovers one or more repos through
edits. Editors always open in the repo they review. Keep the host's session
identity, the provider's resume ID and the repos under review distinct. The
work profile can delegate worktree placement, junctions, test-slot ownership
and builds to existing scripts. A plain shell should work without a profile
or hooks.

Start with the CLI, commands, JSON pickers and session events. Revisit a
plugin language or an ACP client when a workflow calls for native
conversation or tool-call views.

The WezTerm flow to reach parity with (`env/home/wezterm/wezterm.lua` and
`env/ucn-task/ucn-task.ps1` in the work environment), with its bindings:

| Binding | Action |
| --- | --- |
| Ctrl+Alt+N | New agent tab: `claude` in the shared root |
| Ctrl+Alt+S | Pick a Claude session: jump to it if running, else resume in a new tab |
| Ctrl+Alt+E | Pick one of the tab's repos to show |
| Ctrl+Alt+Q, Ctrl+Alt+Shift+Q, Ctrl+Alt+PgDn/PgUp | Cycle the tab's repos |
| Ctrl+Alt+G | Show the shown repo's lazygit zoomed, or park it again |
| Ctrl+Alt+P | Pick a command for the shown repo, typed into the tab's terminal without Enter |
| Ctrl+Alt+T | Show or hide the tab's terminal |
| Ctrl+Alt+R | Pick a test recording, this tab's first, and open its player |
| Ctrl+Alt+O | Open the overview |
| Ctrl+Alt+Shift+T | Pick a tab by title |
| Ctrl+Alt+Z | Zoom the focused pane |
| Ctrl+Alt+H/J/K/L | Focus the pane in a direction |
| Ctrl+Alt+X, Ctrl+Shift+W | Close the pane or tab without confirmation |

The status bar lists the tab's repos with the shown one marked, and a bell
marks its tab until visited.

The end-to-end test is to edit smoothly while two agents work on different
branches, jump to the one requesting input, review its changes, then return
to the original buffer and cursor position.

## Run the terminal prototype

`hx-workspace` opens a GPUI window of terminal tabs in the launching
directory, styled like the Windows Terminal profile used for comparison
(Cascadia Mono 13pt, Campbell, steady bar cursor). The session bar is the
title bar: one card per tab, most recently prompted first, with the window
buttons drawn at its right end and the status line under them. Its empty
space drags the window, and Windows handles the buttons (snap layouts
included). A child that exits
with code 0 closes its pane; any other exit leaves the output and status
visible. The window closes with its last pane.

| Key | Action |
| --- | --- |
| Ctrl+Alt+N | New tab |
| Ctrl+Alt+E | Focus the tab's native Helix editor or open one on the right |
| Ctrl+Alt+Shift+R | Restore the active tab's editor layout and clear zoom |
| Ctrl+Alt+V, Ctrl+Alt+Shift+V | Split the focused pane right or down |
| Ctrl+Alt+H/J/K/L | Focus the pane in a direction |
| Ctrl+Alt+Z | Zoom the focused pane |
| Ctrl+Alt+Shift+H/J/K/L | Move the nearest divider (or drag it) |
| Ctrl+Alt+X, Ctrl+Shift+W | Close the pane or the tab |
| Ctrl+Tab, Ctrl+Shift+Tab | Next or previous card on the bar |
| Alt+1 to Alt+9 | Go to a card by position (Ctrl+Alt+digit is AltGr) |
| Ctrl+Alt+M | Mention the editor's selection to the tab's Claude Code, and focus it |

**Recovering an editor.** `open-editor` reveals an existing editor, including
one in a hidden stack member. If the editor was closed, it opens a fresh
Helix file picker in a full-height column on the right. Closing an editor
ends its process, so the new editor cannot recover unsaved buffers.

`restore-layout` also moves an existing editor (with its stack) to the right,
resets its width, and keeps focus on the current pane when possible. With
two terminals on the left it puts the owned shell below its owner, or the
second terminal below the first. More complex splits on the left stay intact.
Parked panes stay parked. Neither action restarts running panes.

The default editor width is 50% of the tab. The lower terminal takes 35% of
the left column's height. Profiles can set both percentages from 5 to 95.

```json
{
  "layout": { "editor-percent": 60, "terminal-percent": 35 }
}
```

By default a new editor opens in the workspace directory. A launcher can
set an absolute `editor-cwd` on the agent pane when assigning a worktree.
Fields prefixed with `editor-meta.` on that pane are copied to the new
editor without the prefix. For example, `hxw meta editor-cwd=/code/review
editor-meta.task=42` gives the new editor the metadata `task=42`.

`hxw`, built beside it and put first on every pane's PATH, controls the
window over a Unix domain socket. Each pane gets `HX_WORKSPACE_SOCKET` and
`HX_WORKSPACE_PANE`, so commands default to the pane they run in. Outside the
window, set `HX_WORKSPACE_SOCKET` to `%LOCALAPPDATA%\hx-workspace\gui-<pid>.sock`.
Requests and responses carry the protocol version (`PROTOCOL` in
`src/lib.rs`), so an `hxw` from another build says so instead of misreading
the window; use the one beside the running window. The socket path must fit
a Unix socket's 107 characters; the window says so in a dialog if it does
not, as it does for any other startup failure or panic.

```powershell
hxw spawn --split right --percent 40 -- hx .   # Helix beside this pane
$lg = hxw spawn --parked --cwd C:\repo -- lazygit   # running, not shown; prints its id
hxw show $lg --direction down --percent 35     # bring it in below this pane
hxw park $lg; hxw zoom; hxw close $lg
hxw send-text --pane 5 "dotnet build"          # typed, not run: no Enter
hxw session --repo UCNP --summary "fix invoice export" --status working --prompted
hxw attention                                  # mark this tab until visited
hxw list                                       # panes and tabs as JSON
```

Session fields belong to the pane they are set on, so they follow it when
it is parked or moved. A card shows the focused pane's session, else the
first pane in the tab that has one, else the focused pane's terminal title.
A tab is as recent as its most recently prompted pane. `--status` takes any
text and colors `working`, `waiting`, `idle` and `exited` specially; typing
into a pane whose session is `waiting` sets it back to `working`. A bell or
desktop notification from a pane in another tab, or while the window is in
the background, marks the tab for attention as well. Pane ids restart with
the window for now.

**Stacks** hold several layouts in one place, one shown at a time: one Helix
per repo beside an agent, each with whatever is split into it. `hxw spawn
--stack repos --split right --pane 1 -- hx .` creates the stack at the split,
or adds a member to it (shown only when it takes focus). `hxw stack
next|previous|show` and the `stack-next` binding switch members natively;
the status line under the window buttons lists a tab's stacks with the shown member
in brackets. **Owned panes** (`--owner ID`) close with their owner, so an
agent's parked helpers never outlive it. **Metadata** (`--meta K=V`, `hxw
meta`) and `--label` let scripts find panes again through `hxw list`, which
also reports each pane's foreground process and whether it is busy.
`hxw get-text` prints a pane's visible text.

**The editor beside an agent.** A Helix pane reports its focused file and
selections to the window, and can be told to open a file at a range.
`hxw editor` prints that as JSON (zero-based lines and columns, as language
servers count; the primary selection's text included, up to 64 KiB), and
`hxw open src/Order.cs:40 --to 52` opens and selects lines 40 to 52
(one-based, as editors count) and brings the editor into view. Run from an
agent's pane, both pick a Helix pane in its tab: for `open`, the one started
in the directory holding the file, so a pair's other repos work too.
Ctrl+clicking a file link in a terminal pane opens it the same way, and
focuses the editor: an OSC 8 `file://` link such as Claude Code prints (with
`#L12` for a line), or a Windows drive path in the text, with a compiler's
`(12,5)` or `:12:5` after it. Other links, and files when the tab has no
Helix pane, go to the platform opener.

**Claude Code sees a selection on request.** Each terminal pane runs a
Claude Code IDE server (a WebSocket on 127.0.0.1, found through a lock file
in `~/.claude/ide` and `CLAUDE_CODE_SSE_PORT` in the pane's environment), so
Claude Code started in the pane connects to "Helix Workspace" by itself.
Ctrl+Alt+M (`mention-selection`) puts the selected lines of the tab's Helix
pane into Claude Code's prompt as `@src/Order.cs#L40-52`, which it reads
when the prompt is sent, and focuses the agent. Selections are not sent as
they change: Claude Code would show each one in the prompt. Its `openFile`
tool opens files in that editor, but Claude Code keeps it to itself; for the
agent to point at code, it runs `hxw open`. There is no diff view: set Claude
Code's diff tool to "terminal" (`/config`), or edits are asked about without
showing their diff.

**Configuration** lives in `%APPDATA%\hx-workspace\config.json`
(`~/.config/hx-workspace/config.json` elsewhere), `$HX_WORKSPACE_CONFIG`, or
`--config PATH`. It sets the shell for splits, the program a new tab runs,
and key bindings, which merge over the defaults above. A binding is a
built-in action name, `{ "run": [argv] }` to start a program with the
window's socket and the focused pane in its environment, or `{ "pick": … }`
to show a fuzzy picker. A picker's command prints a JSON array; each item is
shown by its `label` and chosen with the `run` template, whose `{field}`
placeholders take the item's fields. `"command": "stack"` and `"tabs"` are
built-in pickers. `{ "panel": { "command": [argv] } }` toggles a panel over
the panes filled by that provider (Esc clears its search, then closes it;
arrows move and fold, Enter opens, other keys go to the provider).
`"powershell_host": true` runs the bindings' `powershell.exe -File` scripts,
pickers' included, in one Windows PowerShell the window keeps running: a
fresh one takes a second or more to start, a warm one runs a parsed script in
milliseconds. A script that fails and writes an error shows it on the status
line.
`"appearance"` sets the look: the terminals' font, size, padding, cursor
and colours, the window's own colours, session status colours and the
title bar (custom or system); see `src/theme.rs` for every setting.
`"include"` loads another file first; strings can use
`{config_dir}` and `{env:NAME}`. See `src/config.rs` for an example.

**Opening a workspace.** Run `hx-workspace DIRECTORY` or
`hx-workspace --workspace DIRECTORY` to open a project. Inside a Git checkout,
the nearest worktree root becomes the workspace. Elsewhere, the selected
directory becomes the root. A new workspace starts with the native Helix file
picker there. New terminal splits inherit that directory.

With no arguments, a configured `tab` program keeps its usual startup and
session. An explicit `HX_WORKSPACE_SESSION` also keeps the shell or profile
startup. Otherwise the window opens a keyboard-driven directory picker. Type
to filter recent projects or enter a path such as `~/code/erp`. Use the arrows
and Enter to choose. Tab browses inside the selection. In the folder browser,
Enter descends, Alt+Up goes to the parent, and Ctrl+Enter opens the current
directory. Esc clears the filter, then returns to the recent list.

A project can use its existing agent launcher from both the command line and
the picker. In your user workspace config, register the checkout and the
command that opens its window.

```json
{
  "folder-launchers": {
    "~/code/erp": ["{config_dir}/profiles/erp/erp-workspace"]
  }
}
```

The launcher runs in the checkout root and manages its own layout and session.
Opening a symlink or a subdirectory of the same checkout selects the same
launcher. A linked worktree has its own root. When the user requests
`--fresh`, the launcher receives that flag.

The last 50 selected roots are saved in `recent-workspaces.json` under
`$XDG_STATE_HOME/hx-workspace` (normally `~/.local/state/hx-workspace`) on
Linux or `%LOCALAPPDATA%\hx-workspace` on Windows. Each root has its own
`workspaces/<hash-of-root>/terminal-session.json`. To launch a one-off terminal
program, use `hx-workspace -- PROGRAM ARGS...`.

**Session restore.** The window saves its arrangement half a second after
each change. Configured profiles use `session.json` in the state directory
or the file set by `HX_WORKSPACE_SESSION`. Reopening restores the saved
tabs, splits and their ratios, stacks, parked panes, owners, metadata,
labels and session cards. Each pane starts again from what started it, or
from what `hxw restore-as -- PROGRAM ARGS...` registered for it; panes whose
program ended are left out. `--fresh` skips restoring once, `"restore":
false` in the config turns it off, and a window started with a program
neither restores nor saves. The work profile's hook registers `claude
--resume <session>` for each agent pane, so agents come back resumed with
their Helix pairs.

The work profile (`env/home/hx-workspace/config.json` in the work
environment) binds the WezTerm keys listed under Workflow scope to `ucn-task`
and the built-in actions, and `ucn-task setup` points the config above at it.

The prototype is a separate Cargo workspace. Its locked dependencies use
the GPUI backend from `gpui-kit`, the terminal element from `gpui-cn`,
libghostty-vt 1.0.1 and `portable-pty`. The element owns scrollback,
selection, key encoding, clipboard and resizing. The terminal engine drains
the PTY on background threads and hands the UI the latest available frame.
[Terminal component](https://docs.rs/gpui-cn/0.9.0/gpui_cn/terminal/index.html)

In a terminal pane, Ctrl+Shift+V (Cmd+V on macOS) pastes text or an image
from the desktop clipboard. For an image, the pane pastes a temporary file
path that Codex can attach to the prompt. Closing the pane removes the file.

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

Helix panes need `hx-pane` from the Helix workspace beside the executable
(or set `"helix"` in the config to its path):

```powershell
cargo build --release --bin hx-pane   # in the repository root
Copy-Item ..\target\release\hx-pane.exe .\target\x86_64-pc-windows-msvc\release\
```

To install for the current user, `.\helix-workspace\install.ps1` (with
`-Build` to build everything first) copies `hx-workspace`, `hxw`, `hx-pane`
and `hx-gui` to `%LOCALAPPDATA%\Programs\Helix Workspace`, puts that folder
on the user PATH, and adds "Helix Workspace" and "Helix GUI" to the Start
menu. Run it again after a rebuild; `-Uninstall` removes it all.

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
