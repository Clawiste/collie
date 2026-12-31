use super::methods::tell;
use super::update::{closed, moving};
use super::{At as _, Proc, Shared, coded, newest, now_ms, toplevel};
use crate::logs::{self, Filter, Record};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::thread;
use std::time::{Duration, SystemTime};
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::broadcast;
use tokio::task;

const TAIL: usize = 200;
/// Run logs older than this go, then the oldest while they take more than `LOG_BYTES`; see `prune`.
const LOG_AGE: Duration = Duration::from_hours(168);
const LOG_BYTES: u64 = 500 * 1024 * 1024;
/// How often a finished run may trigger `prune`.
const PRUNE_EVERY_MS: u64 = 60 * 60 * 1000;

/// Guards `history.jsonl`: `finish` appends while `prune` rewrites it.
pub(super) static HISTORY: Mutex<()> = Mutex::new(());

/// Ended runs, oldest first, from `history.jsonl` in the state dir: one `Proc` (as `status` shows
/// it) per line.
pub(super) fn read_history(dir: &Path) -> Vec<Value> {
    let text = fs::read_to_string(dir.join("history.jsonl")).unwrap_or_default();
    // A line cut short by a crash mid-append is skipped.
    text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
}

/// Deletes run logs older than `LOG_AGE`, then the oldest while the rest exceed `LOG_BYTES`,
/// sparing `keep` (live runs) and each target's newest run in a dir that still exists, with their
/// test results; also result bundles of runs no longer live. Then drops the history lines whose log
/// is gone.
fn prune(dir: &Path, logs: &Path, keep: &HashSet<String>) {
    let _g = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
    let runs = read_history(dir);
    let mut newest: HashMap<(&str, &str), (u64, &str)> = HashMap::new();
    let mut exists: HashMap<&str, bool> = HashMap::new();
    for run in &runs {
        let key = (
            run["target"].as_str().unwrap_or_default(),
            run["dir"].as_str().unwrap_or_default(),
        );
        if !*exists.entry(key.1).or_insert_with(|| Path::new(key.1).is_dir()) {
            continue;
        }
        let since = run["since"].as_u64().unwrap_or_default();
        if newest.get(&key).is_none_or(|(newest_since, _)| since >= *newest_since) {
            _ = newest.insert(key, (since, run["id"].as_str().unwrap_or_default()));
        }
    }
    let spared: HashSet<&str> = keep
        .iter()
        .map(String::as_str)
        .chain(newest.values().map(|(_, id)| *id))
        .collect();
    let mut files: Vec<(SystemTime, u64, PathBuf)> = fs::read_dir(logs)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .filter(|(_, _, path)| path.extension().is_some_and(|x| x == "log"))
        .collect();
    files.sort_by_key(|(modified, ..)| *modified);
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    for (modified, len, path) in &files {
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        if spared.contains(id.as_ref()) {
            continue;
        }
        let old = SystemTime::now().duration_since(*modified).is_ok_and(|age| age > LOG_AGE);
        if (old || total > LOG_BYTES) && fs::remove_file(path).is_ok() {
            total = total.saturating_sub(*len);
        }
    }
    // A run's test results and problems go with its log; a result bundle outlives its run only when
    // the daemon died mid-run. ponytail: so a target's problems from runs older than LOG_AGE
    // disappear with them.
    for entry in fs::read_dir(logs).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let stale = match (
            name.strip_suffix(".tests.json").or_else(|| name.strip_suffix(".problems.json")),
            name.strip_suffix(".xcresult"),
        ) {
            (Some(id), _) => !logs.join(format!("{id}.log")).exists(),
            (_, Some(id)) => !keep.contains(id),
            _ => false,
        };
        if stale {
            drop(fs::remove_dir_all(entry.path()).or_else(|_| fs::remove_file(entry.path())));
        }
    }
    let kept: Vec<String> = runs
        .iter()
        .filter(|run| logs.join(format!("{}.log", run["id"].as_str().unwrap_or_default())).exists())
        .map(Value::to_string)
        .collect();
    if kept.len() != runs.len() {
        let tmp = dir.join("history.jsonl.tmp");
        let body: String = kept.iter().flat_map(|line| [line.as_str(), "\n"]).collect();
        if fs::write(&tmp, body).is_ok() {
            drop(fs::rename(&tmp, dir.join("history.jsonl")));
        }
    }
}

