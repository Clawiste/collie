use super::dibs::{acquire, release};
use super::feed::events;
use super::history::{follow, history, read_logs};
use super::pins::set_pin;
use super::problems::problems;
use super::remote_copy::{copy_changes, prune_dir};
use super::results::tests;
use super::run::{run, run_exec};
use super::sim_templates::template;
use super::sims::{set_sim, sims, targets};
use super::stop::stop_where;
use super::update::{Doing, Working, closed, moving, ready, working};
use super::update_swap::Update;
use super::wait::wait;
use super::{
    At as _, Coded, Daemon, Moving, Shared, VERSION, coded, home, newest, now_ms, select, toplevel,
};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::future::poll_fn;
use std::io;
use std::io::Write as _;
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::net::UnixStream as StdStream;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Interest, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{broadcast, mpsc};
use tokio::task;
use tokio::time;

// From libc, which std has no stable wrapper for.
unsafe extern "C" {
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
}

pub(super) async fn send(w: &mut OwnedWriteHalf, msg: &Value) -> Result<()> {
    Ok(w.write_all(format!("{msg}\n").as_bytes()).await?)
}

/// Writes what the socket takes at once. Not through `w`, since tokio isn't told of all new room:
/// on macOS (27.0) not of what a larger `SO_SNDBUF` makes, on Linux of none while more than a
/// quarter of the socket's room is taken.
fn fill(w: &OwnedWriteHalf, rest: &mut &[u8]) -> io::Result<()> {
    let mut stream = StdStream::from(w.as_ref().as_fd().try_clone_to_owned()?);
    match stream.write(rest) {
        Ok(sent) => *rest = rest.get(sent..).unwrap_or_default(),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
        Err(err) => return Err(err),
    }
    Ok(())
}

/// `send` to a client that may not be reading. Once an update closes the daemon, the socket takes
/// what doesn't fit, and the client still finds it there when the daemon is gone. An update doesn't
/// wait for the `answered` request while its client takes nothing for 5 s.
pub(super) async fn tell(
    daemon: &Shared,
    w: &mut OwnedWriteHalf,
    msg: &Value,
    answered: Option<&Working>,
) -> Result<()> {
    const SOL_SOCKET: i32 = if cfg!(target_os = "macos") { 0xffff } else { 1 };
    const SO_SNDBUF: i32 = if cfg!(target_os = "macos") { 0x1001 } else { 7 };
    let line = format!("{msg}\n");
    let mut rest = line.as_bytes();
    let mut taken = Instant::now();
    loop {
        let before = rest.len();
        tokio::select! {
            biased;
            sent = w.write_all_buf(&mut rest) => return Ok(sent?),
            () = closed(daemon) => break,
            () = time::sleep(Duration::from_secs(1)), if answered.is_some() => {}
        }
        fill(w, &mut rest)?;
        if rest.len() < before {
            taken = Instant::now();
        }
        if let Some(request) = answered {
            let unread = taken.elapsed() >= Duration::from_secs(5);
            request.now(if unread { Doing::Unread } else { Doing::Works });
        }
    }
    // ponytail: Linux makes it about 8 MB by default (7.0), 416 KB on older kernels, so a longer
    // rest still gets cut there; hand it over to the new build if lines grow that long.
    let room: i32 = 4 * 1024 * 1024;
    // SAFETY: `w` is an open socket for the call, which only reads `room`'s 4 bytes.
    unsafe {
        _ = setsockopt(w.as_ref().as_raw_fd(), SOL_SOCKET, SO_SNDBUF, &raw const room, 4);
    }
    fill(w, &mut rest)?;
    Ok(w.write_all_buf(&mut rest).await?)
}

