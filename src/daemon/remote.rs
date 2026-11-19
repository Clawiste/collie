use super::exec::finish;
use super::methods::send;
use super::output::{emit, emit_line};
use super::problems::save_problems;
use super::remote_copy::{copy_lock, ledger, safe_dir, stale_copies, sync};
use super::{Coded, D, Proc, St, Stage, State, VERSION, coded, home, now_ms, worktree};
use crate::builds;
use crate::eco::{Level, Target};
use crate::logs::{self, LogFile, Record};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::time::sleep;

/// How long a forwarded `run`/`exec` may take to answer: the remote creates (and maybe slims) a
/// simulator first.
const FORWARD_LIMIT: Duration = Duration::from_secs(600);

/// The ssh forward's pid (0: none), killed on the way out: `daemon.stop` exits without dropping it.
static FORWARD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// This machine's short host name: a remote's processes are held by `<holder>@<it>`.
fn hostname() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let out = std::process::Command::new("hostname").arg("-s").output().ok();
        out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "localhost".into())
    })
}

/// Whether a run of `t` with `run`'s params `p` may go to the `[remote]` (`choice`: its stored
/// simulator choice): test and build targets, and tasks and named execs whose name's action is
/// `test`, `lint` or `typecheck` (the word, or `<word>-…`); with `offload: "always"` (`--remote`)
/// or a task's `offload = true`, any task or exec. Never with `offload = false` or `offload:
/// "never"` (`--local`), a port, `--sim`/`--physical`, or a stored physical device the run doesn't
/// trade for a simulator (`--device`/`--runtime`).
fn offloadable(t: &Target, p: &Value, choice: &Value) -> bool {
    let action = |name: &str| {
        ["test", "lint", "typecheck"]
            .iter()
            .any(|a| name == *a || name.starts_with(&format!("{a}-")))
    };
    let always = p["offload"] == "always";
    let never = p["offload"] == "never"
        || t.offload == Some(false)
        || t.needs_port
        || t.port.is_some()
        || p["simulator"] == true
        || p["physical"].is_string();
    let physical =
        choice["physical"].is_string() && p["device"].is_null() && p["runtime"].is_null();
    let fits = match t.kind.as_str() {
        "test" | "build" => true,
        "task" => always || t.offload == Some(true) || action(&t.name),
        // The default name (the command's first two words, `cargo test`) is no action.
        "exec" => always || p["name"].is_string() && action(&t.name),
        _ => false,
    };
    fits && !never && !physical
}

