# Vendored crates

## gpui-cn 0.9.0

The crates.io release, includes a Windows fix in
`src/terminal/pty.rs` and `src/terminal/process_windows.rs`: a ConPTY keeps
its output pipe open after the program exits, until the pseudoconsole is
closed, so the engine (which learns of an exit from the end of the output)
never noticed one, and no pane closed when its program ended. A thread now
waits on the program and closes the pseudoconsole when it ends.

The terminal and native editor render light box-drawing characters using the same
physical-pixel strokes so picker borders connect across cells.

Drop this copy, and the `[patch.crates-io]` entry in `Cargo.toml`, once
upstream has these changes.
