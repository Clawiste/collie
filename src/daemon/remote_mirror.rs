use super::exec::finish;
use super::methods::send;
use super::output::{emit, emit_line};
use super::problems::save_problems;
use super::remote::{map_paths, remote_call, remote_sock, remote_stop, start_remote};
use super::remote_copy::{leave_copy, lost_files};
use super::{At as _, Shared, St, Stage, State, now_ms};
use crate::builds;
use crate::eco::Level;
use crate::logs::{self, LogFile, Record};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::time;
use tokio::time::sleep;

/// The exit a remote process ended with, from its `code` or `signal`; None when it has neither (it
/// never ran).
fn exit_status(code: Option<i64>, signal: Option<i64>) -> Option<ExitStatus> {
    match (code, signal) {
        (Some(exit_code), _) => {
            Some(ExitStatus::from_raw(i32::try_from(exit_code & 0xff).unwrap_or_default() << 8))
        }
        (None, Some(sig)) => {
            Some(ExitStatus::from_raw(i32::try_from(sig & 0x7f).unwrap_or_default()))
        }
        (None, None) => None,
    }
}

/// How a remote process's `end` ends its mirror: whether its build failed (as `lifecycle` reads
/// its own: the build's records only, for targets with a build step; not when stopped there), and
/// its `ending`.
fn remote_end(end: &Value) -> (bool, Option<St>) {
    let ending = serde_json::from_value(end["state"].clone())
        .ok()
        .filter(|state| matches!(state, St::TimedOut | St::Stopped));
    let failed = ending.is_none()
        && end["stage"] == "unbuilt"
        && (end["code"].as_i64().is_some_and(|code| code != 0) || end["signal"].is_i64());
    (failed, ending)
}

/// Copies remote process `rp` (as the remote's `status` shows it) into proxy `id`: what it shows
/// while it runs, its output stamped here once its `output_at` moves on from `seen`, the one last
/// copied. Its end (state, code, signal) waits for `finish`, which comes after its test results are
/// written. False once `id` is gone here.
fn copy_remote(daemon: &Shared, id: &str, rp: &Value, seen: &mut Option<u64>) -> bool {
    let mut st = daemon.lock();
    let Some(proc) = st.procs.iter_mut().find(|proc| proc.id == id) else {
        return false;
    };
    // In this clock: `quiet` measures it against this one, which the remote's needn't match.
    if let Some(at) = rp["output_at"].as_u64()
        && Some(at) != *seen
    {
        (*seen, proc.output_at) = (Some(at), Some(now_ms()));
    }
    if let Ok(state) = serde_json::from_value::<St>(rp["state"].clone())
        && !matches!(state, St::Exited | St::Crashed | St::TimedOut | St::Stopped)
    {
        proc.state = state;
    }
    if let Ok(stage) = serde_json::from_value::<Stage>(rp["stage"].clone()) {
        proc.stage = proc.stage.max(stage);
    }
    (proc.awaits_slot, proc.blocked) = (rp["awaits_slot"] == true, rp["blocked"] == true);
    proc.tests = Some(rp["tests"].clone())
        .filter(|tests| !tests.is_null())
        .or_else(|| proc.tests.take());
    proc.progress = Some(rp["progress"].clone()).filter(|progress| !progress.is_null());
    proc.usage = serde_json::from_value(rp["usage"].clone()).ok();
    proc.simulator = serde_json::from_value(rp["simulator"].clone()).ok();
    drop(st);
    true
}

/// How far `mirror` has followed remote process `rid`: its log's `cursor`, each pulled record's
/// offset there and here (`offsets`), whether the remote answered (`contact`), the pulls that
/// failed in a row, and its `output_at` there as last copied.
struct Follow<'rid> {
    rid: &'rid str,
    cursor: String,
    offsets: Vec<(u64, u64)>,
    contact: bool,
    failed_pulls: u32,
    output_at: Option<u64>,
}

