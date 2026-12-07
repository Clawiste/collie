# Rust Style and Lints

> **Primary directive:** the lints are as strict as they go, and code changes to satisfy them;
> they never bend to the code. Fix the code; never suppress, never raise a threshold.

## The lint setup

- `Cargo.toml` `[lints]` denies clippy's `all`, `pedantic`, `nursery` and `cargo` groups, a long
  list of `restriction` lints, and the strict rustc and rustdoc lints. `clippy.toml` holds the
  thresholds and the in-test allowances. A new lint that contradicts none already on gets denied.
- Never suppress a lint in code: no `#[allow]` or `#[expect]`; fix the code. An exception goes in
  `Cargo.toml` `[lints]` with a reason, and only with the user's yes.
- The exceptions today, each with its reason beside it:
  - `redundant_pub_crate = "allow"`: it contradicts rustc's `unreachable_pub`;
  - `syn` may be duplicated (`allowed-duplicate-crates` in `clippy.toml`, `[[bans.skip]]` in
    `deny.toml`) until crossterm's and ratatui-core's macros leave syn 2.
- `float_arithmetic` is deliberately not enabled, so it has no `[lints]` entry: `builds.rs` works
  in fractional CPU and memory percentages (commit `5e42335`).
- Thresholds only go down. `too_many_lines` is clippy's 100, `too-many-arguments-threshold` 6.
  A function past 100 lines hands one block to a helper beside it (commit `b0e9c88` did this to
  seven functions).

## Rules the lints force

| Lint | Write | Not |
| --- | --- | --- |
| `non_ascii_literal` | `"\u{b7}"`, also inside `format!`; the separator is `tui::SEP` | `"·"` |
| `min_ident_chars` | `lease`, `line`, `err` | `l`, `x`, `e` |
| `shadow_reuse`, `shadow_same`, `shadow_unrelated` | a new name: `let trimmed = line.trim();` | `let line = line.trim();` |
| `absolute_paths` | `use std::fs;` then `fs::write(…)` | `std::fs::write(…)` |
| `unused_trait_names` | `use std::io::Write as _;` | `use std::io::Write;` |
| `arithmetic_side_effects` | `a.saturating_sub(b)`, `checked_add` | `a - b` |
| `integer_division` | `n.div_euclid(4)` | `n / 4` |
| `as_conversions` | `u32::try_from(n)`, `u64::from(n)` | `n as u32` |
| `indexing_slicing` | `list.get(i)` | `list[i]` |
| `wildcard_enum_match_arm` | every variant named | `_ =>` on an enum |
| `str_to_string` | `.to_owned()`, `.into()` | `"x".to_string()` |
| `uninlined_format_args` | `format!("{id}.log")` | `format!("{}.log", id)` |
| `undocumented_unsafe_blocks` | `// SAFETY:` above each `unsafe` block | a bare `unsafe {}` |

- Paths are at most two segments: functions keep their module (`fs::write`, `env::var`), and
  `io::`/`fmt::` items keep theirs (`io::Result`, `fmt::Formatter`). tokio's `Command` and `Mutex`
  are always `use tokio::process::Command as AsyncCommand;` and
  `use tokio::sync::Mutex as AsyncMutex;`; a bare `Command` or `Mutex` is std's.
- JSON (the `At` trait in `src/daemon.rs`): write with `*value.at_mut("k") = …`, never
  `value["k"] = …`, which panics on a non-object. `.at(i)` reads without panicking.
- A struct's 4th `bool` (`struct_excessive_bools`) becomes a small enum.
- Discarding a result (`unused_results`): `drop(x)` for a value with a destructor (a guard, a
  `Child`, a `Result` holding one), `_ = expr;` otherwise. Never `let _ = …` or `let _: T = …`.
- Doc comments end each paragraph with punctuation (`doc_paragraphs_missing_punctuation`).
- Outside tests, no `unwrap`, `expect`, `panic!`, `todo!` or `unreachable!`: return an error
  (`daemon.md` for coded errors) or handle the case.

## Renames

- rust-analyzer's rename misses names inside `json!` and some test struct literals. After a rename,
  grep the old name across `src/` and `tests/`.
- Read every closure and inner scope the rename touched. Why: one rename produced
  `find(|lease| lease.id == lease.id)`, which compiles and is always true.
- A rename that reaches a JSON key, a clap flag or help text: see `cli.md`.

## Comments

- Only a non-obvious why. Comment code that looks wrong or redundant so nobody "tidies" it:
  `// After dequeuing: a lease handed over meanwhile is still in rx.` (`daemon/dibs.rs`).
- A comment naming an outside cause (a tool's quirk, a platform limit) names it concretely, and
  the tool version it was seen on, as the simctl retry in `src/eco/xcode_launch.sh` does.
- `// ponytail:` marks a known limitation or judgment call and what would change it
  (`src/logs.rs`: reads the whole file to take the tail; seek backwards if logs grow past a few MB).

## Quality Gates

- `collie run lint` is clean, with no new `[lints]` entry and no threshold raised.
- No `#[allow]`, `#[expect]` or `let _` in the diff.
- After a rename: the old name is gone from `src/` and `tests/`, and no closure compares a binding
  with itself.

## Anti-Patterns

- Raising a threshold or adding an exception to get a change through.
- Splitting a function at an arbitrary line to dodge `too_many_lines`: the helper takes one
  coherent block and is named for it.
- Silencing `unused_results` with `let _ =` where the value must be kept or checked.
