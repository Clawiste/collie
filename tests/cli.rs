// Without it, clippy's `tests_outside_test_module` takes an integration test crate's tests for
// strays.
#![cfg(test)]

#[path = "cli/dibs.rs"]
mod dibs;
#[path = "cli/harness.rs"]
mod harness;
#[path = "cli/history.rs"]
mod history;
#[path = "cli/logs.rs"]
mod logs;
#[path = "cli/problems.rs"]
mod problems;
#[path = "cli/remote.rs"]
mod remote;
#[path = "cli/runs.rs"]
mod runs;
#[path = "cli/wait.rs"]
mod wait;
