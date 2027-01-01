//! End-to-end tests of the `collie` binary, each against daemons with their own state dirs.

// Without it, clippy's `tests_outside_test_module` takes an integration test crate's tests for
// strays.
#![cfg(test)]

// Cargo links an integration test crate against all of the package's dependencies, so
// `unused_crate_dependencies` flags each one these tests don't use themselves.
use anyhow as _;
use clap as _;
use insta as _;
use ratatui_core as _;
use ratatui_crossterm as _;
use ratatui_widgets as _;
use regex as _;
use serde as _;
use tokio as _;
use toml as _;

#[path = "cli/dibs.rs"]
mod dibs;
#[path = "cli/events.rs"]
mod events;
#[path = "cli/harness.rs"]
mod harness;
#[path = "cli/history.rs"]
mod history;
#[path = "cli/hung.rs"]
mod hung;
#[cfg(target_os = "macos")]
#[path = "cli/inherited.rs"]
mod inherited;
#[path = "cli/logs.rs"]
mod logs;
#[path = "cli/pins.rs"]
mod pins;
#[path = "cli/problems.rs"]
mod problems;
#[path = "cli/remote.rs"]
mod remote;
#[path = "cli/runs.rs"]
mod runs;
#[path = "cli/skill.rs"]
mod skill;
#[path = "cli/tui.rs"]
mod tui;
#[path = "cli/tui_sends.rs"]
mod tui_sends;
#[path = "cli/update.rs"]
mod update;
#[path = "cli/update_reconnect.rs"]
mod update_reconnect;
#[path = "cli/update_wait.rs"]
mod update_wait;
#[path = "cli/wait.rs"]
mod wait;
