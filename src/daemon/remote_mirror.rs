use super::exec::finish;
use super::methods::send;
use super::output::{emit, emit_line};
use super::problems::save_problems;
use super::remote::{map_paths, remote_call, remote_sock, remote_stop, start_remote};
use super::{At as _, D, St, Stage, State, now_ms};
use crate::builds;
use crate::eco::Level;
use crate::logs::{self, LogFile, Record};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::time::sleep;

/// The exit a remote process ended with, from its `code` or `signal`; None when it has neither (it
/// never ran).
fn exit_status(code: Option<i64>, signal: Option<i64>) -> Option<ExitStatus> {
    match (code, signal) {
        (Some(c), _) => {
            Some(ExitStatus::from_raw(i32::try_from(c & 0xff).unwrap_or_default() << 8))
        }
        (None, Some(s)) => Some(ExitStatus::from_raw(i32::try_from(s & 0x7f).unwrap_or_default())),
        (None, None) => None,
    }
}

/// How a remote process's `end` ends its mirror: whether its build failed (as `lifecycle` reads
/// its own: the build's records only, for targets with a build step; not when stopped there), and
/// its `ending`.
fn remote_end(end: &Value) -> (bool, Option<St>) {
    let ending = serde_json::from_value(end["state"].clone())
        .ok()
        .filter(|s| matches!(s, St::TimedOut | St::Stopped));
    let failed = ending.is_none()
        && end["stage"] == "unbuilt"
        && (end["code"].as_i64().is_some_and(|c| c != 0) || end["signal"].is_i64());
    (failed, ending)
}

/// Copies remote process `rp` (as the remote's `status` shows it) into proxy `id`: what it shows
/// while it runs, its output stamped here once its `output_at` moves on from `seen`, the one last
/// copied. Its end (state, code, signal) waits for `finish`, which comes after its test results are
/// written. False once `id` is gone here.
fn copy_remote(d: &D, id: &str, rp: &Value, seen: &mut Option<u64>) -> bool {
    let mut st = d.lock();
    let Some(p) = st.procs.iter_mut().find(|p| p.id == id) else {
        return false;
    };
    // In this clock: `quiet` measures it against this one, which the remote's needn't match.
    if let Some(at) = rp["output_at"].as_u64()
        && Some(at) != *seen
    {
        (*seen, p.output_at) = (Some(at), Some(now_ms()));
    }
    if let Ok(s) = serde_json::from_value::<St>(rp["state"].clone())
        && !matches!(s, St::Exited | St::Crashed | St::TimedOut | St::Stopped)
    {
        p.state = s;
    }
    if let Ok(s) = serde_json::from_value::<Stage>(rp["stage"].clone()) {
        p.stage = p.stage.max(s);
    }
    (p.awaits_slot, p.blocked) = (rp["awaits_slot"] == true, rp["blocked"] == true);
    p.tests = Some(rp["tests"].clone()).filter(|t| !t.is_null()).or_else(|| p.tests.take());
    p.progress = Some(rp["progress"].clone()).filter(|v| !v.is_null());
    p.usage = serde_json::from_value(rp["usage"].clone()).ok();
    p.simulator = serde_json::from_value(rp["simulator"].clone()).ok();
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
    d: &D,
    id: &str,
    sock: &Path,
    paths: &std::collections::BTreeMap<String, String>,
    log: &Mutex<LogFile>,
    follow: &mut Follow<'_>,
) -> Result<()> {
    let Follow { cursor, offsets, .. } = follow;
    let v = remote_call(sock, "logs", &json!({"since": cursor}), Duration::from_secs(30)).await?;
    let mut at = logs::parse_cursor(cursor)?.1;
    for r in v.at("result").at("records").as_array().into_iter().flatten() {
        let Ok(mut rec) = serde_json::from_value::<Record>(r.clone()) else {
            continue;
        };
        // Its length in the remote's file, which `LogFile::append` writes as this same
        // serialisation.
        let len = serde_json::to_vec(&rec)
            .map_or(0, |b| u64::try_from(b.len()).unwrap_or(u64::MAX).saturating_add(1));
        rec.line = map_paths(&rec.line, paths, true);
        offsets.push((at, log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len));
        emit(d, id, log, rec);
        at = at.saturating_add(len);
    }
    if let Some(c) = v.at("result").at("cursor").as_str() {
        *cursor = c.into();
    }
    Ok(())
}

