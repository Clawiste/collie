# Where Code Goes

> **Primary directive:** every responsibility has one home, named below. Put new code there; when
> code needs a home not listed here, add it in the same change.

## Where code goes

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

## Splitting a file

- Move-only: moved bodies stay byte-identical. Outside them, only these may change: `use` lines,
  `mod` and `#[path]` lines, visibility (`fn` → `pub(super) fn`), the `impl` block wrapping moved
  methods (`impl App {` in `tui/act.rs`, commit `96de119`), `include_str!` paths, and rustfmt's
  reflow of those (commit `2f2c943`). A rename, a reformat or a "small fix" is its own commit.
- Tests move with the code they test, into the new file's `mod tests`.
- A helper used by several files stays in the shared file. Why: moving `place` out of
  `eco/classify.rs` created an import cycle and broke the "line heuristics used by several" rule;
  it stayed in `classify.rs` when `diagnostics.rs` was split off (commit `efb6229`).
- Split along an existing seam: `act` and its sub-dispatchers left `tui/input.rs` for `tui/act.rs`
  as a unit (commit `96de119`).
- The split commit updates the bullets above to name the new homes.

## Smallest surface

- No new type, trait, helper, module or layer unless the change can't be made without it; say why
  in one line in the report.
- A helper with one caller is inlined, except when:
  - `clippy::too_many_lines` (100) forces a long function apart: hand one block to a helper beside
    it (`rust-style.md`);
  - it turns a rule into a pure fn that a unit test can reach (`testing.md`).

## Quality Gates

- Every new item sits where a bullet above says; a new kind of home updated this file.
- No file over ~1000 lines lands with a feature; the split came first, in its own commit.
- A move-only commit changes nothing outside the list in "Splitting a file".

## Anti-Patterns

- `mod.rs`, `src/<area>/<sub>/<topic>.rs`, or an inline `mod foo { … }` (`inline_modules` is
  denied).
- Reaching into another area's internals instead of its root re-export (`crate::eco::Sim`, not
  `crate::eco::platform::Sim`).
- A "utils" or "helpers" file with no single responsibility.
