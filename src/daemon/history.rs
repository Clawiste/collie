use super::methods::send;
use super::{At as _, D, Proc, coded, newest, now_ms, toplevel};
use crate::logs::{self, Filter, Record};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::broadcast;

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
    let text = std::fs::read_to_string(dir.join("history.jsonl")).unwrap_or_default();
    // A line cut short by a crash mid-append is skipped.
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Deletes run logs older than `LOG_AGE`, then the oldest while the rest exceed `LOG_BYTES`,
/// sparing `keep` (live runs) and each target's newest run in a dir that still exists, with their
/// test results; also result bundles of runs no longer live. Then drops the history lines whose log
/// is gone.
fn prune(dir: &Path, logs: &Path, keep: &HashSet<String>) {
    let _g = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let runs = read_history(dir);
    let mut newest: HashMap<(&str, &str), (u64, &str)> = HashMap::new();
    let mut exists: HashMap<&str, bool> = HashMap::new();
    for r in &runs {
        let key = (r["target"].as_str().unwrap_or_default(), r["dir"].as_str().unwrap_or_default());
        if !*exists.entry(key.1).or_insert_with(|| Path::new(key.1).is_dir()) {
            continue;
        }
        let since = r["since"].as_u64().unwrap_or_default();
        if newest.get(&key).is_none_or(|(s, _)| since >= *s) {
            _ = newest.insert(key, (since, r["id"].as_str().unwrap_or_default()));
        }
    }
    let spared: HashSet<&str> = keep
        .iter()
        .map(String::as_str)
        .chain(newest.values().map(|(_, id)| *id))
        .collect();
    let mut files: Vec<(SystemTime, u64, PathBuf)> = std::fs::read_dir(logs)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .filter(|(_, _, p)| p.extension().is_some_and(|x| x == "log"))
        .collect();
    files.sort_by_key(|(m, ..)| *m);
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    for (modified, len, path) in &files {
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        if spared.contains(id.as_ref()) {
            continue;
        }
        let old = SystemTime::now().duration_since(*modified).is_ok_and(|age| age > LOG_AGE);
        if (old || total > LOG_BYTES) && std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(*len);
        }
    }
    // A run's test results and problems go with its log; a result bundle outlives its run only when
    // the daemon died mid-run. ponytail: so a target's problems from runs older than LOG_AGE
    // disappear with them.
    for e in std::fs::read_dir(logs).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let stale = match (
            name.strip_suffix(".tests.json").or_else(|| name.strip_suffix(".problems.json")),
            name.strip_suffix(".xcresult"),
        ) {
            (Some(id), _) => !logs.join(format!("{id}.log")).exists(),
            (_, Some(id)) => !keep.contains(id),
            _ => false,
        };
        if stale {
            drop(std::fs::remove_dir_all(e.path()).or_else(|_| std::fs::remove_file(e.path())));
        }
    }
    let kept: Vec<String> = runs
        .iter()
        .filter(|r| logs.join(format!("{}.log", r["id"].as_str().unwrap_or_default())).exists())
        .map(Value::to_string)
        .collect();
    if kept.len() != runs.len() {
        let tmp = dir.join("history.jsonl.tmp");
        let body: String = kept.iter().flat_map(|l| [l.as_str(), "\n"]).collect();
        if std::fs::write(&tmp, body).is_ok() {
            drop(std::fs::rename(&tmp, dir.join("history.jsonl")));
        }
    }
}

/// Runs `prune` on a thread, sparing the live runs, unless it ran in the last `PRUNE_EVERY_MS`.
pub(super) fn prune_soon(d: &D) {
    let keep: HashSet<String> = {
        let mut st = d.lock();
        let now = now_ms();
        if now.saturating_sub(st.pruned_at) < PRUNE_EVERY_MS {
            return;
        }
        st.pruned_at = now;
        st.procs.iter().filter(|p| !p.ended()).map(|p| p.id.clone()).collect()
    };
    let (dir, logs) = (d.dir.clone(), d.logs.clone());
    drop(std::thread::spawn(move || prune(&dir, &logs, &keep)));
}

/// Appends the ended `p` to `history.jsonl`.
pub(super) fn record(dir: &Path, p: &Proc) {
    let _g = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let line = format!("{}\n", json!(p));
    let appended = File::options()
        .create(true)
        .append(true)
        .open(dir.join("history.jsonl"))
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    if let Err(e) = appended {
        elog!("collie: couldn't record {} in history.jsonl: {e}", p.id);
    }
}

/// Process `id`'s log records, each with its cursor.
pub(super) fn records(log: &Path, id: &str) -> Vec<(String, Record)> {
    let bytes = std::fs::read(log).unwrap_or_default();
    let (mut recs, mut off) = (vec![], 0);
    for l in bytes.split(|&b| b == b'\n') {
        if let Ok(r) = serde_json::from_slice::<Record>(l) {
            recs.push((logs::cursor(id, off), r));
        }
        off = off.saturating_add(u64::try_from(l.len()).unwrap_or(u64::MAX)).saturating_add(1);
    }
    recs
}