/// One connection's worth of `mirror`: subscribes to the remote at `sock` and on each change copies
/// remote process `rid` into `id` and pulls its new log records (`pull_logs`). Its final state once
/// it ended there (stopped or lost there: as its history has it); None once `id` is gone here. Err
/// when the connection drops or the pull fails; `contact` is set once the remote answered, and
/// `failed_pulls` counts the pulls that failed in a row.
async fn follow_remote(
    d: &D,
    id: &str,
    sock: &Path,
    r: &builds::Remote,
    log: &Mutex<LogFile>,
    follow: &mut Follow<'_>,
) -> Result<Option<Value>> {
    let rid = follow.rid;
    let (rd, mut w) = UnixStream::connect(sock).await?.into_split();
    send(&mut w, &json!({"id": 1_i32, "method": "subscribe", "params": {}})).await?;
    let mut lines = BufReader::new(rd).lines();
    // Log records are pulled at most this often, not per line: the file is the source of truth.
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let (mut dirty, mut ended): (bool, Option<Value>) = (false, None);
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let line = line?.context("the remote closed the connection")?;
                follow.contact = true;
                let f: Value = serde_json::from_str(&line).unwrap_or_default();
                match f.at("event").as_str() {
                    Some("status") => {
                        let rp = f.at("data").at("processes")
                            .as_array()
                            .and_then(|ps| ps.iter().find(|p| p["id"] == rid))
                            .cloned();
                        // Gone from its live processes: stopped there, or its daemon restarted; its
                        // history has the end.
                        let rp = if let Some(rp) = rp { rp } else {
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
                        if !copy_remote(d, id, &rp, &mut follow.output_at) {
                            return Ok(None);
                        }
                        d.changed();
                        if matches!(
                            rp.at("state").as_str(),
                            Some("exited" | "crashed" | "timed-out" | "stopped")
                        ) {
                            ended = Some(rp);
                        }
                        dirty = true;
                    }
                    Some("log") if f.at("data").at("process") == rid => dirty = true,
                    _ if f.get("error").is_some() => {
                        bail!("{}: {}", r.name(), f.at("error").at("message"))
                    }
                    _ => {}
                }
            }
            _ = tick.tick(), if dirty => {
                dirty = false;
                let pulled = pull_logs(d, id, sock, &r.paths, log, follow).await;
                follow.failed_pulls =
                    if pulled.is_ok() { 0 } else { follow.failed_pulls.saturating_add(1) };
                match pulled {
                    // Ended there and its log won't come: it ends here with the records it has.
                    Err(e) if ended.is_some() && follow.failed_pulls >= 3 => {
                        emit_line(
                            d,
                            id,
                            log,
                            Level::Error,
                            format!(
                                "collie: couldn't read the rest of its log on {}: {e:#}",
                                r.name()
                            ),
                        );
                        return Ok(ended);
                    }
                    Err(_) if ended.is_some() => {
                        sleep(Duration::from_secs(1)).await;
                        dirty = true;
                        continue;
                    }
                    Err(e) => return Err(e),
                    Ok(()) => {}
                }
                if let Some(end) = ended.take() {
                    return Ok(Some(end));
                }
                if !d.lock().procs.iter().any(|p| p.id == id) {
                    return Ok(None);
                }
            }
        }
    }
}

