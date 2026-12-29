use super::dibs::drop_leases;
use super::methods::send;
use super::stop::stop_where;
use super::update::{Doing, Working};
use super::{At as _, Shared, home, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::env;
use std::mem;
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

/// herdr 0.9.2 gives a pane moved to another workspace a new `id`; it keeps its `terminal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Pane {
    pub(super) id: String,
    pub(super) terminal: String,
}

/// The panes in herdr's answer to `pane.list`; None when it isn't one, or lists none.
fn listed(reply: &Value) -> Option<Vec<Pane>> {
    if reply.at("type") != "pane_list" {
        return None;
    }
    let panes = reply.at("panes").as_array()?.iter().map(|pane| {
        Some(Pane {
            id: pane.at("pane_id").as_str()?.to_owned(),
            terminal: pane.at("terminal_id").as_str()?.to_owned(),
        })
    });
    panes.collect::<Option<Vec<_>>>().filter(|open| !open.is_empty())
}

pub(super) async fn open_panes() -> Option<Vec<Pane>> {
    listed(&herdr_call("pane.list", json!({})).await?)
}

fn closed_since(before: Vec<Pane>, now: &[Pane]) -> Vec<Pane> {
    let open = |pane: &Pane| {
        now.iter().any(|other| other.id == pane.id || other.terminal == pane.terminal)
    };
    before.into_iter().filter(|pane| !open(pane)).collect()
}

/// Stops what `pane` runs and releases its dibs.
async fn close_pane(daemon: &Shared, pane: &str) {
    let Some(_working) = Working::begin(daemon, "stop", Some(pane), Doing::Works) else {
        return;
    };
    drop(drop_leases(daemon, |ls| ls.release_holder(pane, now_ms())).await);
    drop(stop_where(daemon, |proc| proc.holder == pane).await);
    daemon.changed();
}

/// Closes the panes an update carried over and herdr no longer lists, on the first connection only:
/// a herdr that comes back later may be another one.
pub(super) async fn watch_herdr(daemon: Shared) -> ! {
    let mut carried = mem::take(&mut daemon.lock().swap.panes);
    loop {
        let mut unchecked = mem::take(&mut carried);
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
                    let before = mem::take(&mut unchecked);
                    if !before.is_empty()
                        && frame.at("result").at("type") == "subscription_started"
                        && let Some(_working) = Working::begin(&daemon, "stop", None, Doing::Works)
                        && let Some(now) = open_panes().await
                    {
                        for pane in closed_since(before, &now) {
                            close_pane(&daemon, &pane.id).await;
                        }
                    }
                    if let Some(pane) = closed_pane(&frame) {
                        close_pane(&daemon, pane).await;
                    }
                }
            }
        }
        // Its list may be another herdr's by the time an update looks.
        daemon.lock().swap.panes.clear();
        // herdr not running, or it restarted: retry quietly
        sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panes(of: &[(&str, &str)]) -> Vec<Pane> {
        let pane =
            |&(id, terminal): &(&str, &str)| Pane { id: id.into(), terminal: terminal.into() };
        of.iter().map(pane).collect()
    }

    #[test]
    fn a_pane_is_closed_when_neither_its_id_nor_its_terminal_is_listed_anymore() {
        let before = panes(&[
            ("w1:p1", "t1"),
            ("w1:p2", "t2"),
            ("w1:p3", "t3"),
            ("w1:p4", "t4"),
        ]);
        let now = panes(&[
            ("w1:p1", "t1"),
            ("w2:p1", "t2"),
            ("w1:p3", "t9"),
            ("w1:p5", "t5"),
        ]);
        assert_eq!(
            closed_since(before, &now),
            panes(&[("w1:p4", "t4")]),
            "p1 is open, p2 moved to w2, p3 runs in another terminal, p5 is new"
        );
    }

    #[test]
    fn only_a_whole_list_of_panes_says_which_are_open() {
        let pane = json!({"pane_id": "w1:p1", "terminal_id": "t1", "focused": true});
        let list = |found: Value| json!({"type": "pane_list", "panes": found});
        assert_eq!(listed(&list(json!([pane]))), Some(panes(&[("w1:p1", "t1")])));
        for (reply, what) in [
            (Value::Null, "an error has no result"),
            (list(json!([])), "an empty list"),
            (list(json!([pane, {"pane_id": "w1:p2"}])), "a pane without its terminal"),
            (list(json!({"w1:p1": pane})), "not a list"),
            (json!({"type": "pane_info", "panes": [pane]}), "another answer"),
        ] {
            assert_eq!(listed(&reply), None, "{what}");
        }
    }
}
