use crate::daemon::{self, At as _, coded};
use crate::{request, send, tui};
use anyhow::{Result, bail};
use serde_json::{Value, json};

/// `collie logs` with the request's `params`, `since` as typed: streams with `follow`, prints
/// only the cursor with `mark`.
pub(crate) fn cmd_logs(json: bool, mut params: Value, follow: bool, mark: bool) -> Result<()> {
    let after = params.at("since").as_str().and_then(|since| {
        let (n, unit) = since.split_at_checked(since.len().checked_sub(1)?)?;
        let unit_ms = match unit {
            "s" => 1000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return None,
        };
        Some(daemon::now_ms().saturating_sub(n.parse::<u64>().ok()?.saturating_mul(unit_ms)))
    });
    if let Some(ms) = after {
        *params.at_mut("since") = Value::Null;
        *params.at_mut("after") = ms.into();
    }
    let since_cursor = params.at("since").is_string();
    if since_cursor && params.at("process").is_string() {
        bail!(coded(
            "bad_request",
            "a cursor names its run already: drop --run, or pass --since a duration (10m)"
        ));
    }
    if since_cursor && params.at("tail").is_u64() {
        bail!(coded(
            "bad_request",
            "a cursor reads every record after it: drop --tail, or pass --since a duration (10m)"
        ));
    }
    if follow {
        for frame in send("logs", params)? {
            print_record(json, frame?.at("data"));
        }
        return Ok(());
    }
    let target = params.at("target").as_str().unwrap_or_default().to_owned();
    let reply = request("logs", params)?;
    if let (Some(id), Some(state)) = (
        reply.at("ended_run").at("id").as_str(),
        reply.at("ended_run").at("state").as_str(),
    ) {
        let ago = tui::ago(
            daemon::now_ms()
                .saturating_sub(reply.at("ended_run").at("ended_at").as_u64().unwrap_or_default()),
        );
        let note = if target == id {
            format!("{id} isn't running ({state}, ended {ago} ago)")
        } else {
            format!("{target} isn't running; showing its last run {id} ({state}, ended {ago} ago)")
        };
        if json {
            eprintln!("{}", json!({"warning": note}));
        } else {
            eprintln!("note: {note}");
        }
    }
    if let (Some(old), Some(latest)) = (
        reply.at("stale").at("process").as_str(),
        reply.at("stale").at("latest").as_str(),
    ) {
        let w = format!(
            "cursor is for ended run {old}; latest is {latest} (collie logs --all --run {latest} \
            reads it)"
        );
        if json {
            eprintln!("{}", json!({"warning": w}));
        } else {
            eprintln!("warning: {w}");
        }
    }
    let cursor = reply.at("cursor").as_str().unwrap_or_default();
    if !mark {
        for record in reply.at("records").as_array().into_iter().flatten() {
            print_record(json, record);
        }
    }
    match (json, mark) {
        (true, _) => println!("{}", json!({"cursor": cursor})),
        (false, true) => println!("{cursor}"),
        (false, false) if since_cursor => println!("cursor: {cursor}"),
        (false, false) => {}
    }
    Ok(())
}

fn print_record(json: bool, record: &Value) {
    if json {
        println!("{record}");
    } else {
        let get = |key: &str| record[key].as_str().unwrap_or_default().to_owned();
        println!("{:5} {:6} {}", get("level"), get("source"), get("line"));
    }
}