/// Copies the test results of remote process `rid` to its mirror `id`, its failures' cursors mapped
/// to this log by `offsets` (the remote's record offset, this log's).
async fn pull_results(
    d: &D,
    id: &str,
    rid: &str,
    sock: &Path,
    r: &builds::Remote,
    offsets: &[(u64, u64)],
) {
    if let Ok(v) =
        remote_call(sock, "tests", &json!({"process": rid}), Duration::from_secs(30)).await
        && v.at("result").is_object()
    {
        let mut v: Value =
            serde_json::from_str(&map_paths(&v.at("result").to_string(), &r.paths, true))
                .unwrap_or_default();
        *v.at_mut("process") = id.into();
        for x in v.at_mut("tests").as_array_mut().into_iter().flatten() {
            *x.at_mut("process") = id.into();
            // A failure's cursor points into the remote's log: the same record's offset in this
            // one.
            let here = x
                .at("failure")
                .at("cursor")
                .as_str()
                .and_then(|c| logs::parse_cursor(c).ok())
                .and_then(|(_, off)| offsets.iter().find(|(there, _)| *there == off));
            if x.at("failure").is_object() {
                *x.at_mut("failure").at_mut("cursor") =
                    here.map(|(_, h)| logs::cursor(id, *h)).into();
            }
        }
        if let Err(x) = std::fs::write(d.logs.join(format!("{id}.tests.json")), v.to_string()) {
            elog!("collie: couldn't write {id}'s test results: {x}");
        }
        if let Some(p) = d
            .lock()
            .procs
            .iter_mut()
            .find(|p| p.id == id)
            .filter(|_| v.at("totals").is_object())
        {
            p.tests = Some(v.at("totals").clone());
        }
    }
}

/// Syncs and starts process `id`, which `watch_remote` moved out of the queue, on the remote
/// (called `name()`): its id there; None once that failed and `id` is back in the queue here.
async fn start_moved(
    d: &D,
    id: &str,
    log: &Mutex<LogFile>,
    name: impl Fn() -> String,
) -> Option<String> {
    let say = |level, line: String| emit_line(d, id, log, level, line);
    say(Level::Info, format!("collie: moved to {} (local build slots full)", name()));
    match start_remote(d, id).await {
        Ok(rid) => Some(rid),
        Err(e) => {
            let back = {
                let mut st = d.lock();
                let State { procs, slots, .. } = &mut *st;
                // `forward` cleared: it waits here for good rather than failing the same way every
                // sample.
                let p = procs
                    .iter_mut()
                    .find(|p| p.id == id)
                    .map(|p| (p.remote, p.forward) = (None, None));
                let back = p.map(|()| slots.put_back(id.to_owned())).is_some();
                drop(st);
                back
            };
            if back {
                say(
                    Level::Warn,
                    format!("collie: couldn't move to {}: {e:#}; waits for a slot here", name()),
                );
                d.changed();
            }
            None
        }
    }
}

