# Vendored crates

## gpui-cn 0.9.0

This copy carries five changes to the crates.io release.

- On Windows, a thread waits for the terminal process to exit and closes
  its ConPTY. This lets the output reader reach EOF and the pane close.
  See `src/terminal/pty.rs` and `src/terminal/process_windows.rs`.
- The terminal and native editor share physical-pixel strokes for light
  box-drawing characters so picker borders connect across cells. See
  `src/terminal/block.rs`.
- Links open with Ctrl+click on Windows and Linux and Cmd+click on macOS.
  Both hover and click use GPUI's secondary modifier. See
  `src/terminal/state.rs` and `src/terminal/element.rs`.
- With `TerminalState::set_host_links` enabled, the terminal emits
  `TerminalEvent::LinkClicked` for links, including Windows drive paths
  with compiler locations such as `(12,5)` or `:12:5`. hx-workspace uses
  this event to open the file in the tab's Helix pane. See
  `src/terminal/state.rs` and `src/terminal/links.rs`.
- Terminal paste emits an image event for image-only clipboards so the workspace
  can paste a local attachment path. See `src/terminal/state.rs`.

Drop this copy and the `[patch.crates-io]` entry in `Cargo.toml` once
upstream includes these changes.
