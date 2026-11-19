use super::leases::drop_leases;
use super::methods::send;
use super::stop::stop_where;
use super::{At as _, D, home, now_ms};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::time::sleep;

fn herdr_socket() -> PathBuf {
    std::env::var_os("HERDR_SOCKET_PATH")
        .map_or_else(|| home().join(".config/herdr/herdr.sock"), PathBuf::from)
}

async fn herdr_call(method: &str, params: Value) -> Option<Value> {
    let call = async {
        let mut s = UnixStream::connect(herdr_socket()).await.ok()?;
        let req = json!({"id": "collie", "method": method, "params": params});
        s.write_all(format!("{req}\n").as_bytes()).await.ok()?;
        let mut line = String::new();
        _ = BufReader::new(s).read_line(&mut line).await.ok()?;
        serde_json::from_str::<Value>(&line).ok().map(|v| v.at("result").clone())
    };
    tokio::time::timeout(Duration::from_secs(1), call).await.ok().flatten()
}

/// Best effort: the herdr agent name (or kind) running in the holder's pane.
pub(super) async fn agent_name(holder: &str) -> Option<String> {
    if holder.starts_with("host:") {
        return None;
    }
    let r = herdr_call("agent.list", json!({})).await?;
    let a = r.at("agents").as_array()?.iter().find(|a| a["pane_id"] == holder)?;
    a["name"].as_str().or_else(|| a["agent"].as_str()).map(Into::into)
}

pub(super) fn closed_pane(frame: &Value) -> Option<&str> {
    match frame.at("event").as_str() {
        Some("pane_closed" | "pane_exited") => frame.at("data").at("pane_id").as_str(),
        _ => None,
    }
}

pub(super) async fn watch_herdr(d: D) -> ! {
    loop {
        if let Ok(s) = UnixStream::connect(herdr_socket()).await {
            let (r, mut w) = s.into_split();
            let types = ["pane.closed", "pane.exited"].map(|t| json!({"type": t}));
            let sub = json!({
                "id": "collie",
                "method": "events.subscribe",
                "params": {"subscriptions": types}
            });
            if send(&mut w, &sub).await.is_ok() {
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let frame: Value = serde_json::from_str(&l).unwrap_or_default();
                    if let Some(pane) = closed_pane(&frame) {
                        drop(drop_leases(&d, |ls| ls.release_holder(pane, now_ms())).await);
                        drop(stop_where(&d, |p| p.holder == pane).await);
                        d.changed();
                    }
                }
            }
        }
        // herdr not running, or it restarted: retry quietly
        sleep(Duration::from_secs(5)).await;
    }
}
