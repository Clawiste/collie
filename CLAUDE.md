# Where code goes in collie

- Modules are one level deep: `src/<area>.rs` holds the area's shared types, `mod` list and
  re-exports; `src/<area>/<topic>.rs` holds one responsibility. No `mod.rs`, no deeper nesting.
- Ecosystems: one per file in `src/eco/` (its `…Tool`/`…Device` beside it), registered in
  `ECOSYSTEMS`; line heuristics used by several go in `eco/classify.rs`, diagnostic parsing in
  `eco/diagnostics.rs`; device platforms one per file beside `eco/platform.rs`.
- Daemon: a new socket method is one arm in `daemon/methods.rs` `call`, calling a fn in its domain
  file (`dibs`, `run`, `sims`, `problems`, `results`, `remote`, …); `Proc`/`State`/`Daemon` and
  their fields stay in `src/daemon.rs`.
- TUI: a view (sidebar tab, pane) is one file in `src/tui/` holding its `draw_*` and the `impl App`
  methods that build its rows; key and mouse handling stay in `tui/input.rs`, `act` and its
  sub-dispatchers in `tui/act.rs`; `App`'s fields stay in `src/tui.rs`.
- CLI: `src/main.rs` keeps `main`, the clap definitions, the dispatch and the daemon client; each
  `cmd_*` and its text output go in `src/cli/<topic>.rs`, shared output (`print`) in `src/cli.rs`.
- Tests live in `#[cfg(test)] mod tests` of the file they test; helpers shared across files go in
  `<area>/testkit.rs`; end-to-end CLI tests in `tests/cli/<topic>.rs`, declared from `tests/cli.rs`
  with `#[path]`, their harness in `tests/cli/harness.rs`.
- Visibility: `pub(super)` within an area; what other areas use is `pub(crate)` and re-exported
  from the area root, so callers keep `crate::<area>::X`.
- A file nearing ~1000 lines is split by responsibility in its own move-only commit before the
  feature lands.
- `collie run fmt` and `collie run lint` must be clean before any change counts as done
  (`collie run format` applies the formatting).
- Never suppress a lint in code: no `#[allow]` or `#[expect]`; fix the code. An exception goes in
  `Cargo.toml` `[lints]` with a reason, and only with the user's yes.
