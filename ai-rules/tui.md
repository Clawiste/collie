# TUI (the Collie pane)

> **Primary directive:** the pane runs all day beside the user's work. It redraws only when
> something changed, its keys match its help screen, and nobody claims how it looks without having
> seen it.

## Shape

- Where pane code goes is in `structure.md`. It is a ratatui app on the split crates
  `ratatui-core`, `ratatui-widgets` and `ratatui-crossterm`.
- The pane talks to the daemon like any client, over the socket, and keeps its own settings in
  `tui.json` in the state dir.

## Rendering cost

- No redraw and no rebuild per frame. Draw when an event, a key or the daemon changed something;
  rebuild derived rows (filtered logs, trees, badges) when their input changes, not on every draw.
- A change to the event loop, the draw path or row building comes with a CPU measurement of the
  pane before and after, idle and under a busy log (`building.md`, "Trying a dev build").

## Keys and focus

- Every key and mouse action is a row of `KEYS` in `tui/input.rs`, which is the help screen (`?`).
  A key added, removed or changed updates `KEYS` in the same change; `tui/help.rs` tests that each
  place's keys sit together and that every key shows once.
- `key` in `tui/input.rs` routes a key to an open overlay first (list, metadata, help, text input,
  prompt), then to the global keys, then down the focused block's chain from `key_focused`.
  `tab`/`shift-tab` cycle the blocks. A new block or tab joins the same routing: reachable by `tab`,
  and by number or letter like its siblings (`1-4` for the sidebar tabs, `t` and `p` for the
  container's tabs).
- Behaviour that depends on daemon state (which tab a pick leaves open, what a key does on an ended
  run) follows the pure-fn rule in `testing.md`.

## Seeing it

- Drive the debug pane in a pty against a scratch daemon (`building.md`, "Trying a dev build"), at a
  narrow and a wide size, and read the screen.
- Panic terminal restore, real herdr panes and mouse input in a real terminal often can't be
  observed from a sandbox: say so in the report rather than "verified".

## Quality Gates

- `KEYS` matches what `tui/input.rs` handles; the README and `src/skill.md` match any pane
  behaviour they describe (`docs.md`).
- No new per-frame work, or a measurement shows it costs nothing.

## Anti-Patterns

- A key handled in `tui/input.rs` with no row in `KEYS`, or a row for a key nobody handles.
- A tab reachable by its letter but skipped by `tab`, or the reverse.
- Building rows in `draw_*` from the whole log on every frame.