/// Mirrors process `id` from its twin on the remote (`rid`) until that ends, then ends `id` the
/// same way: with its test results, its problems found here in the mirrored log, and its exit. With
/// no `rid` (a queued process `watch_remote` picked), it is synced and started there first, and put
/// back in the queue here if that fails. Reconnects after losing the remote, which runs on
/// meanwhile; gives up once `id` is gone here.
pub(super) async fn mirror(d: D, id: String, rid: Option<String>, log: Mutex<LogFile>) {
    let say = |level, line: String| emit_line(&d, &id, &log, level, line);
    let name = || {
        builds::remote(&builds::config_path())
            .map_or_else(|| "remote".into(), |r| r.name().to_owned())
    };
    let rid = if let Some(rid) = rid {
        rid
    } else if let Some(started) = start_moved(&d, &id, &log, &name).await {
        started
    } else {
        return;
    };
    let Some(t) = d.lock().procs.iter().find(|p| p.id == id).map(|p| p.t.clone()) else {
        return;
    };
    _ = d.lock().writing.insert(id.clone());
    let (mut lost, mut backoff) = (false, 1);
    let mut follow = Follow {
        rid: &rid,
        cursor: logs::cursor(&rid, 0),
        offsets: vec![],
        contact: false,
        failed_pulls: 0,
        output_at: None,
    };
    let end = loop {
        if !d.lock().procs.iter().any(|p| p.id == id) {
            break None;
        }
        follow.contact = false;
        let followed = match builds::remote(&builds::config_path()) {
            Some(r) => {
                let sock = remote_sock(&d, &r);
                let end = follow_remote(&d, &id, &sock, &r, &log, &mut follow).await;
                end.map(|end| end.map(|e| (e, sock, r)))
            }
            None => Err(anyhow::anyhow!("no [remote] in collie's config")),
        };
        if follow.contact {
            (lost, backoff) = (false, 1);
        }
        match followed {
            Ok(end) => break end,
            // It answers but its log can't be read: following it can't work; it ends here as lost.
            Err(e) if follow.failed_pulls >= 5 => {
                say(Level::Error, format!("collie: gave up following it on {}: {e:#}", name()));
                let holder = d.lock().procs.iter().find(|p| p.id == id).map(|p| p.holder.clone());
                if let (Some(r), Some(holder)) = (builds::remote(&builds::config_path()), holder) {
                    remote_stop(&d, &r, &t, &holder, &rid).await;
                }
                _ = d.lock().writing.remove(&id);
                finish(&d, &id, None);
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
    _ = d.lock().writing.remove(&id);
    // Stopped here: `stop_where` recorded it and stopped it there.
    let Some((end, sock, r)) = end else { return };
    if matches!(t.kind.as_str(), "test" | "exec" | "task") {
        pull_results(&d, &id, &rid, &sock, &r, &follow.offsets).await;
    }
    let (failed, ending) = remote_end(&end);
    // Only where its twin saved them: where `lifecycle` saves none (stopped first, a build-only
    // run with no build step), neither does this one.
    if !end.at("problems").is_null() {
        // As `lifecycle`: the build's records only for a target with a build step (cargo, Xcode),
        // and for a failed build or prepare.
        let builds = failed || !matches!(t.ecosystem.as_str(), "node" | "task");
        save_problems(&d, &id, &t, builds, failed).await;
    }
    if let Some(p) = d.lock().procs.iter_mut().find(|p| p.id == id) {
        p.ending = ending;
    }
    finish(&d, &id, exit_status(end.at("code").as_i64(), end.at("signal").as_i64()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use std::sync::Arc;
    use tokio::sync::broadcast;

    #[test]
    fn a_remote_exit_becomes_an_exit_status() {
        let s = exit_status(Some(3), None).unwrap();
        assert_eq!((s.code(), s.success()), (Some(3_i32), false));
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
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let mut p = my_app("m", vec![], &Lease::default(), false);
        p.stage = Stage::Unbuilt;
        d.lock().procs.push(p);
        let copy = |stage: Value| {
            assert!(copy_remote(&d, "m", &json!({"state": "running", "stage": stage}), &mut None));
            d.lock().procs[0].stage
        };
        assert_eq!(copy(json!("built")), Stage::Built, "ahead: taken");
        assert_eq!(copy(json!("unbuilt")), Stage::Built, "behind: ignored");
        assert_eq!(copy(Value::Null), Stage::Built, "unreadable: kept");
        assert_eq!(copy(json!("launched")), Stage::Launched);
        assert!(!copy_remote(&d, "gone", &json!({}), &mut None), "false once it is gone here");
    }

    #[test]
    fn a_mirror_stamps_its_twins_output_in_this_clock() {
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        d.lock().procs.push(my_app("m", vec![], &Lease::default(), false));
        let mut seen = None;
        let mut copy = |at: Value| {
            assert!(copy_remote(&d, "m", &json!({"state": "running", "output_at": at}), &mut seen));
            d.lock().procs[0].output_at
        };
        let t0 = now_ms();
        let first = copy(json!(1_i32));
        assert!(first.is_some_and(|t| t >= t0), "a remote 50 years behind: {first:?}");
        d.lock().procs[0].output_at = Some(0);
        assert_eq!(copy(json!(1_i32)), Some(0), "unchanged there: not stamped again");
        assert_eq!(copy(Value::Null), Some(0), "none there: kept");
        assert!(copy(json!(2_i32)).is_some_and(|t| t >= t0), "moved on there: stamped");
    }
}