pub(super) async fn subscribe(daemon: &Shared, w: &mut OwnedWriteHalf) -> Result<Value> {
    let mut rx = daemon.tx.subscribe();
    let mut cut = pin!(closed(daemon));
    tell(daemon, w, &json!({"event": "status", "data": daemon.snapshot()}), None).await?;
    loop {
        let next = tokio::select! {
            biased;
            () = &mut cut => Err(broadcast::error::RecvError::Closed),
            next = rx.recv() => next,
        };
        match next {
            Ok(ev) => tell(daemon, w, &ev, None).await?,
            // `lagged`: the skipped events may include log lines, so clients reload what they show.
            Err(broadcast::error::RecvError::Lagged(_)) => {
                let status = json!({"event": "status", "data": daemon.snapshot(), "lagged": true});
                tell(daemon, w, &status, None).await?;
            }
            Err(broadcast::error::RecvError::Closed) => bail!("daemon shutting down"),
        }
    }
}

pub(super) async fn call(daemon: &Shared, method: &str, params: &Value) -> Result<Value> {
    let holder = params["holder"].as_str().unwrap_or_default();
    let cwd = PathBuf::from(params["cwd"].as_str().unwrap_or_default());
    let target = params["target"].as_str();
    let id = || params["id"].as_u64().context("missing dibs id");
    let scoped = matches!((method, target), ("stop" | "wait" | "logs" | "tests", Some(_)))
        || method == "history" && params["here"] == true;
    let here = if scoped {
        let dir = cwd.clone();
        task::spawn_blocking(move || toplevel(&dir)).await?
    } else {
        None
    };
    match method {
        "targets" => targets(daemon, &cwd, params).await,
        "sims" => sims(daemon).await,
        "sim.template" => template(daemon, &cwd, target, holder, params).await,
        "sim.set" => set_sim(daemon, &cwd, target, params).await,
        "pin.set" => set_pin(daemon, &cwd, target, params).await,
        "run" => run(daemon, &cwd, target.context("missing target")?, holder, params, false).await,
        "build" => run(daemon, &cwd, target.context("missing target")?, holder, params, true).await,
        "exec" => run_exec(daemon, &cwd, holder, params).await,
        "stop" => {
            let ids = match target {
                Some(_) => {
                    let st = daemon.lock();
                    select(&st.procs, &cwd, here.as_deref(), target, holder)
                        .iter()
                        .map(|pr| pr.id.clone())
                        .collect()
                }
                None => vec![],
            };
            if target.is_some() && ids.is_empty() {
                drop(newest(daemon, &cwd, here.as_deref(), target, holder)?);
            }
            let stopped = if target.is_some() {
                stop_where(daemon, |pr| ids.contains(&pr.id)).await
            } else {
                stop_where(daemon, |pr| pr.holder == holder).await
            };
            Ok(json!({"stopped": stopped}))
        }
        "status" => Ok(daemon.snapshot()),
        "events" => events(daemon, params).await,
        "logs" => read_logs(daemon, params, &cwd, here.as_deref(), holder),
        "problems" => {
            let (owned, dir, rescan, new) =
                (Arc::clone(daemon), cwd.clone(), params["rescan"] == true, params["new"] == true);
            Ok(task::spawn_blocking(move || problems(&owned, &dir, rescan, new)).await?)
        }
        "history" => Ok(history(daemon, params, target, &cwd, here.as_deref())),
        "tests" => tests(daemon, params, target, &cwd, here.as_deref()),
        "wait" => {
            let proc_id = newest(daemon, &cwd, here.as_deref(), target, holder)?;
            wait(
                daemon,
                &proc_id,
                params["until"].as_str().unwrap_or_default(),
                params["timeout_ms"].as_u64(),
            )
            .await
        }
        "lease.acquire" => acquire(daemon, params, holder).await,
        "lease.release" => release(daemon, params).await,
        "lease.renew" => {
            let lease_id = id()?;
            let lease = daemon
                .lock()
                .leases
                .renew(lease_id, now_ms())
                .ok_or_else(|| coded("not_found", format!("no dibs {lease_id}")))?;
            daemon.changed();
            Ok(json!(lease))
        }
        "lease.list" => {
            let snapshot = daemon.snapshot();
            Ok(json!({"leases": snapshot.at("leases"), "queue": snapshot.at("queue")}))
        }
        // From another daemon's `sync_for` and `leave_copy`; no CLI.
        "copy.changes" => copy_changes(daemon, params).await,
        // From another daemon's `watch_remote`; no CLI.
        "prune.dir" => {
            prune_dir(
                daemon,
                Path::new(params["path"].as_str().context("missing path")?),
                &home().join("Library/Developer/Xcode/DerivedData"),
            )
            .await
        }
        "daemon.stop" => {
            // A run either claimed before this (and is stopped here) or sees the flag.
            daemon.lock().stopping = true;
            Ok(json!({"stopped": stop_where(daemon, |_| true).await}))
        }
        other => bail!(coded("unknown_method", format!("unknown method {other}"))),
    }
}

