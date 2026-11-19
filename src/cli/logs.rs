use crate::daemon::{self, coded};
use crate::{request, send, tui};
use anyhow::{Result, bail};
use serde_json::{Value, json};

/// `collie logs` with the request's params `p`, `since` as typed: streams with `follow`, prints
/// only the cursor with `mark`.
pub(crate) fn cmd_logs(json: bool, mut p: Value, follow: bool, mark: bool) -> Result<()> {
    let after = p["since"].as_str().and_then(|s| {
        let (n, unit) = s.split_at_checked(s.len().checked_sub(1)?)?;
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
        (p["since"], p["after"]) = (Value::Null, ms.into());
    }
    let since_cursor = p["since"].is_string();
    if since_cursor && p["process"].is_string() {
        bail!(coded(
            "bad_request",
            "a cursor names its run already: drop --run, or pass --since a duration (10m)"
        ));
    }
    if since_cursor && p["tail"].is_u64() {
        bail!(coded(
            "bad_request",
            "a cursor reads every record after it: drop --tail, or pass --since a duration (10m)"
        ));
    }
    if follow {
        for frame in send("logs", p)? {
            print_record(json, &frame?["data"]);
        }
        return Ok(());
    }
    let target = p["target"].as_str().unwrap_or_default().to_owned();
    let v = request("logs", p)?;
    if let (Some(id), Some(state)) =
        (v["ended_run"]["id"].as_str(), v["ended_run"]["state"].as_str())
    {
        let ago = tui::ago(
            daemon::now_ms()
                .saturating_sub(v["ended_run"]["ended_at"].as_u64().unwrap_or_default()),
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
    if let (Some(old), Some(latest)) =
        (v["stale"]["process"].as_str(), v["stale"]["latest"].as_str())
    {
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
    let cursor = v["cursor"].as_str().unwrap_or_default();
    if !mark {
        for r in v["records"].as_array().into_iter().flatten() {
            print_record(json, r);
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

fn print_record(json: bool, r: &Value) {
    if json {
        println!("{r}");
    } else {
        let s = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
        println!("{:5} {:6} {}", s("level"), s("source"), s("line"));
    }
}