/// Appends remote process `rid`'s log records since `cursor` to `id`'s log, with paths mapped back,
/// and moves the cursor on; `offsets` collects each record's offset there and here, for its test
/// results' cursors.
async fn pull_logs(
    daemon: &Shared,
    id: &str,
    sock: &Path,
    paths: &BTreeMap<String, String>,
    log: &Mutex<LogFile>,
    follow: &mut Follow<'_>,
) -> Result<()> {
    let Follow { cursor, offsets, .. } = follow;
    let reply =
        remote_call(sock, "logs", &json!({"since": cursor}), Duration::from_secs(30)).await?;
    let mut at = logs::parse_cursor(cursor)?.1;
    for record in reply.at("result").at("records").as_array().into_iter().flatten() {
        let Ok(mut rec) = serde_json::from_value::<Record>(record.clone()) else {
            continue;
        };
        // Its length in the remote's file, which `LogFile::append` writes as this same
        // serialisation.
        let len = serde_json::to_vec(&rec)
            .map_or(0, |bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX).saturating_add(1));
        rec.line = map_paths(&rec.line, paths, true);
        offsets.push((at, log.lock().unwrap_or_else(PoisonError::into_inner).len));
        emit(daemon, id, log, rec);
        at = at.saturating_add(len);
    }
    if let Some(next) = reply.at("result").at("cursor").as_str() {
        *cursor = next.into();
    }
    Ok(())
}

/// One connection's worth of `mirror`: subscribes to the remote at `sock` and on each change copies
/// remote process `rid` into `id` and pulls its new log records (`pull_logs`). Its final state once
/// it ended there (stopped or lost there: as its history has it); None once `id` is gone here. Err
/// when the connection drops or the pull fails; `contact` is set once the remote answered, and
/// `failed_pulls` counts the pulls that failed in a row.
async fn follow_remote(
    daemon: &Shared,
    id: &str,
    sock: &Path,
    remote: &builds::Remote,
    log: &Mutex<LogFile>,
    follow: &mut Follow<'_>,
) -> Result<Option<Value>> {
    let rid = follow.rid;
    let (rd, mut w) = UnixStream::connect(sock).await?.into_split();
    send(&mut w, &json!({"id": 1_i32, "method": "subscribe", "params": {}})).await?;
    let mut lines = BufReader::new(rd).lines();
    // Log records are pulled at most this often, not per line: the file is the source of truth.
    let mut tick = time::interval(Duration::from_millis(250));
    let (mut dirty, mut ended): (bool, Option<Value>) = (false, None);
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let text = line?.context("the remote closed the connection")?;
                follow.contact = true;
                let frame: Value = serde_json::from_str(&text).unwrap_or_default();
                match frame.at("event").as_str() {
                    Some("status") => {
                        let listed = frame.at("data").at("processes")
                            .as_array()
                            .and_then(|ps| ps.iter().find(|proc| proc["id"] == rid))
                            .cloned();
                        // Gone from its live processes: stopped there, or its daemon restarted; its
                        // history has the end.
                        let rp = if let Some(rp) = listed { rp } else {
                            let runs =
                                remote_call(sock, "history", &json!({}), Duration::from_secs(10))
                                    .await?;
                            let run = runs.at("result").at("runs")
                                .as_array()
                                .and_then(|rs| rs.iter().find(|x| x["id"] == rid))
                                .cloned();
                            run.unwrap_or_else(|| {
                                json!({"state": "crashed", "code": null, "signal": null})
                            })
                        };
                        if !copy_remote(daemon, id, &rp, &mut follow.output_at) {
                            return Ok(None);
                        }
                        daemon.changed();
                        if matches!(
                            rp.at("state").as_str(),
                            Some("exited" | "crashed" | "timed-out" | "stopped")
                        ) {
                            ended = Some(rp);
                        }
                        dirty = true;
                    }
                    Some("log") if frame.at("data").at("process") == rid => dirty = true,
                    _ if frame.get("error").is_some() => {
                        bail!("{}: {}", remote.name(), frame.at("error").at("message"))
                    }
                    _ => {}
                }
            }
            _ = tick.tick(), if dirty => {
                dirty = false;
                let pulled = pull_logs(daemon, id, sock, &remote.paths, log, follow).await;
                follow.failed_pulls =
                    if pulled.is_ok() { 0 } else { follow.failed_pulls.saturating_add(1) };
                match pulled {
                    // Ended there and its log won't come: it ends here with the records it has.
                    Err(err) if ended.is_some() && follow.failed_pulls >= 3 => {
                        emit_line(
                            daemon,
                            id,
                            log,
                            Level::Error,
                            format!(
                                "collie: couldn't read the rest of its log on {}: {err:#}",
                                remote.name()
                            ),
                        );
                        return Ok(ended);
                    }
                    Err(_) if ended.is_some() => {
                        sleep(Duration::from_secs(1)).await;
                        dirty = true;
                        continue;
                    }
                    Err(err) => return Err(err),
                    Ok(()) => {}
                }
                if let Some(end) = ended.take() {
                    return Ok(Some(end));
                }
                if !daemon.lock().procs.iter().any(|proc| proc.id == id) {
                    return Ok(None);
                }
            }
        }
    }
}