/// The frame that answers request `id`. `built` lets a client tell it talks to an older daemon than
/// itself; `version`, another daemon that it runs another commit.
pub(super) fn answer(daemon: &Daemon, id: &Value, res: Result<Value>) -> Value {
    match res {
        Ok(result) => {
            json!({"id": id, "result": result, "built": daemon.built, "version": VERSION})
        }
        Err(err) => {
            let moving = err.downcast_ref::<Moving>();
            let other = if moving.is_some() { "unavailable" } else { "error" };
            let code = err.downcast_ref::<Coded>().map_or(other, |coded| &coded.0);
            let mut frame = json!({
                "id": id,
                "error": {"code": code, "message": format!("{err:#}")},
                "built": daemon.built,
                "version": VERSION
            });
            if let Some(Moving(_, resend)) = moving {
                *frame.at_mut("resend") = resend.clone();
            }
            frame
        }
    }
}

/// Ends once the client closed its side, also behind another request it sent, which waits its turn.
/// Every poll looks anew, so what a `select!` polls after it never goes on without the client.
async fn left(lines: &mut Lines<BufReader<OwnedReadHalf>>) {
    let socket = lines.get_ref().get_ref();
    while socket.ready(Interest::READABLE).await.is_ok_and(|now| !now.is_read_closed()) {
        // It stays ready with a request unread, and at times after all was read (tokio 1.54.1).
        let mut again = pin!(time::sleep(Duration::from_secs(1)));
        poll_fn(|cx| match pin!(socket.ready(Interest::READABLE)).poll(cx) {
            Poll::Ready(Ok(now)) if !now.is_read_closed() => again.as_mut().poll(cx),
            Poll::Ready(_) | Poll::Pending => Poll::Ready(()),
        })
        .await;
    }
}