/// Runs `prune` on a thread, sparing the live runs, unless it ran in the last `PRUNE_EVERY_MS`.
pub(super) fn prune_soon(daemon: &Shared) {
    let keep: HashSet<String> = {
        let mut st = daemon.lock();
        let now = now_ms();
        if now.saturating_sub(st.pruned_at) < PRUNE_EVERY_MS {
            return;
        }
        st.pruned_at = now;
        st.procs
            .iter()
            .filter(|proc| !proc.ended())
            .map(|proc| proc.id.clone())
            .collect()
    };
    let (dir, logs) = (daemon.dir.clone(), daemon.logs.clone());
    drop(thread::spawn(move || prune(&dir, &logs, &keep)));
}

/// Appends the ended `proc` to `history.jsonl`.
pub(super) fn record(dir: &Path, proc: &Proc) {
    let _g = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
    let line = format!("{}\n", json!(proc));
    let appended = File::options()
        .create(true)
        .append(true)
        .open(dir.join("history.jsonl"))
        .and_then(|mut file| io::Write::write_all(&mut file, line.as_bytes()));
    if let Err(err) = appended {
        elog!("collie: couldn't record {} in history.jsonl: {err}", proc.id);
    }
}

/// Process `id`'s log records, each with its cursor.
pub(super) fn records(log: &Path, id: &str) -> Vec<(String, Record)> {
    let bytes = fs::read(log).unwrap_or_default();
    let (mut recs, mut off) = (vec![], 0);
    for line in bytes.split(|&byte| byte == b'\n') {
        if let Ok(record) = serde_json::from_slice::<Record>(line) {
            recs.push((logs::cursor(id, off), record));
        }
        off = off
            .saturating_add(u64::try_from(line.len()).unwrap_or(u64::MAX))
            .saturating_add(1);
    }
    recs
}

fn filter_of(params: &Value) -> Result<Filter> {
    let grep = params["grep"].as_str().map(|re| {
        regex::Regex::new(re)
            .map_err(|err| coded("bad_request", format!("bad --grep pattern: {err}")))
    });
    Ok(Filter {
        level: serde_json::from_value(params["level"].clone())?,
        source: serde_json::from_value(params["source"].clone())?,
        grep: grep.transpose()?,
        after: params["after"].as_u64(),
    })
}

