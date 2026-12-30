use crate::daemon::{Coded, ascii, coded};
use crate::{Cmd, request_with};
use anyhow::{Result, bail};
use serde_json::json;
use std::io;

/// `collie events`: prints one message, on one line.
pub(crate) fn cmd_events(cmd: &Cmd) -> Result<()> {
    let Cmd::Events { since, logs, tail, timeout, group } = cmd else {
        bail!("not `events`");
    };
    let params = json!({
        // Unused, and set so that a caller whose own dir is gone still gets an answer.
        "cwd": "/",
        "since": since,
        "logs": logs,
        "tail": tail,
        "timeout_ms": timeout,
        "log_group_ms": group
    });
    let message = request_with("events", params, false, true).map_err(|err| {
        if err.is::<io::Error>() && !err.is::<Coded>() {
            coded("unavailable", format!("no collie daemon answers: {err}"))
        } else {
            err
        }
    })?;
    println!("{}", ascii(&message));
    Ok(())
}