/// Copies the test results of remote process `rid` to its mirror `id`, its failures' cursors mapped
/// to this log by `offsets` (the remote's record offset, this log's).
async fn pull_results(
    daemon: &Shared,
    id: &str,
    rid: &str,
    sock: &Path,
    remote: &builds::Remote,
    offsets: &[(u64, u64)],
) {
    if let Ok(reply) =
        remote_call(sock, "tests", &json!({"process": rid}), Duration::from_secs(30)).await
        && reply.at("result").is_object()
    {
        let mut results: Value =
            serde_json::from_str(&map_paths(&reply.at("result").to_string(), &remote.paths, true))
                .unwrap_or_default();
        *results.at_mut("process") = id.into();
        for x in results.at_mut("tests").as_array_mut().into_iter().flatten() {
            *x.at_mut("process") = id.into();
            // A failure's cursor points into the remote's log: the same record's offset in this
            // one.
            let here = x
                .at("failure")
                .at("cursor")
                .as_str()
                .and_then(|cursor| logs::parse_cursor(cursor).ok())
                .and_then(|(_, off)| offsets.iter().find(|(there, _)| *there == off));
            if x.at("failure").is_object() {
                *x.at_mut("failure").at_mut("cursor") =
                    here.map(|(_, offset)| logs::cursor(id, *offset)).into();
            }
        }
        if let Err(x) = fs::write(daemon.logs.join(format!("{id}.tests.json")), results.to_string())
        {
            elog!("collie: couldn't write {id}'s test results: {x}");
        }
        if let Some(proc) = daemon
            .lock()
            .procs
            .iter_mut()
            .find(|proc| proc.id == id)
            .filter(|_| results.at("totals").is_object())
        {
            proc.tests = Some(results.at("totals").clone());
        }
    }
}

/// Syncs and starts process `id`, which `watch_remote` moved out of the queue, on the remote
/// (called `name()`): its id there; None once that failed and `id` is back in the queue here.
async fn start_moved(
    daemon: &Shared,
    id: &str,
    log: &Mutex<LogFile>,
    name: impl Fn() -> String,
) -> Option<String> {
    let say = |level, line: String| emit_line(daemon, id, log, level, line);
    let why = daemon.lock().slots.why_away();
    say(Level::Info, format!("collie: moved to {} ({why})", name()));
    match start_remote(daemon, id).await {
        Ok(rid) => Some(rid),
        Err(err) => {
            let back = {
                let mut st = daemon.lock();
                let State { procs, slots, .. } = &mut *st;
                // `forward` cleared: it waits here for good rather than failing the same way every
                // sample.
                let cleared = procs
                    .iter_mut()
                    .find(|proc| proc.id == id)
                    .map(|proc| (proc.remote, proc.forward) = (None, None));
                let back = cleared.map(|()| slots.put_back(id.to_owned())).is_some();
                drop(st);
                back
            };
            if back {
                say(
                    Level::Warn,
                    format!("collie: couldn't move to {}: {err:#}; waits for a slot here", name()),
                );
                daemon.changed();
            }
            None
        }
    }
}

/// Says in process `id`'s log which project files it left changed in its copy on `remote`, where it
/// just ended, or that this couldn't be checked.
async fn say_lost_files(
    daemon: &Shared,
    id: &str,
    sock: &Path,
    remote: &builds::Remote,
    log: &Mutex<LogFile>,
) {
    let read = || {
        daemon
            .lock()
            .procs
            .iter()
            .find(|proc| proc.id == id)
            .map(|proc| (proc.worktree.clone(), json!(proc.not_copied_back)))
    };
    let Some((root, _)) = read() else {
        return;
    };
    let dest = map_paths(&root.to_string_lossy(), &remote.paths, false);
    let told = leave_copy(daemon, sock, &root, Path::new(&dest), id).await;
    let Some((_, lost)) = read() else {
        return;
    };
    if let Some(line) = lost_files(&lost, remote.name()) {
        emit_line(daemon, id, log, Level::Warn, format!("collie: {line}"));
    }
    if !told {
        let line = format!("collie: couldn't check for changed files on {}", remote.name());
        emit_line(daemon, id, log, Level::Info, line);
    }
}

