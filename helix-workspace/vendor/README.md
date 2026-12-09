# Vendored crates

## gpui-cn 0.9.0

The crates.io release, with these changes:

- A Windows fix in `src/terminal/pty.rs` and
  `src/terminal/process_windows.rs`: a ConPTY keeps its output pipe open
  after the program exits, until the pseudoconsole is closed, so the engine
  (which learns of an exit from the end of the output) never noticed one,
  and no pane closed when its program ended. A thread now waits on the
  program and closes the pseudoconsole when it ends.
- Links open with Ctrl+click on Windows and Linux (`src/terminal/state.rs`,
  `src/terminal/element.rs`). They checked GPUI's `platform` modifier, which
  is Cmd on macOS but the Windows or Super key elsewhere; they now check
  `secondary`, which is Cmd on macOS and Ctrl elsewhere.
- `TerminalState::set_host_links` (`src/terminal/state.rs`,
  `src/terminal/links.rs`): clicked links go to the host as
  `TerminalEvent::LinkClicked` instead of the platform opener, and absolute
  file paths in the text, with a compiler's `(12,5)` or `:12:5` after them,
  are links too. hx-workspace opens files in the tab's Helix pane with it.

Drop this copy, and the `[patch.crates-io]` entry in `Cargo.toml`, once
upstream has these.