/// The caller has counted it in `unread`. `end` tells the daemon to stop, or to update.
pub(super) async fn conn(daemon: Shared, stream: UnixStream, end: mpsc::Sender<Option<Update>>) {
    let (reader, mut w) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut next = tokio::select! {
        biased;
        read = lines.next_line() => read.ok().flatten(),
        () = closed(&daemon) => {
            let unread = answer(&daemon, &Value::Null, Err(moving(json!({}))));
            drop(fill(&w, &mut format!("{unread}\n").as_bytes()));
            None
        }
    };
    {
        let mut st = daemon.lock();
        st.swap.unread = st.swap.unread.saturating_sub(1);
    }
    while let Some(line) = next {
        let req: Value = serde_json::from_str(&line).unwrap_or_default();
        let (id, method, params) =
            (req.at("id"), req.at("method").as_str().unwrap_or_default(), req.at("params"));
        let holder = params["holder"].as_str().unwrap_or_default();
        let cwd = PathBuf::from(params["cwd"].as_str().unwrap_or_default());
        let (res, answered) = match method {
            "daemon.update" => {
                // Before `ready` closes the daemon, after which nothing may fail.
                let client = w.as_ref().as_fd().try_clone_to_owned();
                let updated = match client {
                    Ok(owned) => {
                        ready(&daemon, &req, &mut w, left(&mut lines)).await.map(|to| (owned, to))
                    }
                    Err(err) => Err(err.into()),
                };
                match updated {
                    Ok((owned, Some(binary))) => {
                        // Its drop would shut the connection down, which `owned` shares.
                        w.forget();
                        let update = Update::new(owned.into(), id.clone(), binary);
                        drop(end.send(Some(update)).await);
                        return;
                    }
                    Ok((_, None)) => {
                        let version = env!("CARGO_PKG_VERSION");
                        let current = json!({"updated": false, "running": true,
                            "version": version, "built": daemon.built});
                        (Ok(current), None)
                    }
                    Err(err) => (Err(err), None),
                }
            }
            "subscribe" => {
                let work = subscribe(&daemon, &mut w);
                working(&daemon, method, params, left(&mut lines), work).await
            }
            "logs" if params["follow"] == true => {
                let work = follow(&daemon, params, &cwd, holder, &mut w);
                working(&daemon, method, params, left(&mut lines), work).await
            }
            _ => {
                let work = Box::pin(call(&daemon, method, params));
                working(&daemon, method, params, left(&mut lines), work).await
            }
        };
        let sent = tell(&daemon, &mut w, &answer(&daemon, id, res), answered.as_ref()).await;
        if method == "daemon.stop" {
            drop(end.send(None).await);
            return;
        }
        if sent.is_err() {
            return;
        }
        drop(answered);
        next = lines.next_line().await.ok().flatten();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::State;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use crate::daemon::update::Swap;
    use std::collections::HashSet;
    use std::fs;
    use std::sync::Mutex;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn a_client_that_closed_has_left_also_behind_another_request() {
        for more in ["", "{}\n"] {
            let (mut client, stream) = UnixStream::pair().unwrap();
            let (reader, _writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            client.write_all(b"{}\n").await.unwrap();
            assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("{}"));
            client.write_all(more.as_bytes()).await.unwrap();
            let brief = time::timeout(Duration::from_millis(50), left(&mut lines)).await;
            assert!(brief.is_err(), "it is still there");
            drop(client);
            let gone = time::timeout(Duration::from_secs(20), left(&mut lines)).await;
            assert!(gone.is_ok(), "it left, with {more:?} unread");
        }
    }

    #[tokio::test]
    async fn an_exec_named_after_the_test_target_leaves_its_tests_alone() {
        let (dir, logs) = (scratch(), scratch());
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![],
                leases: Leases::default(),
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
                swap: Swap::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: dir.clone(),
            logs: logs.clone(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let run = |id: &str, kind: &str, since: u64| {
            json!({"id": id, "target": "cargo test", "kind": kind, "dir": "/w", "since": since})
                .to_string()
        };
        fs::write(
            dir.join("history.jsonl"),
            format!("{}\n", [run("t-1", "test", 1), run("x-2", "exec", 2)].join("\n")),
        )
        .unwrap();
        let results = |tests: &[&str]| {
            let records: Vec<_> =
                tests.iter().map(|id| json!({"id": id, "status": "passed"})).collect();
            json!({"sep": "::", "only": false, "tests": records}).to_string()
        };
        fs::write(logs.join("t-1.tests.json"), results(&["tests::a", "tests::b"])).unwrap();
        fs::write(logs.join("x-2.tests.json"), results(&["tests::a"])).unwrap();
        let reply = call(&daemon, "tests", &json!({"target": "cargo test", "cwd": "/w"}))
            .await
            .unwrap();
        let ids: Vec<_> = reply["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|test| test["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            ids,
            ["tests::a", "tests::b"],
            "`collie exec cargo test -- a` is no full run of the target"
        );
    }
}