/// How many records a tail of `logs` `params` keeps: `tail`, else `TAIL`.
fn tail_of(params: &Value) -> usize {
    params["tail"]
        .as_u64()
        .map_or(TAIL, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

/// The ended run `target` names, by its id or else as the newest of that name in worktree `here`
/// (outside git, under `cwd`), while its log is kept.
fn last_run(daemon: &Shared, target: &str, here: Option<&Path>, cwd: &Path) -> Option<Value> {
    let runs = {
        let _g = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
        read_history(&daemon.dir)
    };
    let named =
        |run: &Value| run["id"] == target || run["target"] == target && of_worktree(run, here, cwd);
    runs.into_iter()
        .rev()
        .find(|run| named(run) && run["id"].as_str().is_some_and(|id| daemon.log_path(id).exists()))
}

pub(super) fn read_logs(
    daemon: &Shared,
    params: &Value,
    cwd: &Path,
    worktree: Option<&Path>,
    holder: &str,
) -> Result<Value> {
    let filter = filter_of(params)?;
    let all = params["all"] == true;
    if all && (params["since"].is_string() || params["mark"] == true) {
        bail!(coded("bad_request", "`all` reads a whole run: drop `since` and `mark`"));
    }
    if let Some(cursor) = params["since"].as_str() {
        let (id, off) = logs::parse_cursor(cursor)?;
        let (mut recs, end) = logs::read(&daemon.log_path(&id), off)?;
        recs.retain(|record| filter.keep(record));
        let mut reply = json!({"records": recs, "cursor": logs::cursor(&id, end)});
        if let Some(latest) = newer_run(daemon, &id) {
            *reply.at_mut("stale") = json!({"process": id, "latest": latest});
        }
        return Ok(reply);
    }
    let mut ended = None;
    let id = match params["process"].as_str() {
        Some(id) if !logs::names_log(id) => {
            bail!(coded("bad_request", format!("bad process id {id:?}")))
        }
        Some(id) if !daemon.log_path(id).exists() => {
            bail!(coded("not_found", format!("no log for {id}; it may have been pruned")))
        }
        Some(id) => id.to_owned(),
        None => match newest(daemon, cwd, worktree, params["target"].as_str(), holder) {
            Ok(id) => id,
            Err(err) => {
                let run = params["target"]
                    .as_str()
                    .and_then(|name| last_run(daemon, name, worktree, cwd));
                let Some(last) = run else {
                    return Err(err);
                };
                let id = last.at("id").as_str().unwrap_or_default().to_owned();
                ended = Some(
                    json!({"id": id, "state": last.at("state"), "ended_at": last.at("ended_at")}),
                );
                id
            }
        },
    };
    let path = daemon.log_path(&id);
    if params["mark"] == true {
        return Ok(json!({"cursor": logs::cursor(&id, logs::read(&path, 0)?.1)}));
    }
    let whole_run = all || params["after"].is_u64() && params["tail"].is_null();
    let (recs, end) = if whole_run {
        logs::read(&path, 0).map(|(mut recs, end)| {
            recs.retain(|record| filter.keep(record));
            (recs, end)
        })?
    } else {
        logs::tail(&path, tail_of(params), &filter)?
    };
    let mut reply = json!({"records": recs, "cursor": logs::cursor(&id, end)});
    if let Some(run) = ended {
        *reply.at_mut("ended_run") = run;
    }
    Ok(reply)
}

/// The newest process of the target that ran process `id` (`select`'s rule, without narrowing by
/// cwd), when it is another: a cursor taken before a restart still reads the old run. `id` is
/// looked up live, then in the history, where a restart (`stop_where`) moves it.
fn newer_run(daemon: &Shared, id: &str) -> Option<String> {
    let live = daemon
        .lock()
        .procs
        .iter()
        .find(|proc| proc.id == id)
        .map(|proc| (proc.spec.name.clone(), proc.spec.dir.clone()));
    // Read without the state lock held: the history file can be large.
    let (name, dir) = if let Some(found) = live {
        found
    } else {
        let runs = {
            let _g = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
            read_history(&daemon.dir)
        };
        let run = runs.into_iter().find(|run| run.at("id") == id)?;
        (run.at("target").as_str()?.to_owned(), PathBuf::from(run.at("dir").as_str()?))
    };
    let st = daemon.lock();
    let latest = st
        .procs
        .iter()
        .rfind(|proc| proc.spec.name == name && proc.spec.dir == dir)?
        .id
        .clone();
    drop(st);
    (latest != id).then_some(latest)
}

pub(super) async fn follow(
    daemon: &Shared,
    params: &Value,
    cwd: &Path,
    holder: &str,
    w: &mut OwnedWriteHalf,
) -> Result<Value> {
    let mut rx = daemon.tx.subscribe();
    let mut cut = pin!(closed(daemon));
    let filter = filter_of(params)?;
    let here = if params["target"].is_string() {
        let dir = cwd.to_path_buf();
        task::spawn_blocking(move || toplevel(&dir)).await?
    } else {
        None
    };
    // ponytail: stays on the cursor's process, with no `stale` warning when it has been restarted;
    // warn as `read_logs` does (`newer_run`) if agents follow stale cursors.
    let from = params["resume"].as_str().or_else(|| params["since"].as_str());
    let (mut id, mut off) = if let Some(cursor) = from {
        logs::parse_cursor(cursor)?
    } else {
        let id = newest(daemon, cwd, here.as_deref(), params["target"].as_str(), holder).map_err(
            |err| {
                let run = params["target"]
                    .as_str()
                    .and_then(|name| last_run(daemon, name, here.as_deref(), cwd));
                match run.as_ref().and_then(|last| last["id"].as_str()) {
                    Some(last) => coded(
                        "not_found",
                        format!(
                            "{err:#}; its last run {last} ended: `collie logs {last}` reads it"
                        ),
                    ),
                    None => err,
                }
            },
        )?;
        let page = logs::page(&daemon.log_path(&id), 0, usize::MAX)?;
        let mut kept = page.records.iter().rev().filter(|(record, _)| filter.keep(record));
        let start = kept.nth(tail_of(params)).map_or(0, |(_, after)| *after);
        (id, start)
    };
    loop {
        let path = daemon.log_path(&id);
        if fs::metadata(&path)?.len() >= off {
            let page = logs::page(&path, off, usize::MAX)?;
            for (record, after) in page.records.iter().filter(|(record, _)| filter.keep(record)) {
                tell(daemon, w, &json!({"event": "log", "data": record}), None).await?;
                if daemon.lock().swap.closed() {
                    return Err(moving(json!({"resume": logs::cursor(&id, *after)})));
                }
            }
            off = page.end;
        }
        // Moves on to the newest process once the old one's output is drained and read to the end.
        if params["since"].is_null()
            && !daemon.lock().writing.contains(&id)
            && let Some(n) = newest(daemon, cwd, here.as_deref(), params["target"].as_str(), holder)
                .ok()
                .filter(|n| *n != id)
        {
            (id, off) = (n, 0);
            continue;
        }
        // Any broadcast (or lag) is just a wake-up; the file is the source of truth.
        let woken = tokio::select! {
            woken = rx.recv() => woken,
            () = &mut cut => {
                return Err(moving(json!({"resume": logs::cursor(&id, off)})));
            }
        };
        if woken == Err(broadcast::error::RecvError::Closed) {
            bail!("daemon shutting down");
        }
    }
}

/// Whether `run` is in worktree `here`, or (when either has none) under `cwd`.
pub(super) fn of_worktree(run: &Value, here: Option<&Path>, cwd: &Path) -> bool {
    match (run["worktree"].as_str(), here) {
        (Some(w), Some(wanted)) => Path::new(w) == wanted,
        _ => run["dir"].as_str().is_some_and(|dir| !dir.is_empty() && cwd.starts_with(dir)),
    }
}

/// `history`: the runs, newest first; with `target` its only, with `here` this worktree's, at most
/// `limit`.
pub(super) fn history(
    daemon: &Shared,
    params: &Value,
    target: Option<&str>,
    cwd: &Path,
    here: Option<&Path>,
) -> Value {
    let mut runs = {
        let _g = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
        read_history(&daemon.dir)
    };
    if let Some(name) = target {
        runs.retain(|run| run["target"] == name);
    }
    if params["here"] == true {
        runs.retain(|run| of_worktree(run, here, cwd));
    }
    runs.reverse();
    if let Some(n) = params["limit"].as_u64() {
        runs.truncate(usize::try_from(n).unwrap_or(usize::MAX));
    }
    json!({"runs": runs})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon};
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[test]
    fn the_log_of_a_run_whose_id_starts_with_a_dot_is_read_and_one_elsewhere_refused() {
        let daemon = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let read =
            |id: &str| read_logs(&daemon, &json!({"process": id}), Path::new("/w"), None, "t:p1");
        fs::write(daemon.log_path("._build.sh-1"), "").unwrap();
        assert_eq!(read("._build.sh-1").unwrap()["cursor"], "._build.sh-1@0");
        for id in ["../x", ""] {
            let err = read(id).unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "bad_request", "{id:?}");
        }
    }

    #[test]
    fn prune_drops_old_logs_but_spares_live_and_newest_runs() {
        let (dir, logs, w) = (scratch(), scratch(), scratch());
        let run = |id: &str, target: &str, since: u64, at: &Path| {
            json!({"id": id, "target": target, "dir": at, "since": since}).to_string()
        };
        let gone = w.join("gone");
        let history = [
            run("a-1", "a", 1, &w),
            run("a-2", "a", 2, &w),
            run("b-1", "b", 1, &w),
            run("c-1", "c", 1, &gone),
        ]
        .join("\n");
        fs::write(dir.join("history.jsonl"), format!("{history}\n")).unwrap();
        let week_ago = SystemTime::now() - LOG_AGE - Duration::from_secs(60);
        for id in ["a-1", "a-2", "b-1", "c-1", "live"] {
            let file = File::create(logs.join(format!("{id}.log"))).unwrap();
            file.set_modified(week_ago).unwrap();
        }
        // Test results and problems go with their log; a result bundle stays only while its run is
        // live.
        for name in [
            "a-1.tests.json",
            "a-2.tests.json",
            "a-1.problems.json",
            "b-1.problems.json",
            "c-1.tests.json",
        ] {
            fs::write(logs.join(name), "{}").unwrap();
        }
        for bundle in ["dead.xcresult", "live.xcresult"] {
            fs::create_dir_all(logs.join(bundle).join("Data")).unwrap();
        }
        prune(&dir, &logs, &HashSet::from(["live".to_owned()]));
        let mut left: Vec<_> = fs::read_dir(&logs)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        // a-1 is old and not a's newest run; a-2, b-1 (each target's newest) and the live run stay;
        // c-1 is c's newest, but its dir is gone.
        assert_eq!(
            left,
            [
                "a-2.log",
                "a-2.tests.json",
                "b-1.log",
                "b-1.problems.json",
                "live.log",
                "live.xcresult"
            ]
        );
        let ids: Vec<_> = read_history(&dir)
            .iter()
            .map(|entry| entry["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["a-2", "b-1"]);
    }
}