/// Mirrors process `id` from its twin on the remote (`rid`) until that ends, then ends `id` the
/// same way: with its test results, its problems found here in the mirrored log, a warning for the
/// project files it changed there, and its exit. With no `rid` (a queued process `watch_remote`
/// picked), it is synced and started there first, and put back in the queue here if that fails.
/// Reconnects after losing the remote, which runs on meanwhile; gives up once `id` is gone here.
pub(super) async fn mirror(daemon: Shared, id: String, rid: Option<String>, log: Mutex<LogFile>) {
    let say = |level, line: String| emit_line(&daemon, &id, &log, level, line);
    let name = || {
        builds::remote(&builds::config_path())
            .map_or_else(|| "remote".into(), |remote| remote.name().to_owned())
    };
    let remote_id = if let Some(known) = rid {
        known
    } else if let Some(started) = start_moved(&daemon, &id, &log, &name).await {
        started
    } else {
        return;
    };
    let Some(target) = daemon
        .lock()
        .procs
        .iter()
        .find(|proc| proc.id == id)
        .map(|proc| proc.spec.clone())
    else {
        return;
    };
    _ = daemon.lock().writing.insert(id.clone());
    let (mut lost, mut backoff) = (false, 1);
    let mut follow = Follow {
        rid: &remote_id,
        cursor: logs::cursor(&remote_id, 0),
        offsets: vec![],
        contact: false,
        failed_pulls: 0,
        output_at: None,
    };
    let end = loop {
        if !daemon.lock().procs.iter().any(|proc| proc.id == id) {
            break None;
        }
        follow.contact = false;
        let followed = match builds::remote(&builds::config_path()) {
            Some(remote) => {
                let sock = remote_sock(&daemon, &remote);
                let end = follow_remote(&daemon, &id, &sock, &remote, &log, &mut follow).await;
                end.map(|ended| ended.map(|last| (last, sock, remote)))
            }
            None => Err(anyhow::anyhow!("no [remote] in collie's config")),
        };
        if follow.contact {
            (lost, backoff) = (false, 1);
        }
        match followed {
            Ok(end) => break end,
            // It answers but its log can't be read: following it can't work; it ends here as lost.
            Err(err) if follow.failed_pulls >= 5 => {
                say(Level::Error, format!("collie: gave up following it on {}: {err:#}", name()));
                let holder = daemon
                    .lock()
                    .procs
                    .iter()
                    .find(|proc| proc.id == id)
                    .map(|proc| proc.holder.clone());
                if let (Some(remote), Some(owner)) =
                    (builds::remote(&builds::config_path()), holder)
                {
                    _ = remote_stop(&daemon, &remote, &target, &owner, &remote_id).await;
                }
                _ = daemon.lock().writing.remove(&id);
                finish(&daemon, &id, None);
                return;
            }
            Err(_) if !lost => {
                say(Level::Warn, format!("collie: lost contact with {}, retrying", name()));
                lost = true;
            }
            Err(_) => {}
        }
        sleep(Duration::from_secs(backoff)).await;
        backoff = backoff.saturating_mul(2).min(30);
    };
    _ = daemon.lock().writing.remove(&id);
    // Stopped here: `stop_where` recorded it and stopped it there.
    let Some((finished, sock, remote)) = end else {
        return;
    };
    if matches!(target.kind.as_str(), "test" | "exec" | "task") {
        pull_results(&daemon, &id, &remote_id, &sock, &remote, &follow.offsets).await;
    }
    let (failed, ending) = remote_end(&finished);
    // Only where its twin saved them: where `lifecycle` saves none (stopped first, a build-only
    // run with no build step), neither does this one.
    if !finished.at("problems").is_null() {
        // As `lifecycle`: the build's records only for a target with a build step (cargo, Xcode),
        // and for a failed build or prepare.
        let builds = failed || !matches!(target.ecosystem.as_str(), "node" | "task");
        save_problems(&daemon, &id, &target, builds, failed).await;
    }
    if matches!(target.kind.as_str(), "test" | "exec" | "task") {
        say_lost_files(&daemon, &id, &sock, &remote, &log).await;
    }
    if let Some(proc) = daemon.lock().procs.iter_mut().find(|proc| proc.id == id) {
        proc.ending = ending;
    }
    finish(
        &daemon,
        &id,
        exit_status(finished.at("code").as_i64(), finished.at("signal").as_i64()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use std::sync::Arc;
    use tokio::sync::Notify;
    use tokio::sync::broadcast;

    #[test]
    fn a_remote_exit_becomes_an_exit_status() {
        let status = exit_status(Some(3), None).unwrap();
        assert_eq!((status.code(), status.success()), (Some(3_i32), false));
        assert!(exit_status(Some(0), None).unwrap().success());
        assert_eq!(exit_status(None, Some(9)).unwrap().signal(), Some(9_i32));
        assert!(exit_status(None, None).is_none(), "it never ran");
    }

    #[test]
    fn a_remote_end_keeps_only_a_timeout_or_a_stop_and_fails_an_unbuilt_exit() {
        let end = |stage: &str, state: &str, code: i64| {
            remote_end(&json!({"stage": stage, "state": state, "code": code, "signal": null}))
        };
        assert_eq!(end("launched", "timed-out", 0), (false, Some(St::TimedOut)));
        assert_eq!(end("built", "stopped", 0), (false, Some(St::Stopped)));
        assert_eq!(end("launched", "exited", 0), (false, None));
        assert_eq!(end("built", "crashed", 1), (false, None), "it failed after its build");
        assert_eq!(end("unbuilt", "crashed", 1), (true, None), "its build failed");
        assert_eq!(end("unbuilt", "exited", 0), (false, None));
        assert_eq!(remote_end(&json!({"stage": "unbuilt", "signal": 9_i32})), (true, None));
        assert_eq!(
            remote_end(
                &json!({"stage": "unbuilt", "state": "stopped", "code": null, "signal": 15_i32})
            ),
            (false, Some(St::Stopped)),
            "stopped there while it built: not a failed build"
        );
        assert_eq!(
            remote_end(
                &json!({"stage": "unbuilt", "state": "crashed", "code": null, "signal": 9_i32})
            ),
            (true, None),
            "its build killed by a signal there, as one killed here"
        );
    }

    #[test]
    fn a_mirror_takes_the_remote_stage_only_forward() {
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let mut proc = my_app("m", vec![], &Lease::default(), false);
        proc.stage = Stage::Unbuilt;
        daemon.lock().procs.push(proc);
        let copy = |stage: Value| {
            assert!(copy_remote(
                &daemon,
                "m",
                &json!({"state": "running", "stage": stage}),
                &mut None
            ));
            daemon.lock().procs[0].stage
        };
        assert_eq!(copy(json!("built")), Stage::Built, "ahead: taken");
        assert_eq!(copy(json!("unbuilt")), Stage::Built, "behind: ignored");
        assert_eq!(copy(Value::Null), Stage::Built, "unreadable: kept");
        assert_eq!(copy(json!("launched")), Stage::Launched);
        assert!(
            !copy_remote(&daemon, "gone", &json!({}), &mut None),
            "false once it is gone here"
        );
    }

    #[test]
    fn a_mirror_stamps_its_twins_output_in_this_clock() {
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        daemon.lock().procs.push(my_app("m", vec![], &Lease::default(), false));
        let mut seen = None;
        let mut copy = |at: Value| {
            assert!(copy_remote(
                &daemon,
                "m",
                &json!({"state": "running", "output_at": at}),
                &mut seen
            ));
            daemon.lock().procs[0].output_at
        };
        let t0 = now_ms();
        let first = copy(json!(1_i32));
        assert!(first.is_some_and(|at| at >= t0), "a remote 50 years behind: {first:?}");
        daemon.lock().procs[0].output_at = Some(0);
        assert_eq!(copy(json!(1_i32)), Some(0), "unchanged there: not stamped again");
        assert_eq!(copy(Value::Null), Some(0), "none there: kept");
        assert!(copy(json!(2_i32)).is_some_and(|at| at >= t0), "moved on there: stamped");
    }
}
