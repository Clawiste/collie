use super::leases::drop_leases;
use super::methods::send;
use super::stop::stop_where;
use super::{At as _, Shared, home, now_ms};
use serde_json::{Value, json};
use std::env;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::time;
use tokio::time::sleep;

fn herdr_socket() -> PathBuf {
    env::var_os("HERDR_SOCKET_PATH")
        .map_or_else(|| home().join(".config/herdr/herdr.sock"), PathBuf::from)
}

async fn herdr_call(method: &str, params: Value) -> Option<Value> {
    let call = async {
        let mut stream = UnixStream::connect(herdr_socket()).await.ok()?;
        let req = json!({"id": "collie", "method": method, "params": params});
        stream.write_all(format!("{req}\n").as_bytes()).await.ok()?;
        let mut line = String::new();
        _ = BufReader::new(stream).read_line(&mut line).await.ok()?;
        serde_json::from_str::<Value>(&line)
            .ok()
            .map(|reply| reply.at("result").clone())
    };
    time::timeout(Duration::from_secs(1), call).await.ok().flatten()
}

/// Best effort: the herdr agent name (or kind) running in the holder's pane.
pub(super) async fn agent_name(holder: &str) -> Option<String> {
    if holder.starts_with("host:") {
        return None;
    }
    let reply = herdr_call("agent.list", json!({})).await?;
    let agent = reply.at("agents").as_array()?.iter().find(|agent| agent["pane_id"] == holder)?;
    agent["name"].as_str().or_else(|| agent["agent"].as_str()).map(Into::into)
}

pub(super) fn closed_pane(frame: &Value) -> Option<&str> {
    match frame.at("event").as_str() {
        Some("pane_closed" | "pane_exited") => frame.at("data").at("pane_id").as_str(),
        _ => None,
    }
}

pub(super) async fn watch_herdr(daemon: Shared) -> ! {
    loop {
        if let Ok(stream) = UnixStream::connect(herdr_socket()).await {
            let (reader, mut w) = stream.into_split();
            let types = ["pane.closed", "pane.exited"].map(|event| json!({"type": event}));
            let sub = json!({
                "id": "collie",
                "method": "events.subscribe",
                "params": {"subscriptions": types}
            });
            if send(&mut w, &sub).await.is_ok() {
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let frame: Value = serde_json::from_str(&line).unwrap_or_default();
                    if let Some(pane) = closed_pane(&frame) {
                        drop(drop_leases(&daemon, |ls| ls.release_holder(pane, now_ms())).await);
                        drop(stop_where(&daemon, |proc| proc.holder == pane).await);
                        daemon.changed();
                    }
                }
            }
        }
        // herdr not running, or it restarted: retry quietly
        sleep(Duration::from_secs(5)).await;
    }
}
