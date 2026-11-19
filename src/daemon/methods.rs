use super::history::{follow, history, read_logs};
use super::leases::{acquire, release};
use super::problems::problems;
use super::remote_copy::prune_dir;
use super::remote_watch::end_forward;
use super::results::tests;
use super::run::{run, run_exec};
use super::sim_devices::drain_retirements;
use super::sim_templates::template;
use super::sims::{set_sim, sims, targets};
use super::stop::stop_where;
use super::wait::wait;
use super::{Coded, D, VERSION, coded, home, newest, now_ms, select, socket_path, toplevel};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::broadcast;

pub(super) async fn send(w: &mut OwnedWriteHalf, v: &Value) -> Result<()> {
    Ok(w.write_all(format!("{v}\n").as_bytes()).await?)
}

async fn subscribe(d: &D, w: &mut OwnedWriteHalf) -> Result<Value> {
    let mut rx = d.tx.subscribe();
    send(w, &json!({"event": "status", "data": d.snapshot()})).await?;
    loop {
        match rx.recv().await {
            Ok(ev) => send(w, &ev).await?,
            // `lagged`: the skipped events may include log lines, so clients reload what they show.
            Err(broadcast::error::RecvError::Lagged(_)) => {
                send(w, &json!({"event": "status", "data": d.snapshot(), "lagged": true})).await?;
            }
            Err(broadcast::error::RecvError::Closed) => bail!("daemon shutting down"),
        }
    }
}

async fn call(d: &D, method: &str, p: &Value) -> Result<Value> {
    let holder = p["holder"].as_str().unwrap_or_default();
    let cwd = PathBuf::from(p["cwd"].as_str().unwrap_or_default());
    let target = p["target"].as_str();
    let id = || p["id"].as_u64().context("missing dibs id");
    let scoped = matches!((method, target), ("stop" | "wait" | "logs" | "tests", Some(_)))
        || method == "history" && p["here"] == true;
    let here = if scoped {
        let c = cwd.clone();
        tokio::task::spawn_blocking(move || toplevel(&c)).await?
    } else {
        None
    };
    match method {
        "targets" => targets(d, &cwd, p).await,
        "sims" => sims(d).await,
        "sim.template" => template(d, &cwd, target, holder, p).await,
        "sim.set" => set_sim(d, &cwd, target, p).await,
        "run" => run(d, &cwd, target.context("missing target")?, holder, p, false).await,
        "build" => run(d, &cwd, target.context("missing target")?, holder, p, true).await,
        "exec" => run_exec(d, &cwd, holder, p).await,
        "stop" => {
            let ids = match target {
                Some(_) => {
                    let st = d.lock();
                    select(&st.procs, &cwd, here.as_deref(), target, holder)
                        .iter()
                        .map(|pr| pr.id.clone())
                        .collect()
                }
                None => vec![],
            };
            if target.is_some() && ids.is_empty() {
                newest(d, &cwd, here.as_deref(), target, holder)?;
            }
            let stopped = if target.is_some() {
                stop_where(d, |pr| ids.contains(&pr.id)).await
            } else {
                stop_where(d, |pr| pr.holder == holder).await
            };
            Ok(json!({"stopped": stopped}))
        }
        "status" => Ok(d.snapshot()),
        "logs" => read_logs(d, p, &cwd, here.as_deref(), holder),
        "problems" => {
            let (d, cwd, rescan, new) =
                (Arc::clone(d), cwd.clone(), p["rescan"] == true, p["new"] == true);
            Ok(tokio::task::spawn_blocking(move || problems(&d, &cwd, rescan, new)).await?)
        }
        "history" => Ok(history(d, p, target, &cwd, here.as_deref())),
        "tests" => tests(d, p, target, &cwd, here.as_deref()),
        "wait" => {
            let proc_id = newest(d, &cwd, here.as_deref(), target, holder)?;
            wait(d, &proc_id, p["until"].as_str().unwrap_or_default(), p["timeout_ms"].as_u64())
                .await
        }
        "lease.acquire" => acquire(d, p, holder).await,
        "lease.release" => release(d, p).await,
        "lease.renew" => {
            let id = id()?;
            let l = d
                .lock()
                .leases
                .renew(id, now_ms())
                .ok_or_else(|| coded("not_found", format!("no dibs {id}")))?;
            d.changed();
            Ok(json!(l))
        }
        "lease.list" => {
            let s = d.snapshot();
            Ok(json!({"leases": s["leases"], "queue": s["queue"]}))
        }
        // From another daemon's `watch_remote`; no CLI.
        "prune.dir" => {
            prune_dir(
                d,
                Path::new(p["path"].as_str().context("missing path")?),
                &home().join("Library/Developer/Xcode/DerivedData"),
            )
            .await
        }
        "daemon.stop" => {
            // A run either claimed before this (and is stopped here) or sees the flag.
            d.lock().stopping = true;
            Ok(json!({"stopped": stop_where(d, |_| true).await}))
        }
        other => bail!(coded("unknown_method", format!("unknown method {other}"))),
    }
}