/// The caller's env as the remote gets it: without what describes this machine (user, shell, temp
/// dir, toolchain, ssh agent, terminal, herdr pane, collie's state) or points under this `home`
/// outside the mapped `prefixes`. The remote daemon's own env (a login shell's) fills those in.
fn forward_env(
    env: &HashMap<String, String>,
    home: &Path,
    prefixes: &[&str],
) -> HashMap<String, String> {
    const DROP: [&str; 11] = [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "PWD",
        "OLDPWD",
        "DEVELOPER_DIR",
        "TERM_SESSION_ID",
        "COLLIE_STATE_DIR",
    ];
    const DROP_PREFIXED: [&str; 4] = ["SSH_", "XPC_", "__CF", "HERDR_"];
    let here = |v: &str| {
        v.split(':').map(Path::new).any(|p| {
            !home.as_os_str().is_empty()
                && p.starts_with(home)
                && !prefixes.iter().any(|x| p.starts_with(x))
        })
    };
    let keep = |(k, v): &(&String, &String)| {
        !DROP.contains(&k.as_str()) && !DROP_PREFIXED.iter().any(|x| k.starts_with(x)) && !here(v)
    };
    env.iter().filter(keep).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// The request (`{"method", "params"}`, paths not yet mapped) that starts `t` on the remote as
/// `run`'s params `p` start it here: held by `<holder>@<this host>`, never offloaded again
/// (`offload: "never"`), with the env `forward_env` keeps (`home`, `prefixes`: this side of
/// `[remote] paths`), and for a simulator target the kind and slim setting stored here (`choice`)
/// unless the run picks its own.
fn forward_request(
    t: &Target,
    p: &Value,
    holder: &str,
    choice: &Value,
    home: &Path,
    prefixes: &[&str],
) -> Value {
    let env: HashMap<String, String> = serde_json::from_value(p["env"].clone()).unwrap_or_default();
    let mut q = p.clone();
    (q["holder"], q["env"], q["offload"]) = (
        format!("{holder}@{}", hostname()).into(),
        json!(forward_env(&env, home, prefixes)),
        "never".into(),
    );
    for k in ["device", "runtime", "slim"].into_iter().filter(|_| choice.is_object()) {
        if q[k].is_null() {
            q[k] = choice[k].clone();
        }
    }
    let method = if t.kind.as_str() == "exec" {
        "exec"
    } else {
        q["target"] = t.name.clone().into();
        "run"
    };
    json!({"method": method, "params": q})
}

/// `text` with each path under a `paths` prefix (here → there; with `back`, there → here)
/// rewritten, the longest prefix first, matching whole path components only: `/a/b` rewrites `/a/b`
/// and `/a/b/c`, never `/a/bc` or `/x/a/b`.
fn map_paths(text: &str, paths: &std::collections::BTreeMap<String, String>, back: bool) -> String {
    let trim = |s: &str| s.trim_end_matches('/').to_owned();
    let mut pairs: Vec<(String, String)> = paths
        .iter()
        .map(|(a, b)| if back { (trim(b), trim(a)) } else { (trim(a), trim(b)) })
        .filter(|(from, _)| !from.is_empty())
        .collect();
    pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    let name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.');
    let (mut out, mut i) = (String::with_capacity(text.len()), 0);
    while let Some((before, rest)) = text.split_at_checked(i)
        && let Some(c) = rest.chars().next()
    {
        let starts = before.chars().next_back().is_none_or(|b| !name(b));
        let ends = |from: &str| {
            rest.get(from.len()..)
                .and_then(|r| r.chars().next())
                .is_none_or(|n| n == '/' || !name(n))
        };
        if let Some((from, to)) = pairs
            .iter()
            .find(|(from, _)| starts && rest.starts_with(from.as_str()) && ends(from))
        {
            out.push_str(to);
            i += from.len();
        } else {
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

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
/// its own: the build's records only, for targets with a build step), and its `ending`.
fn remote_end(end: &Value) -> (bool, Option<St>) {
    let failed = end["stage"] == "unbuilt"
        && (end["code"].as_i64().is_some_and(|c| c != 0) || end["signal"].is_i64());
    let ending = serde_json::from_value(end["state"].clone())
        .ok()
        .filter(|s| matches!(s, St::TimedOut | St::Stopped));
    (failed, ending)
}

/// The process `watch_remote` moves to the idle remote: the first in `queued` (queue order, so
/// priority first) that may go (`forward`), isn't a build dib, holds no leases (an Xcode test with
/// its simulator here waits here) and still waits for its first slot.
fn pick_move(queued: &[String], procs: &[Proc]) -> Option<String> {
    let movable = |q: &String| {
        procs
            .iter()
            .any(|p| p.id == *q && p.forward.is_some() && p.remote.is_none() && p.leases.is_empty())
    };
    queued.iter().filter(|q| !q.starts_with("dibs:")).find(|q| movable(q)).cloned()
}

/// Where `r`'s daemon answers here: the ssh forward's end in the state dir, or without a `host`,
/// its socket itself.
fn remote_sock(d: &D, r: &builds::Remote) -> PathBuf {
    match r.host {
        Some(_) => d.dir.join("remote.sock"),
        None => PathBuf::from(&r.socket),
    }
}

/// One request to the daemon at `sock`: its reply frame (`result`, `version`), its error with its
/// code, or an error when nothing answers. Coded errors only when the request surely didn't run
/// there: its daemon refused it, or nothing took the connection (`unreachable`). Otherwise (no
/// answer in time, EOF: the ssh forward accepts connections whether or not a daemon listens behind
/// it) it may have.
async fn remote_call(sock: &Path, method: &str, params: &Value, limit: Duration) -> Result<Value> {
    let call = async {
        let s = UnixStream::connect(sock)
            .await
            .map_err(|e| coded("unreachable", format!("connecting to {}: {e}", sock.display())))?;
        let (r, mut w) = s.into_split();
        send(&mut w, &json!({"id": 1, "method": method, "params": params})).await?;
        let line = BufReader::new(r)
            .lines()
            .next_line()
            .await?
            .context("its daemon doesn't answer")?;
        let v: Value = serde_json::from_str(&line)?;
        if let Some(e) = v.get("error") {
            return Err(coded(
                e["code"].as_str().unwrap_or("error"),
                e["message"].as_str().unwrap_or_default(),
            ));
        }
        Ok(v)
    };
    tokio::time::timeout(limit, call)
        .await
        .ok()
        .with_context(|| format!("no answer within {} ms", limit.as_millis()))?
}

/// Ids of the processes `r`'s `status` lists of target `name` in `dir` held by `holder` (all as
/// named there), oldest first.
async fn remote_procs(sock: &Path, name: &str, dir: &str, holder: &str) -> Result<Vec<String>> {
    let v = remote_call(sock, "status", &json!({}), Duration::from_secs(5)).await?;
    let ours = |p: &&Value| p["target"] == name && p["dir"] == dir && p["holder"] == holder;
    Ok(v["result"]["processes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(ours)
        .filter_map(|p| p["id"].as_str().map(String::from))
        .collect())
}

/// Stops remote process `rid`, `holder`'s run of `t` there, by its id, ended or not (which releases
/// a simulator it kept there). Best effort: one out of reach is logged in the daemon's log.
pub(super) async fn remote_stop(d: &D, r: &builds::Remote, t: &Target, holder: &str, rid: &str) {
    let holder = format!("{holder}@{}", hostname());
    let stopped = remote_call(
        &remote_sock(d, r),
        "stop",
        &json!({"target": rid, "holder": holder}),
        Duration::from_secs(5),
    )
    .await;
    if let Err(e) = stopped {
        elog!("collie: couldn't stop {} on {}: {e:#}", t.name, r.name());
    }
}

type OffloadPlan = (Option<Value>, Option<String>, Option<String>);

/// Whether a run goes to the `[remote]`: the request that starts it there when it may
/// (`forward_request`; method `build` for a `build_only` one), the remote's name when it goes now
/// (this machine would queue it and the remote is idle, or `--remote`), and a warning for its log
/// when it would go but the remote takes no work. Errors for `--remote` (`offload: "always"`) when
/// it can't go.
pub(super) fn offload_plan(
    d: &D,
    t: &Target,
    holder: &str,
    p: &Value,
    choice: &Value,
    build_only: bool,
) -> Result<OffloadPlan> {
    let always = p["offload"] == "always";
    let Some(r) = builds::remote(&builds::config_path()) else {
        ensure!(!always, coded("unavailable", "--remote needs a [remote] in collie's config"));
        return Ok((None, None, None));
    };
    let mapped = r.paths.keys().any(|k| t.dir.starts_with(k));
    if !mapped || !offloadable(t, p, choice) {
        ensure!(
            !always || mapped,
            coded("bad_request", format!("{} is under no [remote] paths prefix", t.dir.display()))
        );
        ensure!(
            !always,
            coded(
                "bad_request",
                format!(
                    "{} runs here only: apps, servers, devices, --sim and --physical never go to \
                     {}",
                    t.name,
                    r.name()
                )
            )
        );
        return Ok((None, None, None));
    }
    let prefixes: Vec<&str> = r.paths.keys().map(String::as_str).collect();
    let mut forward = forward_request(t, p, holder, choice, &home(), &prefixes);
    if build_only {
        forward["method"] = "build".into();
    }
    let (st, now, name) = (d.lock(), now_ms(), r.name().to_owned());
    let why = || {
        st.slots
            .remote
            .as_ref()
            .and_then(|x| x["error"].as_str().map(String::from))
            .unwrap_or_else(|| "no recent reading of its slots".into())
    };
    let (go, warn) = match (always, st.slots.would_queue()) {
        (true, _) if !st.slots.remote_usable(now, VERSION) => {
            bail!(coded("unavailable", format!("{name}: {}", why())))
        }
        (true, _) => (true, None),
        (false, true) if st.slots.remote_idle(now, VERSION, on_the_way(&st.procs)) => (true, None),
        // Busy there too: it waits here, and moves once a slot there frees up (`watch_remote`).
        (false, true) if st.slots.remote_usable(now, VERSION) => (false, None),
        (false, true) => (
            false,
            Some(format!("collie: {name} takes no work now ({}); waits for a slot here", why())),
        ),
        (false, false) => (false, None),
    };
    Ok((Some(forward), go.then_some(name), warn))
}

/// How many processes are on their way to the remote (no id there yet): its reading doesn't count
/// them.
// ponytail: one that just got its id is missed until the next reading; also count those started
// since its `at` if bursts still overfill it.
fn on_the_way(procs: &[Proc]) -> usize {
    procs
        .iter()
        .filter(|p| p.remote.as_ref().is_some_and(|r| r["id"].is_null()))
        .count()
}

/// Whether process `id` moved to the remote while it waited for a slot (`watch_remote`): its mirror
/// ends it, not `lifecycle`.
pub(super) fn moved(d: &D, id: &str) -> bool {
    d.lock()
        .procs
        .iter()
        .any(|p| p.id == id && p.remote.as_ref().is_some_and(|r| !r["id"].is_null()))
}

/// Copies process `id`'s worktree to the remote and starts it there with its `forward` request; the
/// remote process's id once it exists there (then `remote.id` is set), else why not. When the
/// request may have started it there without an answer saying so (no answer in time, the connection
/// dropped), it adopts the process the remote's `status` then lists for it, if any. A process
/// stopped meanwhile gets `stopped`, and is stopped there too.
pub(super) async fn start_remote(d: &D, id: &str) -> Result<String> {
    let r = builds::remote(&builds::config_path())
        .ok_or_else(|| coded("unavailable", "no [remote] in collie's config"))?;
    let stopped = || coded("stopped", format!("{id} was stopped while it moved"));
    let (t, holder, fwd) = {
        let st = d.lock();
        let p = st.procs.iter().find(|p| p.id == id).ok_or_else(stopped)?;
        let got = (
            p.t.clone(),
            p.holder.clone(),
            p.forward.clone().context("it may not leave this machine")?,
        );
        drop(st);
        got
    };
    let dir = t.dir.clone();
    let root = tokio::task::spawn_blocking(move || worktree(&dir)).await?;
    let dest = PathBuf::from(map_paths(&root.to_string_lossy(), &r.paths, false));
    let prefixes: Vec<PathBuf> = r.paths.values().map(PathBuf::from).collect();
    ensure!(
        r.paths.keys().any(|k| root.starts_with(k)),
        "its worktree {} is under no [remote] paths prefix",
        root.display()
    );
    ensure!(
        safe_dir(&dest, Some(&prefixes)),
        "{} is no dir collie syncs over",
        dest.display()
    );
    sync(&d.dir, &r, &root, &dest).await?;
    ensure!(d.lock().procs.iter().any(|p| p.id == id), stopped());
    let req: Value = serde_json::from_str(&map_paths(&fwd.to_string(), &r.paths, false))?;
    let sock = remote_sock(d, &r);
    let (name, cwd, at) = (
        map_paths(&t.name, &r.paths, false),
        map_paths(&t.dir.to_string_lossy(), &r.paths, false),
        format!("{holder}@{}", hostname()),
    );
    // Its processes there before: an earlier run's, ended, is no proof this one started.
    // Unreachable: it can't start.
    let before = remote_procs(&sock, &name, &cwd, &at).await?;
    let answer = remote_call(
        &sock,
        req["method"].as_str().unwrap_or_default(),
        &req["params"],
        FORWARD_LIMIT,
    )
    .await;
    let said = answer.as_ref().ok().and_then(|v| v["result"]["id"].as_str().map(String::from));
    let rid = match (said, answer) {
        (Some(rid), _) => rid,
        // Refused there: it never started.
        (None, Err(e)) if e.downcast_ref::<Coded>().is_some() => return Err(e),
        (None, answer) => {
            let why = answer
                .err()
                .map_or_else(|| "its reply names no process".into(), |e| format!("{e:#}"));
            let started = remote_procs(&sock, &name, &cwd, &at)
                .await
                .unwrap_or_default()
                .into_iter()
                .rfind(|x| !before.contains(x));
            started.with_context(|| format!("{why}, and it doesn't run there"))?
        }
    };
    // Only now: a moving process must not count as moved before the remote has it.
    let here = d
        .lock()
        .procs
        .iter_mut()
        .find(|p| p.id == id)
        .map(|p| p.remote = Some(json!({"name": r.name(), "id": rid})))
        .is_some();
    if !here {
        remote_stop(d, &r, &t, &holder, &rid).await;
        bail!(stopped());
    }
    d.changed();
    Ok(rid)
}

/// Copies remote process `rp` (as the remote's `status` shows it) into proxy `id`: what it shows
/// while it runs. Its end (state, code, signal) waits for `finish`, which comes after its test
/// results are written. False once `id` is gone here.
fn copy_remote(d: &D, id: &str, rp: &Value) -> bool {
    let mut st = d.lock();
    let Some(p) = st.procs.iter_mut().find(|p| p.id == id) else {
        return false;
    };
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
/// offset there and here (`offsets`), whether the remote answered (`contact`), and the pulls that
/// failed in a row.
struct Follow<'a> {
    rid: &'a str,
    cursor: String,
    offsets: Vec<(u64, u64)>,
    contact: bool,
    failed_pulls: u32,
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
    for r in v["result"]["records"].as_array().into_iter().flatten() {
        let Ok(mut rec) = serde_json::from_value::<Record>(r.clone()) else {
            continue;
        };
        // Its length in the remote's file, which `LogFile::append` writes as this same
        // serialisation.
        let len =
            serde_json::to_vec(&rec).map_or(0, |b| u64::try_from(b.len()).unwrap_or(u64::MAX) + 1);
        rec.line = map_paths(&rec.line, paths, true);
        offsets.push((at, log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len));
        emit(d, id, log, rec);
        at += len;
    }
    if let Some(c) = v["result"]["cursor"].as_str() {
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
    send(&mut w, &json!({"id": 1, "method": "subscribe", "params": {}})).await?;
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
                match f["event"].as_str() {
                    Some("status") => {
                        let rp = f["data"]["processes"]
                            .as_array()
                            .and_then(|ps| ps.iter().find(|p| p["id"] == rid))
                            .cloned();
                        // Gone from its live processes: stopped there, or its daemon restarted; its
                        // history has the end.
                        let rp = if let Some(rp) = rp { rp } else {
                            let runs =
                                remote_call(sock, "history", &json!({}), Duration::from_secs(10))
                                    .await?;
                            let run = runs["result"]["runs"]
                                .as_array()
                                .and_then(|rs| rs.iter().find(|x| x["id"] == rid))
                                .cloned();
                            run.unwrap_or_else(|| {
                                json!({"state": "crashed", "code": null, "signal": null})
                            })
                        };
                        if !copy_remote(d, id, &rp) {
                            return Ok(None);
                        }
                        d.changed();
                        if matches!(
                            rp["state"].as_str(),
                            Some("exited" | "crashed" | "timed-out" | "stopped")
                        ) {
                            ended = Some(rp);
                        }
                        dirty = true;
                    }
                    Some("log") if f["data"]["process"] == rid => dirty = true,
                    _ if f.get("error").is_some() => {
                        bail!("{}: {}", r.name(), f["error"]["message"])
                    }
                    _ => {}
                }
            }
            _ = tick.tick(), if dirty => {
                dirty = false;
                let pulled = pull_logs(d, id, sock, &r.paths, log, follow).await;
                follow.failed_pulls = if pulled.is_ok() { 0 } else { follow.failed_pulls + 1 };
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
        && v["result"].is_object()
    {
        let mut v: Value =
            serde_json::from_str(&map_paths(&v["result"].to_string(), &r.paths, true))
                .unwrap_or_default();
        v["process"] = id.into();
        for x in v["tests"].as_array_mut().into_iter().flatten() {
            x["process"] = id.into();
            // A failure's cursor points into the remote's log: the same record's offset in this
            // one.
            let here = x["failure"]["cursor"]
                .as_str()
                .and_then(|c| logs::parse_cursor(c).ok())
                .and_then(|(_, off)| offsets.iter().find(|(there, _)| *there == off));
            if x["failure"].is_object() {
                x["failure"]["cursor"] = here.map(|(_, h)| logs::cursor(id, *h)).into();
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
            .filter(|_| v["totals"].is_object())
        {
            p.tests = Some(v["totals"].clone());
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
    d.lock().writing.insert(id.clone());
    let (mut lost, mut backoff) = (false, 1);
    let mut follow = Follow {
        rid: &rid,
        cursor: logs::cursor(&rid, 0),
        offsets: vec![],
        contact: false,
        failed_pulls: 0,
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
                d.lock().writing.remove(&id);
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
        backoff = (backoff * 2).min(30);
    };
    d.lock().writing.remove(&id);
    // Stopped here: `stop_where` recorded it and stopped it there.
    let Some((end, sock, r)) = end else { return };
    if matches!(t.kind.as_str(), "test" | "exec" | "task") {
        pull_results(&d, &id, &rid, &sock, &r, &follow.offsets).await;
    }
    let (failed, ending) = remote_end(&end);
    save_problems(&d, &id, &t, !matches!(t.ecosystem.as_str(), "node" | "task"), failed).await;
    if let Some(p) = d.lock().procs.iter_mut().find(|p| p.id == id) {
        p.ending = ending;
    }
    finish(&d, &id, exit_status(end["code"].as_i64(), end["signal"].as_i64()));
}

/// Kills the ssh forward, if one runs.
pub(super) fn end_forward() {
    let pid = FORWARD.swap(0, std::sync::atomic::Ordering::Relaxed);
    if pid != 0 {
        drop(std::process::Command::new("kill").arg(pid.to_string()).status());
    }
}

/// Keeps `ssh`, the forward to remote `r`'s socket, up: restarted when it died or the config
/// changed; none without a host.
fn keep_forward(
    d: &D,
    ssh: &mut Option<(tokio::process::Child, builds::Remote)>,
    r: Option<&builds::Remote>,
) {
    if let Some((child, was)) = &mut *ssh
        && (r != Some(was) || !matches!(child.try_wait(), Ok(None)))
    {
        if let Ok(Some(s)) = child.try_wait() {
            elog!("collie: the ssh forward to {} ended ({s}); restarting it", was.name());
        }
        drop(child.start_kill());
        *ssh = None;
        FORWARD.store(0, std::sync::atomic::Ordering::Relaxed);
    }
    if let (None, Some(r), Some(host)) = (&*ssh, r, r.and_then(|r| r.host.clone())) {
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args([
            "-N",
            "-o",
            "BatchMode=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "StreamLocalBindUnlink=yes",
            "-o",
            "ServerAliveInterval=15",
            "-L",
        ]);
        cmd.arg(format!("{}:{}", d.dir.join("remote.sock").display(), r.socket))
            .arg(host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        match cmd.spawn() {
            Ok(c) => {
                FORWARD.store(c.id().unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
                *ssh = Some((c, r.clone()));
            }
            Err(e) => elog!("collie: couldn't start ssh to {}: {e}", r.name()),
        }
    }
}

/// Deletes the remote's copies of worktrees gone here (`stale_copies`), each in a task of its own.
async fn prune_stale(d: &D, sock: &Path, r: &builds::Remote) {
    let prefixes: Vec<PathBuf> = r.paths.values().map(PathBuf::from).collect();
    let mut l = Value::Null;
    ledger(&d.dir, |x| l = x.clone());
    let gone = |root: &Path| {
        std::fs::metadata(root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let stale = tokio::task::spawn_blocking(move || stale_copies(&l, &prefixes, gone))
        .await
        .unwrap_or_default();
    for (root, copy) in stale {
        // Busy: a sync of a worktree made again at that path, or this copy's deletion from an
        // earlier sample.
        let Ok(guard) = copy_lock(Path::new(&root)).try_lock_owned() else {
            continue;
        };
        let (d, sock, name) = (Arc::clone(d), sock.to_path_buf(), r.name().to_owned());
        // Spawned: a deletion (a DerivedData scan included) may take minutes; the readings go on
        // meanwhile.
        tokio::spawn(async move {
            let _guard = guard;
            if !gone(Path::new(&root)) {
                return;
            }
            let pruned =
                remote_call(&sock, "prune.dir", &json!({"path": copy}), Duration::from_secs(120))
                    .await;
            match pruned {
                // Made again here meanwhile: its next sync records it again.
                Ok(_) if !gone(Path::new(&root)) => {}
                Ok(_) => {
                    ledger(&d.dir, |copies| drop(copies.as_object_mut().map(|m| m.remove(&root))));
                }
                // Something still runs there: next sample.
                Err(e) if e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "held") => {}
                // No copy of collie's (an older collie's, unmarked, or one it refused to sync
                // over): never deleted.
                Err(e) if e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "bad_request") => {
                    elog!("collie: left {copy} on {name}: {e}");
                    ledger(&d.dir, |copies| drop(copies.as_object_mut().map(|m| m.remove(&root))));
                }
                Err(e) => elog!("collie: couldn't delete {copy} on {name}: {e:#}"),
            }
        });
    }
}

/// With a `[remote]` in the config (read again each sample, like the `[builds]` knobs): keeps its
/// socket forwarded over ssh, reads its slots into `builds.remote` every `builds::EVERY_MS`, moves
/// the first eligible queued process there while it is idle (one a sample), and deletes its copies
/// of worktrees gone here. The one place that talks to the remote in the background, so the slot
/// sampler never waits on the network.
pub(super) async fn watch_remote(d: D) -> ! {
    let path = builds::config_path();
    let mut ssh: Option<(tokio::process::Child, builds::Remote)> = None;
    loop {
        let r = builds::remote(&path);
        keep_forward(&d, &mut ssh, r.as_ref());
        let Some(r) = r else {
            if d.lock().slots.remote.take().is_some() {
                d.changed();
            }
            sleep(Duration::from_millis(builds::EVERY_MS)).await;
            continue;
        };
        let sock = remote_sock(&d, &r);
        let read = remote_call(&sock, "status", &json!({}), Duration::from_secs(3)).await;
        let now = now_ms();
        let reading = match &read {
            Ok(frame) => {
                let b = &frame["result"]["builds"];
                let n = |k: &str| b[k].as_array().map_or(0, Vec::len);
                let version = frame["version"].as_str().unwrap_or("unknown");
                let error = (version != VERSION || VERSION == "unknown").then(|| {
                    format!(
                        "version mismatch: {} runs collie {version}, this daemon {VERSION}; build \
                         both from the same commit",
                        r.name()
                    )
                });
                json!({
                    "host": r.name(), "cap": b["cap"], "running": n("running"),
                    "queued": n("queued"), "version": version, "at": now, "error": error
                })
            }
            Err(e) => {
                json!({
                    "host": r.name(), "cap": 0, "running": 0, "queued": 0, "version": null,
                    "at": now, "error": format!("unreachable: {e:#}")
                })
            }
        };
        let moving = {
            let mut st = d.lock();
            let State { procs, slots, .. } = &mut *st;
            slots.remote = Some(reading);
            let pending = on_the_way(procs);
            let id = pick_move(&slots.queued, procs)
                .filter(|_| slots.remote_idle(now, VERSION, pending));
            if let Some(id) = &id {
                // Out of the queue first, under this lock: a moving process can't also start here
                // (`Slot::take`).
                slots.queued.retain(|q| q != id);
                if let Some(p) = procs.iter_mut().find(|p| p.id == *id) {
                    p.remote = Some(json!({"name": r.name(), "id": null}));
                }
            }
            drop(st);
            id
        };
        d.changed();
        if let Some(id) = moving {
            match LogFile::open(&d.log_path(&id)) {
                Ok(log) => drop(tokio::spawn(mirror(Arc::clone(&d), id, None, Mutex::new(log)))),
                Err(e) => {
                    elog!("collie: couldn't open {id}'s log: {e}");
                    let mut st = d.lock();
                    let State { procs, slots, .. } = &mut *st;
                    if let Some(p) = procs.iter_mut().find(|p| p.id == id) {
                        (p.remote, p.forward) = (None, None);
                        slots.put_back(id);
                    }
                    drop(st);
                    d.changed();
                }
            }
        }
        if read.is_ok() {
            prune_stale(&d, &sock, &r).await;
        }
        sleep(Duration::from_millis(builds::EVERY_MS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::slots::Slot;
    use crate::daemon::testkit::*;
    use tokio::sync::broadcast;

    fn target(kind: &str, name: &str, ecosystem: &str) -> Target {
        Target {
            name: name.into(),
            ecosystem: ecosystem.into(),
            dir: "/w".into(),
            kind: kind.into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
        }
    }

    #[test]
    fn which_runs_may_go_to_the_remote() {
        let with = |mut t: Target, offload: Option<bool>| {
            t.offload = offload;
            t
        };
        let named = |n: &str| json!({"name": n});
        let exec = |name: &str| target("exec", name, "task");
        let physical = json!({"physical": "UDID", "head": false});
        let server = Target {
            needs_port: true,
            ..target("test", "test", "node")
        };
        let case =
            |t: Target, p: Value, want: bool, why: &'static str| (t, p, Value::Null, want, why);
        let table: Vec<(Target, Value, Value, bool, &str)> = vec![
            case(target("test", "cargo test", "cargo"), json!({}), true, "a test target"),
            case(target("build", "Core", "xcode"), json!({}), true, "a framework's build"),
            case(
                with(target("test", "cargo test", "cargo"), Some(false)),
                json!({}),
                false,
                "offload = false",
            ),
            case(
                target("test", "cargo test", "cargo"),
                json!({"offload": "never"}),
                false,
                "--local",
            ),
            case(exec("test-x"), named("test-x"), true, "a named exec's test action"),
            case(exec("lint"), named("lint"), true, "lint"),
            case(exec("typecheck-web"), named("typecheck-web"), true, "typecheck-…"),
            case(exec("testing"), named("testing"), false, "a word that merely starts with test"),
            case(exec("build"), named("build"), false, "a build exec: its output is wanted here"),
            case(exec("cargo test"), json!({}), false, "the default name is no action"),
            case(
                exec("cargo test"),
                json!({"offload": "always"}),
                true,
                "--remote, whatever the name",
            ),
            case(exec("test-x"), json!({"name": "test-x", "simulator": true}), false, "--sim"),
            case(
                exec("test-x"),
                json!({"name": "test-x", "physical": "iPhone", "offload": "always"}),
                false,
                "--physical, even with --remote",
            ),
            case(target("task", "lint", "task"), json!({}), true, "a task's lint action"),
            case(target("task", "deploy", "task"), json!({}), false, "a task without one"),
            case(
                with(target("task", "deploy", "task"), Some(true)),
                json!({}),
                true,
                "a task with offload = true",
            ),
            case(
                target("app", "MyApp", "xcode"),
                json!({"offload": "always"}),
                false,
                "an app, even with --remote",
            ),
            case(
                target("script", "lint", "node"),
                json!({}),
                false,
                "an npm script that isn't a test",
            ),
            case(server, json!({}), false, "anything with a port"),
            (
                target("test", "ListTests", "xcode"),
                json!({}),
                physical.clone(),
                false,
                "a stored physical device",
            ),
            (
                target("test", "ListTests", "xcode"),
                json!({"runtime": "26.5"}),
                physical,
                true,
                "a run that picks a simulator over it",
            ),
        ];
        for (t, p, choice, want, why) in table {
            assert_eq!(offloadable(&t, &p, &choice), want, "{why}");
        }
    }

    #[test]
    fn paths_map_both_ways_at_component_boundaries() {
        let paths: std::collections::BTreeMap<String, String> = [
            ("/Users/jan/work", "/Users/jan/mirror"),
            ("/Users/jan/work/deep/", "/Volumes/x"),
        ]
        .into_iter()
        .map(|(a, b)| (a.into(), b.into()))
        .collect();
        let there = |s: &str| map_paths(s, &paths, false);
        assert_eq!(
            there(r#"{"cwd":"/Users/jan/work/p","args":["/Users/jan/work"]}"#),
            r#"{"cwd":"/Users/jan/mirror/p","args":["/Users/jan/mirror"]}"#
        );
        assert_eq!(
            there("src/a.rs at /Users/jan/work/p/a.rs:3:1"),
            "src/a.rs at /Users/jan/mirror/p/a.rs:3:1"
        );
        assert_eq!(there("/Users/jan/work/deep/f"), "/Volumes/x/f", "the longest prefix wins");
        for same in [
            "/Users/jan/workshop",
            "/Users/jan/work.bak",
            "/x/Users/jan/work/p",
            "~/work",
        ] {
            assert_eq!(there(same), same, "not a whole component");
        }
        assert_eq!(there("→ /Users/jan/work/ü"), "→ /Users/jan/mirror/ü");
        let here = |s: &str| map_paths(s, &paths, true);
        assert_eq!(here("error: /Users/jan/mirror/p/a.rs:1"), "error: /Users/jan/work/p/a.rs:1");
        assert_eq!(here("/Volumes/x/f"), "/Users/jan/work/deep/f");
        assert_eq!(here("/Users/jan/mirrors/p"), "/Users/jan/mirrors/p");
    }

    #[test]
    fn the_forwarded_env_drops_what_describes_this_machine() {
        let env: HashMap<String, String> = [
            ("PATH", "/usr/bin"),
            ("HOME", "/Users/jan"),
            ("SSH_AUTH_SOCK", "/tmp/s"),
            ("HERDR_PANE_ID", "w1:p1"),
            ("__CF_USER_TEXT_ENCODING", "0x1F5"),
            ("XPC_FLAGS", "0x0"),
            ("COLLIE_STATE_DIR", "/s"),
            ("DEVELOPER_DIR", "/Applications/Xcode.app"),
            ("CARGO_HOME", "/Users/jan/.cargo"),
            ("LIST", "/opt/x:/Users/jan/.local"),
            ("SRC", "/Users/jan/work/p"),
            ("RUST_LOG", "debug"),
            ("OTHER", "/opt/y"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let kept = forward_env(&env, Path::new("/Users/jan"), &["/Users/jan/work"]);
        let mut keys: Vec<&str> = kept.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["OTHER", "RUST_LOG", "SRC"],
            "under the home dir only inside a mapped prefix"
        );
    }

    #[test]
    fn a_forwarded_request_is_held_by_holder_at_this_host_and_carries_the_simulator_choice() {
        let p = json!({
            "name": "test-x", "args": ["pwd"], "env": {"PATH": "/usr/bin", "K": "v"},
            "holder": "t:p1", "cwd": "/w", "offload": null
        });
        let req = forward_request(
            &target("exec", "test-x", "task"),
            &p,
            "t:p1",
            &Value::Null,
            Path::new("/Users/jan"),
            &[],
        );
        let q = &req["params"];
        assert_eq!(req["method"], "exec");
        assert_eq!(
            (&q["holder"], &q["offload"], &q["env"]),
            (&json!(format!("t:p1@{}", hostname())), &json!("never"), &json!({"K": "v"})),
            "{req}"
        );
        assert_eq!(
            (&q["device"], &q["runtime"]),
            (&Value::Null, &Value::Null),
            "no simulator for an exec"
        );
        let choice = json!({
            "device": "com.apple.D", "runtime": "com.apple.R", "slim": ["icloud"], "head": true
        });
        let test_req = forward_request(
            &target("test", "ListTests", "xcode"),
            &json!({"target": "x", "runtime": "26.5"}),
            "t:p1",
            &choice,
            Path::new("/Users/jan"),
            &[],
        );
        let test_q = &test_req["params"];
        assert_eq!((&test_req["method"], &test_q["target"]), (&json!("run"), &json!("ListTests")));
        assert_eq!(
            (&test_q["device"], &test_q["runtime"], &test_q["slim"]),
            (&json!("com.apple.D"), &json!("26.5"), &json!(["icloud"])),
            "the run's own runtime over the stored one"
        );
        assert!(
            test_q["head"].is_null() && test_q["template"].is_null(),
            "headless, from an empty simulator: {test_req}"
        );
    }

    #[test]
    fn a_remote_exit_becomes_an_exit_status() {
        let s = exit_status(Some(3), None).unwrap();
        assert_eq!((s.code(), s.success()), (Some(3), false));
        assert!(exit_status(Some(0), None).unwrap().success());
        assert_eq!(exit_status(None, Some(9)).unwrap().signal(), Some(9));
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
        assert_eq!(remote_end(&json!({"stage": "unbuilt", "signal": 9})), (true, None));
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
            assert!(copy_remote(&d, "m", &json!({"state": "running", "stage": stage})));
            d.lock().procs[0].stage
        };
        assert_eq!(copy(json!("built")), Stage::Built, "ahead: taken");
        assert_eq!(copy(json!("unbuilt")), Stage::Built, "behind: ignored");
        assert_eq!(copy(Value::Null), Stage::Built, "unreadable: kept");
        assert_eq!(copy(json!("launched")), Stage::Launched);
        assert!(!copy_remote(&d, "gone", &json!({})), "false once it is gone here");
    }

    #[test]
    fn the_first_eligible_queued_process_moves() {
        let mk = |id: &str, fwd: bool, leases: Vec<u64>| {
            let mut p = my_app(id, leases, &Lease::default(), false);
            p.forward = fwd.then(|| json!({}));
            p
        };
        let mut procs = vec![
            mk("local", false, vec![]),
            mk("leased", true, vec![7]),
            mk("d", true, vec![]),
            mk("e", true, vec![]),
        ];
        let queued: Vec<String> =
            ["dibs:1", "local", "leased", "d", "e"].map(String::from).to_vec();
        assert_eq!(
            pick_move(&queued, &procs).as_deref(),
            Some("d"),
            "past a CI dib, a --local or one that held a slot, and a leased one"
        );
        procs[2].remote = Some(json!({"name": "mini", "id": null}));
        assert_eq!(pick_move(&queued, &procs).as_deref(), Some("e"), "not one already moving");
        assert_eq!(pick_move(&queued[..4], &procs), None);
    }

    #[tokio::test]
    async fn a_moving_process_waits_then_moves_or_goes_back_in_the_queue() {
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        d.lock().slots.running = vec!["busy".into()];
        let queue = |id: &'static str| {
            let mut p = my_app(id, vec![], &Lease::default(), false);
            p.forward = Some(json!({}));
            d.lock().procs.push(p);
            let dd = Arc::clone(&d);
            tokio::spawn(async move { Slot::take(&dd, id).await.map(|s| s.1.clone()) })
        };
        let settle = async || {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        };
        let moving = |id: &str| {
            let mut st = d.lock();
            st.slots.queued.retain(|q| q != id);
            st.procs.iter_mut().find(|p| p.id == id).unwrap().remote =
                Some(json!({"name": "mini", "id": null}));
        };
        // Moving, then back: it waits while moving (a free slot or not), then takes the slot here.
        let a = queue("a");
        settle().await;
        assert_eq!(d.lock().slots.queued, ["a"]);
        moving("a");
        d.lock().slots.running.clear();
        d.changed();
        settle().await;
        assert!(!a.is_finished(), "a moving process never also starts here");
        {
            let mut st = d.lock();
            st.procs[0].remote = None;
            st.slots.put_back("a".into());
        }
        d.changed();
        assert_eq!(a.await.unwrap().as_deref(), Some("a"));
        assert!(d.lock().procs[0].forward.is_none(), "and can no longer move");
        // Moving, then moved: it gives up its wait and `lifecycle` leaves it to the mirror.
        d.lock().slots.running = vec!["busy".into()];
        let b = queue("b");
        settle().await;
        moving("b");
        d.changed();
        settle().await;
        assert!(!b.is_finished());
        d.lock().procs.iter_mut().find(|p| p.id == "b").unwrap().remote =
            Some(json!({"name": "mini", "id": "b-9"}));
        d.changed();
        assert_eq!(b.await.unwrap(), None);
        assert!(moved(&d, "b") && d.lock().slots.queued.is_empty());
    }
}