fn filter_of(p: &Value) -> Result<Filter> {
    let grep = p["grep"].as_str().map(|re| {
        regex::Regex::new(re).map_err(|e| coded("bad_request", format!("bad --grep pattern: {e}")))
    });
    Ok(Filter {
        level: serde_json::from_value(p["level"].clone())?,
        source: serde_json::from_value(p["source"].clone())?,
        grep: grep.transpose()?,
        after: p["after"].as_u64(),
    })
}

/// How many records a tail of `logs` params `p` keeps: `tail`, else `TAIL`.
fn tail_of(p: &Value) -> usize {
    p["tail"].as_u64().map_or(TAIL, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

/// The ended run `target` names, by its id or else as the newest of that name in worktree `here`
/// (outside git, under `cwd`), while its log is kept.
fn last_run(d: &D, target: &str, here: Option<&Path>, cwd: &Path) -> Option<Value> {
    let runs = {
        let _g = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        read_history(&d.dir)
    };
    let named = |r: &Value| r["id"] == target || r["target"] == target && of_worktree(r, here, cwd);
    runs.into_iter()
        .rev()
        .find(|r| named(r) && r["id"].as_str().is_some_and(|id| d.log_path(id).exists()))
}

pub(super) fn read_logs(
    d: &D,
    p: &Value,
    cwd: &Path,
    worktree: Option<&Path>,
    holder: &str,
) -> Result<Value> {
    let filter = filter_of(p)?;
    let all = p["all"] == true;
    if all && (p["since"].is_string() || p["mark"] == true) {
        bail!(coded("bad_request", "`all` reads a whole run: drop `since` and `mark`"));
    }
    if let Some(c) = p["since"].as_str() {
        let (id, off) = logs::parse_cursor(c)?;
        let (mut recs, end) = logs::read(&d.log_path(&id), off)?;
        recs.retain(|r| filter.keep(r));
        let mut v = json!({"records": recs, "cursor": logs::cursor(&id, end)});
        if let Some(latest) = newer_run(d, &id) {
            *v.at_mut("stale") = json!({"process": id, "latest": latest});
        }
        return Ok(v);
    }
    let mut ended = None;
    let id = match p["process"].as_str() {
        // An id names a file in the logs dir: no separators, so it can't name one elsewhere.
        Some(id) if id.contains('/') || id.starts_with('.') => {
            bail!(coded("bad_request", format!("bad process id {id:?}")))
        }
        Some(id) if !d.log_path(id).exists() => {
            bail!(coded("not_found", format!("no log for {id}; it may have been pruned")))
        }
        Some(id) => id.to_owned(),
        None => match newest(d, cwd, worktree, p["target"].as_str(), holder) {
            Ok(id) => id,
            Err(e) => {
                let run = p["target"].as_str().and_then(|t| last_run(d, t, worktree, cwd));
                let Some(r) = run else {
                    return Err(e);
                };
                let id = r.at("id").as_str().unwrap_or_default().to_owned();
                ended =
                    Some(json!({"id": id, "state": r.at("state"), "ended_at": r.at("ended_at")}));
                id
            }
        },
    };
    let path = d.log_path(&id);
    if p["mark"] == true {
        return Ok(json!({"cursor": logs::cursor(&id, logs::read(&path, 0)?.1)}));
    }
    let whole_run = all || p["after"].is_u64() && p["tail"].is_null();
    let (recs, end) = if whole_run {
        logs::read(&path, 0).map(|(mut recs, end)| {
            recs.retain(|r| filter.keep(r));
            (recs, end)
        })?
    } else {
        logs::tail(&path, tail_of(p), &filter)?
    };
    let mut v = json!({"records": recs, "cursor": logs::cursor(&id, end)});
    if let Some(run) = ended {
        *v.at_mut("ended_run") = run;
    }
    Ok(v)
}

/// The newest process of the target that ran process `id` (`select`'s rule, without narrowing by
/// cwd), when it is another: a cursor taken before a restart still reads the old run. `id` is
/// looked up live, then in the history, where a restart (`stop_where`) moves it.
fn newer_run(d: &D, id: &str) -> Option<String> {
    let live = d
        .lock()
        .procs
        .iter()
        .find(|p| p.id == id)
        .map(|p| (p.t.name.clone(), p.t.dir.clone()));
    // Read without the state lock held: the history file can be large.
    let (name, dir) = if let Some(found) = live {
        found
    } else {
        let runs = {
            let _g = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            read_history(&d.dir)
        };
        let r = runs.into_iter().find(|r| r.at("id") == id)?;
        (r.at("target").as_str()?.to_owned(), PathBuf::from(r.at("dir").as_str()?))
    };
    let st = d.lock();
    let latest = st.procs.iter().rfind(|p| p.t.name == name && p.t.dir == dir)?.id.clone();
    drop(st);
    (latest != id).then_some(latest)
}

pub(super) async fn follow(
    d: &D,
    p: &Value,
    cwd: &Path,
    holder: &str,
    w: &mut OwnedWriteHalf,
) -> Result<Value> {
    let mut rx = d.tx.subscribe();
    let filter = filter_of(p)?;
    let here = if p["target"].is_string() {
        let c = cwd.to_path_buf();
        tokio::task::spawn_blocking(move || toplevel(&c)).await?
    } else {
        None
    };
    // ponytail: stays on the cursor's process, with no `stale` warning when it has been restarted;
    // warn as `read_logs` does (`newer_run`) if agents follow stale cursors.
    let (mut id, mut off) = if let Some(c) = p["since"].as_str() {
        logs::parse_cursor(c)?
    } else {
        let id = newest(d, cwd, here.as_deref(), p["target"].as_str(), holder).map_err(|e| {
            let run = p["target"].as_str().and_then(|t| last_run(d, t, here.as_deref(), cwd));
            match run.as_ref().and_then(|r| r["id"].as_str()) {
                Some(last) => coded(
                    "not_found",
                    format!("{e:#}; its last run {last} ended: `collie logs {last}` reads it"),
                ),
                None => e,
            }
        })?;
        let (recs, end) = logs::tail(&d.log_path(&id), tail_of(p), &filter)?;
        for r in recs {
            send(w, &json!({"event": "log", "data": r})).await?;
        }
        (id, end)
    };
    loop {
        let (recs, end) = logs::read(&d.log_path(&id), off)?;
        off = end;
        for r in recs.iter().filter(|r| filter.keep(r)) {
            send(w, &json!({"event": "log", "data": r})).await?;
        }
        // Moves on to the newest process once the old one's output is drained and read to the end.
        if p["since"].is_null()
            && !d.lock().writing.contains(&id)
            && let Some(n) = newest(d, cwd, here.as_deref(), p["target"].as_str(), holder)
                .ok()
                .filter(|n| *n != id)
        {
            (id, off) = (n, 0);
            continue;
        }
        // Any broadcast (or lag) is just a wake-up; the file is the source of truth.
        if rx.recv().await == Err(broadcast::error::RecvError::Closed) {
            bail!("daemon shutting down");
        }
    }
}

/// Whether run `r` is in worktree `here`, or (when either has none) under `cwd`.
pub(super) fn of_worktree(r: &Value, here: Option<&Path>, cwd: &Path) -> bool {
    match (r["worktree"].as_str(), here) {
        (Some(w), Some(h)) => Path::new(w) == h,
        _ => r["dir"].as_str().is_some_and(|dir| !dir.is_empty() && cwd.starts_with(dir)),
    }
}

/// `history`: the runs, newest first; with `target` its only, with `here` this worktree's, at most
/// `limit`.
pub(super) fn history(
    d: &D,
    p: &Value,
    target: Option<&str>,
    cwd: &Path,
    here: Option<&Path>,
) -> Value {
    let mut runs = {
        let _g = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        read_history(&d.dir)
    };
    if let Some(t) = target {
        runs.retain(|r| r["target"] == t);
    }
    if p["here"] == true {
        runs.retain(|r| of_worktree(r, here, cwd));
    }
    runs.reverse();
    if let Some(n) = p["limit"].as_u64() {
        runs.truncate(usize::try_from(n).unwrap_or(usize::MAX));
    }
    json!({"runs": runs})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::testkit::*;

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
        std::fs::write(dir.join("history.jsonl"), format!("{history}\n")).unwrap();
        let week_ago = SystemTime::now() - LOG_AGE - Duration::from_secs(60);
        for id in ["a-1", "a-2", "b-1", "c-1", "live"] {
            let f = File::create(logs.join(format!("{id}.log"))).unwrap();
            f.set_modified(week_ago).unwrap();
        }
        // Test results and problems go with their log; a result bundle stays only while its run is
        // live.
        for f in [
            "a-1.tests.json",
            "a-2.tests.json",
            "a-1.problems.json",
            "b-1.problems.json",
            "c-1.tests.json",
        ] {
            std::fs::write(logs.join(f), "{}").unwrap();
        }
        for d in ["dead.xcresult", "live.xcresult"] {
            std::fs::create_dir_all(logs.join(d).join("Data")).unwrap();
        }
        prune(&dir, &logs, &HashSet::from(["live".to_owned()]));
        let mut left: Vec<_> = std::fs::read_dir(&logs)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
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
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["a-2", "b-1"]);
    }
}