pub(super) async fn conn(d: D, stream: UnixStream) {
    let (reader, mut w) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let req: Value = serde_json::from_str(&line).unwrap_or_default();
        let (id, m, p) = (&req["id"], req["method"].as_str().unwrap_or_default(), &req["params"]);
        let holder = p["holder"].as_str().unwrap_or_default();
        let cwd = PathBuf::from(p["cwd"].as_str().unwrap_or_default());
        let res = match m {
            "subscribe" => subscribe(&d, &mut w).await,
            "logs" if p["follow"] == true => follow(&d, p, &cwd, holder, &mut w).await,
            _ => call(&d, m, p).await,
        };
        // `built` lets a client tell it talks to an older daemon than itself; `version`, another
        // daemon that it runs another commit.
        let frame = match res {
            Ok(result) => json!({"id": id, "result": result, "built": d.built, "version": VERSION}),
            Err(err) => {
                let code = err.downcast_ref::<Coded>().map_or("error", |c| &c.0);
                json!({
                    "id": id,
                    "error": {"code": code, "message": format!("{err:#}")},
                    "built": d.built,
                    "version": VERSION
                })
            }
        };
        if send(&mut w, &frame).await.is_err() {
            return;
        }
        if m == "daemon.stop" {
            end_forward();
            // Unlinked first, so no new client reaches this daemon during the drain and starts a
            // process it would orphan.
            drop(std::fs::remove_file(socket_path()));
            drain_retirements(&d).await;
            std::process::exit(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use crate::daemon::{Daemon, State};
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[tokio::test]
    async fn an_exec_named_after_the_test_target_leaves_its_tests_alone() {
        let (dir, logs) = (scratch(), scratch());
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![],
                leases: Leases::default(),
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: dir.clone(),
            logs: logs.clone(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let run = |id: &str, kind: &str, since: u64| {
            json!({"id": id, "target": "cargo test", "kind": kind, "dir": "/w", "since": since})
                .to_string()
        };
        std::fs::write(
            dir.join("history.jsonl"),
            format!("{}\n", [run("t-1", "test", 1), run("x-2", "exec", 2)].join("\n")),
        )
        .unwrap();
        let results = |tests: &[&str]| {
            let tests: Vec<_> =
                tests.iter().map(|id| json!({"id": id, "status": "passed"})).collect();
            json!({"sep": "::", "only": false, "tests": tests}).to_string()
        };
        std::fs::write(logs.join("t-1.tests.json"), results(&["tests::a", "tests::b"])).unwrap();
        std::fs::write(logs.join("x-2.tests.json"), results(&["tests::a"])).unwrap();
        let v = call(&d, "tests", &json!({"target": "cargo test", "cwd": "/w"})).await.unwrap();
        let ids: Vec<_> = v["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            ids,
            ["tests::a", "tests::b"],
            "`collie exec cargo test -- a` is no full run of the target"
        );
    }
}
