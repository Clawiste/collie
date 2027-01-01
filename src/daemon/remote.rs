use super::methods::send;
use super::remote_copy::{safe_dir, sync_for};
use super::remote_watch::refusal;
use super::sims::on_stored_physical;
use super::update::{Doing, Working, can_be_held};
use super::{At as _, Coded, Proc, Shared, VERSION, coded, home, now_ms, toplevel};
use crate::builds;
use crate::eco::{self, Target};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::task;
use tokio::time;

/// How long a forwarded `run`/`exec` may take to answer: the remote creates (and maybe slims) a
/// simulator first.
const FORWARD_LIMIT: Duration = Duration::from_secs(600);

/// This machine's short host name: a remote's processes are held by `<holder>@<it>`.
fn hostname() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let out = Command::new("hostname").arg("-s").output().ok();
        out.map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "localhost".into())
    })
}

/// Whether a run of `target` with `run`'s `params` may go to the `[remote]` (`choice`: its stored
/// simulator choice, `project`: its project's `offload` switch): execs, test and build targets
/// unless the project says false, and tasks that say `offload = true`; what `offload: "always"`
/// (`--remote`) or the target's own `offload = true` asks for goes whatever the project says. Never
/// with its own `offload = false` or `offload: "never"` (`--local`), a port, `--sim`/`--physical`,
/// or a stored physical device the run doesn't trade for a simulator (`--device`/`--runtime`).
fn offloadable(target: &Target, params: &Value, choice: &Value, project: Option<bool>) -> bool {
    let always = params["offload"] == "always";
    let never = params["offload"] == "never"
        || target.offload == Some(false)
        || target.needs_port
        || target.port.is_some()
        || params["simulator"] == true
        || params["physical"].is_string();
    let physical = on_stored_physical(params, choice);
    let asked = always || target.offload == Some(true);
    let fits = match target.kind.as_str() {
        "exec" | "test" | "build" => asked || project != Some(false),
        "task" => asked,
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
    const DROP_PREFIXED: [&str; 5] = ["SSH_", "XPC_", "__CF", "HERDR_", "HC_"];
    let here = |list: &str| {
        list.split(':').map(Path::new).any(|path| {
            !home.as_os_str().is_empty()
                && path.starts_with(home)
                && !prefixes.iter().any(|x| path.starts_with(x))
        })
    };
    let keep = |(key, value): &(&String, &String)| {
        !DROP.contains(&key.as_str())
            && !DROP_PREFIXED.iter().any(|x| key.starts_with(x))
            && !here(value)
    };
    env.iter()
        .filter(keep)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// The request (`{"method", "params"}`, paths not yet mapped) that starts `target` on the remote as
/// `run`'s `params` start it here: held by `<holder>@<this host>`, never offloaded again
/// (`offload: "never"`), with the env `forward_env` keeps (`home`, `prefixes`: this side of
/// `[remote] paths`), and for a simulator target the kind and slim setting stored here (`choice`)
/// unless the run picks its own. `forwarded` says that its cwd may be missing there: a dir that git
/// ignores isn't copied.
fn forward_request(
    target: &Target,
    params: &Value,
    holder: &str,
    choice: &Value,
    home: &Path,
    prefixes: &[&str],
) -> Value {
    let env: HashMap<String, String> =
        serde_json::from_value(params["env"].clone()).unwrap_or_default();
    let mut forwarded = params.clone();
    *forwarded.at_mut("holder") = format!("{holder}@{}", hostname()).into();
    *forwarded.at_mut("env") = json!(forward_env(&env, home, prefixes));
    // They name a terminal and a run of this machine.
    *forwarded.at_mut("terminal") = Value::Null;
    *forwarded.at_mut("within") = Value::Null;
    *forwarded.at_mut("offload") = "never".into();
    *forwarded.at_mut("forwarded") = true.into();
    for key in ["device", "runtime", "slim"].into_iter().filter(|_| choice.is_object()) {
        if forwarded.at(key).is_null() {
            *forwarded.at_mut(key) = choice[key].clone();
        }
    }
    let method = if target.kind.as_str() == "exec" {
        "exec"
    } else {
        *forwarded.at_mut("target") = target.name.clone().into();
        "run"
    };
    json!({"method": method, "params": forwarded})
}

/// `text` with each path under a `paths` prefix (here → there; with `back`, there → here)
/// rewritten, the longest prefix first, matching whole path components only: `/a/b` rewrites `/a/b`
/// and `/a/b/c`, never `/a/bc` or `/x/a/b`.
pub(super) fn map_paths(text: &str, paths: &BTreeMap<String, String>, back: bool) -> String {
    let trim = |path: &str| path.trim_end_matches('/').to_owned();
    let mut pairs: Vec<(String, String)> = paths
        .iter()
        .map(|(from, to)| {
            if back {
                (trim(to), trim(from))
            } else {
                (trim(from), trim(to))
            }
        })
        .filter(|(from, _)| !from.is_empty())
        .collect();
    pairs.sort_by_key(|(from, _)| Reverse(from.len()));
    let name = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.');
    let (mut out, mut i) = (String::with_capacity(text.len()), 0);
    while let Some((before, rest)) = text.split_at_checked(i)
        && let Some(next) = rest.chars().next()
    {
        let starts = before.chars().next_back().is_none_or(|prev| !name(prev));
        let ends = |from: &str| {
            rest.get(from.len()..)
                .and_then(|after| after.chars().next())
                .is_none_or(|n| n == '/' || !name(n))
        };
        if let Some((from, to)) = pairs
            .iter()
            .find(|(from, _)| starts && rest.starts_with(from.as_str()) && ends(from))
        {
            out.push_str(to);
            i = i.saturating_add(from.len());
        } else {
            out.push(next);
            i = i.saturating_add(next.len_utf8());
        }
    }
    out
}

/// Where `remote`'s daemon answers here: the ssh forward's end in the state dir, or without a
/// `host`, its socket itself.
pub(super) fn remote_sock(daemon: &Shared, remote: &builds::Remote) -> PathBuf {
    match remote.host {
        Some(_) => daemon.dir.join("remote.sock"),
        None => PathBuf::from(&remote.socket),
    }
}

/// One request to the daemon at `sock`: its reply frame (`result`, `version`), its error with its
/// code, or an error when nothing answers. Coded errors only when the request surely didn't run
/// there: its daemon refused it, or nothing took the connection (`unreachable`). Otherwise (no
/// answer in time, EOF: the ssh forward accepts connections whether or not a daemon listens behind
/// it) it may have. While that daemon moves to another build it asks again, but for what an update
/// holds, which goes back to the queue here.
pub(super) async fn remote_call(
    sock: &Path,
    method: &str,
    params: &Value,
    limit: Duration,
) -> Result<Value> {
    let call = async {
        let mut asked = params.clone();
        let mut again = false;
        loop {
            let stream = match UnixStream::connect(sock).await {
                Ok(stream) => stream,
                Err(err) if again && err.kind() == ErrorKind::ConnectionRefused => {
                    time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                Err(err) => {
                    let why = format!("connecting to {}: {err}", sock.display());
                    return Err(coded("unreachable", why));
                }
            };
            let (reader, mut w) = stream.into_split();
            send(&mut w, &json!({"id": 1_i32, "method": method, "params": asked})).await?;
            let mut line = vec![];
            _ = BufReader::new(reader).read_until(b'\n', &mut line).await?;
            ensure!(!line.is_empty(), "its daemon doesn't answer");
            ensure!(line.ends_with(b"\n"), "its daemon's answer was cut off");
            let value: Value = serde_json::from_slice(&line)?;
            if let Some(resend) = value.at("resend").as_object()
                && !can_be_held(method, params)
            {
                for (key, changed) in resend {
                    *asked.at_mut(key) = changed.clone();
                }
                again = true;
                time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(coded(
                    error["code"].as_str().unwrap_or("error"),
                    error["message"].as_str().unwrap_or_default(),
                ));
            }
            return Ok(value);
        }
    };
    time::timeout(limit, call)
        .await
        .ok()
        .with_context(|| format!("no answer within {} ms", limit.as_millis()))?
}

/// Ids of the processes the remote daemon lists in `status`, its answer, of target `name` in `dir`
/// held by `holder` (all as named there), oldest first.
fn remote_procs(status: &Value, name: &str, dir: &str, holder: &str) -> Vec<String> {
    let ours =
        |proc: &&Value| proc["target"] == name && proc["dir"] == dir && proc["holder"] == holder;
    status
        .at("result")
        .at("processes")
        .as_array()
        .into_iter()
        .flatten()
        .filter(ours)
        .filter_map(|proc| proc["id"].as_str().map(String::from))
        .collect()
}

/// Stops remote process `rid`, `holder`'s run of `target` there, by its id, ended or not (which
/// releases a simulator it kept there); true once it runs there no more. Best effort: one out of
/// reach is logged in the daemon's log.
pub(super) async fn remote_stop(
    daemon: &Shared,
    remote: &builds::Remote,
    target: &Target,
    holder: &str,
    rid: &str,
) -> bool {
    let remote_holder = format!("{holder}@{}", hostname());
    let stopped = remote_call(
        &remote_sock(daemon, remote),
        "stop",
        &json!({"target": rid, "holder": remote_holder}),
        Duration::from_secs(5),
    )
    .await;
    match stopped {
        Err(err) if err.downcast_ref::<Coded>().is_some_and(|coded| coded.0 == "not_found") => true,
        Err(err) => {
            elog!("collie: couldn't stop {} on {}: {err:#}", target.name, remote.name());
            false
        }
        Ok(_) => true,
    }
}

type OffloadPlan = (Option<Value>, Option<String>, Option<String>);

/// What a run in `dir` copies to `remote`: `checkout`, the root of the git checkout `dir` is in.
/// Errors without one, and for one that isn't wholly under a `[remote.paths]` prefix.
fn copied_root(dir: &Path, checkout: Option<PathBuf>, remote: &builds::Remote) -> Result<PathBuf> {
    let root = checkout.ok_or_else(|| {
        coded(
            "bad_request",
            format!(
                "{} is in no git checkout, and only those are copied to {}: run it from inside one",
                dir.display(),
                remote.name()
            ),
        )
    })?;
    ensure!(
        remote.paths.keys().any(|prefix| root.starts_with(prefix)),
        coded(
            "bad_request",
            format!("its worktree {} is under no [remote] paths prefix", root.display())
        )
    );
    Ok(root)
}

/// Whether a run goes to the `[remote]`: the request that starts it there when it may
/// (`forward_request`; method `build` for a `build_only` one), the remote's name when it goes now
/// (this machine would queue it and the remote is idle, or `--remote`), and a warning for its log
/// when it would go but the remote takes no work, its project's `offload` can't be read or its dir
/// can't be copied (`copied_root`). Errors for `--remote` (`offload: "always"`) when it can't go.
pub(super) async fn offload_plan(
    daemon: &Shared,
    target: &Target,
    holder: &str,
    params: &Value,
    choice: &Value,
    build_only: bool,
) -> Result<OffloadPlan> {
    let always = params["offload"] == "always";
    let Some(remote) = builds::remote(&builds::config_path()) else {
        ensure!(!always, coded("unavailable", "--remote needs a [remote] in collie's config"));
        return Ok((None, None, None));
    };
    let mapped = remote.paths.keys().any(|prefix| target.dir.starts_with(prefix));
    let mut may = mapped && offloadable(target, params, choice, None);
    if may && !always && target.offload.is_none() {
        match eco::offload_of(&target.dir) {
            Ok(project) => may = offloadable(target, params, choice, project),
            Err(err) => {
                let why = err.to_string().lines().next().unwrap_or_default().to_owned();
                return Ok((None, None, Some(format!("collie: stays here: {why}"))));
            }
        }
    }
    if !may {
        ensure!(
            !always || mapped,
            coded(
                "bad_request",
                format!("{} is under no [remote] paths prefix", target.dir.display())
            )
        );
        ensure!(
            !always,
            coded(
                "bad_request",
                format!(
                    "{} runs here only: apps, servers, devices, --sim, --physical and what \
                    sets `offload = false` itself never go to {}",
                    target.name,
                    remote.name()
                )
            )
        );
        return Ok((None, None, None));
    }
    let dir = target.dir.clone();
    let checkout = task::spawn_blocking(move || toplevel(&dir)).await?;
    if let Err(err) = copied_root(&target.dir, checkout, &remote) {
        if always {
            return Err(err);
        }
        let queues = daemon.lock().slots.would_queue();
        return Ok((None, None, queues.then(|| format!("collie: stays here: {err}"))));
    }
    let prefixes: Vec<&str> = remote.paths.keys().map(String::as_str).collect();
    let mut forward = forward_request(target, params, holder, choice, &home(), &prefixes);
    if build_only {
        *forward.at_mut("method") = "build".into();
    }
    let (st, now, name) = (daemon.lock(), now_ms(), remote.name().to_owned());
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
pub(super) fn on_the_way(procs: &[Proc]) -> usize {
    procs
        .iter()
        .filter(|proc| proc.remote.as_ref().is_some_and(|twin| twin["id"].is_null()))
        .count()
}

/// Whether process `id` moved to the remote while it waited for a slot (`watch_remote`): its mirror
/// ends it, not `lifecycle`.
pub(super) fn moved(daemon: &Shared, id: &str) -> bool {
    daemon
        .lock()
        .procs
        .iter()
        .any(|proc| proc.id == id && proc.remote.as_ref().is_some_and(|twin| !twin["id"].is_null()))
}

/// Copies process `id`'s worktree to the remote and starts it there with its `forward` request; the
/// remote process's id once it exists there (then `remote.id` is set), else why not. When the
/// request may have started it there without an answer saying so (no answer in time, the connection
/// dropped), it adopts the process the remote's `status` then lists for it, if any. A process
/// stopped meanwhile gets `stopped`, and is stopped there too.
pub(super) async fn start_remote(daemon: &Shared, id: &str) -> Result<String> {
    let remote = builds::remote(&builds::config_path())
        .ok_or_else(|| coded("unavailable", "no [remote] in collie's config"))?;
    let stopped = || coded("stopped", format!("{id} was stopped while it moved"));
    let (target, holder, fwd) = {
        let st = daemon.lock();
        let proc = st.procs.iter().find(|proc| proc.id == id).ok_or_else(stopped)?;
        let got = (
            proc.spec.clone(),
            proc.holder.clone(),
            proc.forward.clone().context("it may not leave this machine")?,
        );
        drop(st);
        got
    };
    let dir = target.dir.clone();
    let checkout = task::spawn_blocking(move || toplevel(&dir)).await?;
    let root = copied_root(&target.dir, checkout, &remote)?;
    let dest = PathBuf::from(map_paths(&root.to_string_lossy(), &remote.paths, false));
    let prefixes: Vec<PathBuf> = remote.paths.values().map(PathBuf::from).collect();
    ensure!(
        safe_dir(&dest, Some(&prefixes)),
        "{} is no dir collie syncs over",
        dest.display()
    );
    let _working = Working::begin(daemon, "remote start", Some(&holder), Doing::Works);
    sync_for(daemon, &remote, &root, &dest, id).await?;
    ensure!(daemon.lock().procs.iter().any(|proc| proc.id == id), stopped());
    let req: Value = serde_json::from_str(&map_paths(&fwd.to_string(), &remote.paths, false))?;
    let sock = remote_sock(daemon, &remote);
    let (name, cwd, at) = (
        map_paths(&target.name, &remote.paths, false),
        map_paths(&target.dir.to_string_lossy(), &remote.paths, false),
        format!("{holder}@{}", hostname()),
    );
    // Its processes there before: an earlier run's, ended, is no proof this one started.
    // Unreachable: it can't start.
    let no_params = json!({});
    let status = || remote_call(&sock, "status", &no_params, Duration::from_secs(5));
    let listed = status().await?;
    if let Some(why) = refusal(remote.name(), VERSION, &listed) {
        bail!(coded("unavailable", format!("{}: {why}", remote.name())));
    }
    let before = remote_procs(&listed, &name, &cwd, &at);
    let answer = remote_call(
        &sock,
        req.at("method").as_str().unwrap_or_default(),
        req.at("params"),
        FORWARD_LIMIT,
    )
    .await;
    let said = answer
        .as_ref()
        .ok()
        .and_then(|reply| reply.at("result").at("id").as_str().map(String::from));
    let rid = match (said, answer) {
        (Some(rid), _) => rid,
        // Refused there: it never started.
        (None, Err(err)) if err.downcast_ref::<Coded>().is_some() => return Err(err),
        (None, failed) => {
            let why = failed
                .err()
                .map_or_else(|| "its reply names no process".into(), |err| format!("{err:#}"));
            let started = remote_procs(&status().await.unwrap_or_default(), &name, &cwd, &at)
                .into_iter()
                .rfind(|x| !before.contains(x));
            started.with_context(|| format!("{why}, and it doesn't run there"))?
        }
    };
    // Only now: a moving process must not count as moved before the remote has it.
    let here = daemon
        .lock()
        .procs
        .iter_mut()
        .find(|proc| proc.id == id)
        .map(|proc| proc.remote = Some(json!({"name": remote.name(), "id": rid})))
        .is_some();
    if !here {
        _ = remote_stop(daemon, &remote, &target, &holder, &rid).await;
        bail!(stopped());
    }
    daemon.changed();
    Ok(rid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::slots::Slot;
    use crate::daemon::testkit::*;
    use std::sync::{Arc, Mutex};
    use std::{env, fs, process};
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::UnixListener;
    use tokio::sync::Notify;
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
            profile: None,
        }
    }

    #[test]
    fn which_runs_may_go_to_the_remote() {
        let with = |mut target: Target, offload: Option<bool>| {
            target.offload = offload;
            target
        };
        let named = |n: &str| json!({"name": n});
        let exec = |name: &str| target("exec", name, "task");
        let physical = json!({"physical": "UDID", "head": false});
        let server = Target {
            needs_port: true,
            ..target("test", "test", "node")
        };
        let case = |target: Target, params: Value, want: bool, why: &'static str| {
            (target, params, Value::Null, want, why)
        };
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
            case(exec("test-x"), named("test-x"), true, "a named exec"),
            case(exec("lint"), named("lint"), true, "an exec of any name: lint"),
            case(exec("typecheck-web"), named("typecheck-web"), true, "typecheck-web"),
            case(exec("testing"), named("testing"), true, "testing"),
            case(exec("build"), named("build"), true, "build"),
            case(exec("cargo test"), json!({}), true, "an exec without a name"),
            case(exec("test-x"), json!({"offload": "never"}), false, "an exec with --local"),
            case(exec("cargo test"), json!({"offload": "always"}), true, "--remote"),
            case(exec("test-x"), json!({"name": "test-x", "simulator": true}), false, "--sim"),
            case(
                exec("test-x"),
                json!({"name": "test-x", "physical": "iPhone", "offload": "always"}),
                false,
                "--physical, even with --remote",
            ),
            case(target("task", "lint", "task"), json!({}), false, "a task, whatever its name"),
            case(target("task", "deploy", "task"), json!({}), false, "a task"),
            case(
                target("task", "deploy", "task"),
                json!({"offload": "always"}),
                true,
                "a task with --remote",
            ),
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
        for (target, params, choice, want, why) in table {
            assert_eq!(offloadable(&target, &params, &choice, None), want, "{why}");
        }
    }

    #[test]
    fn the_projects_switch_keeps_runs_here_unless_they_ask_to_go() {
        let with =
            |kind: &str, offload: Option<bool>| Target { offload, ..target(kind, "x", "task") };
        let (off, on) = (Some(false), Some(true));
        let (none, remote, local) =
            (json!({}), json!({"offload": "always"}), json!({"offload": "never"}));
        for kind in ["exec", "test", "build"] {
            for (offload, params, project, want, why) in [
                (None, &none, off, false, "the project keeps it here"),
                (None, &none, on, true, "the project's true"),
                (on, &none, off, true, "its own true wins"),
                (None, &remote, off, true, "--remote wins"),
                (on, &local, on, false, "--local wins over all"),
                (off, &none, on, false, "its own false wins"),
                (off, &remote, on, false, "its own false refuses --remote"),
            ] {
                let got = offloadable(&with(kind, offload), params, &Value::Null, project);
                assert_eq!(got, want, "{kind}: {why}");
            }
        }
        for (offload, params, want, why) in [
            (None, &none, false, "the project's true lets no task go"),
            (on, &none, true, "a task's own does"),
            (off, &remote, false, "its own false refuses --remote"),
        ] {
            let got = offloadable(&with("task", offload), params, &Value::Null, on);
            assert_eq!(got, want, "{why}");
        }
        let own_true = with("task", on);
        assert!(offloadable(&own_true, &none, &Value::Null, off), "over the project's false too");
        assert!(!offloadable(&with("app", on), &remote, &Value::Null, on), "an app never goes");
    }

    #[test]
    fn paths_map_both_ways_at_component_boundaries() {
        let paths: BTreeMap<String, String> = [
            ("/Users/jan/work", "/Users/jan/mirror"),
            ("/Users/jan/work/deep/", "/Volumes/x"),
        ]
        .into_iter()
        .map(|(from, to)| (from.into(), to.into()))
        .collect();
        let there = |path: &str| map_paths(path, &paths, false);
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
        assert_eq!(there("\u{2192} /Users/jan/work/\u{fc}"), "\u{2192} /Users/jan/mirror/\u{fc}");
        let here = |path: &str| map_paths(path, &paths, true);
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
            ("HC_TERMINAL_ID", "t7"),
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
        .map(|(key, value)| (key.into(), value.into()))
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
        let params = json!({
            "name": "test-x", "args": ["pwd"], "env": {"PATH": "/usr/bin", "K": "v"},
            "holder": "t:p1", "cwd": "/w", "offload": null, "terminal": "t7",
            "within": "job-1"
        });
        let req = forward_request(
            &target("exec", "test-x", "task"),
            &params,
            "t:p1",
            &Value::Null,
            Path::new("/Users/jan"),
            &[],
        );
        let forwarded = &req["params"];
        assert_eq!(req["method"], "exec");
        assert_eq!(
            (&forwarded["holder"], &forwarded["offload"], &forwarded["env"]),
            (&json!(format!("t:p1@{}", hostname())), &json!("never"), &json!({"K": "v"})),
            "{req}"
        );
        assert_eq!(forwarded["terminal"], Value::Null, "t7 is a terminal of this machine");
        assert_eq!(forwarded["within"], Value::Null, "job-1 is a run of this machine");
        assert_eq!(forwarded["forwarded"], true, "its cwd may be missing there");
        assert_eq!(
            (&forwarded["device"], &forwarded["runtime"]),
            (&Value::Null, &Value::Null),
            "no simulator for an exec"
        );
        let choice = json!({
            "device": "com.apple.D", "runtime": "com.apple.R", "slim": ["icloud"], "head": true
        });
        let test_req = forward_request(
            &target("test", "ListTests", "xcode"),
            &json!({"target": "x", "runtime": "26.5", "profile": "german"}),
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
        assert_eq!(test_q["profile"], "german", "read there from its copy of collie.toml");
        assert!(
            test_q["head"].is_null() && test_q["template"].is_null(),
            "headless, from an empty simulator: {test_req}"
        );
    }

    #[test]
    fn only_a_git_checkout_inside_a_mapped_folder_is_copied() {
        let remote = builds::Remote {
            host: Some("mini".into()),
            socket: String::new(),
            paths: BTreeMap::from([("/w/apps".into(), "/m".into())]),
        };
        for (dir, checkout, want, why) in [
            ("/w/apps", None, None, "a mapped folder that holds checkouts"),
            ("/w/apps/notes", None, None, "a plain folder in it"),
            ("/w/apps/one", Some("/w/apps/one"), Some("/w/apps/one"), "a checkout"),
            ("/w/apps/one/src", Some("/w/apps/one"), Some("/w/apps/one"), "a dir inside one"),
            ("/w/apps/one", Some("/w"), None, "a checkout around the mapped folder"),
            ("/w/apps/one", Some("/w/apps-old"), None, "a folder that only starts the same"),
        ] {
            let got = copied_root(Path::new(dir), checkout.map(PathBuf::from), &remote);
            assert_eq!(got.ok(), want.map(PathBuf::from), "{why}");
        }
        let refused = copied_root(Path::new("/w/apps"), None, &remote).unwrap_err();
        assert_eq!(refused.downcast_ref::<Coded>().unwrap().0, "bad_request");
        assert_eq!(
            refused.to_string(),
            "/w/apps is in no git checkout, and only those are copied to mini: run it from inside \
            one"
        );
    }

    #[tokio::test]
    async fn a_remote_that_updates_is_asked_again_but_not_to_run() {
        let sock = env::temp_dir().join(format!("collie-resend-{}.sock", process::id()));
        let refusal = json!({"id": 1_i32, "error": {"code": "unavailable", "message": "moving"},
            "resend": {"target": "a-1"}});
        let params = json!({"target": "a", "all": true});
        for method in ["tests", "run"] {
            let listener = UnixListener::bind(&sock).unwrap();
            let frames = [refusal.clone(), json!({"id": 1_i32, "result": "done"})];
            let serving = tokio::spawn(async move {
                let mut requests = vec![];
                for frame in frames {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (reader, mut writer) = stream.into_split();
                    let line = BufReader::new(reader).lines().next_line().await.unwrap().unwrap();
                    requests.push(serde_json::from_str::<Value>(&line).unwrap()["params"].take());
                    send(&mut writer, &frame).await.unwrap();
                }
                requests
            });
            let answer = remote_call(&sock, method, &params, Duration::from_secs(20)).await;
            drop(fs::remove_file(&sock));
            if method == "tests" {
                assert_eq!(answer.unwrap()["result"], "done");
                let requests = serving.await.unwrap();
                assert_eq!(requests[1], json!({"target": "a-1", "all": true}), "{requests:?}");
            } else {
                serving.abort();
                let err = answer.unwrap_err();
                let refused = err.downcast_ref::<Coded>().unwrap();
                assert_eq!(refused.0, "unavailable", "it goes back to the queue here");
            }
        }
    }

    #[tokio::test]
    async fn a_remote_answer_that_was_cut_off_is_no_answer() {
        let sock = env::temp_dir().join(format!("collie-cut-{}.sock", process::id()));
        let whole = json!({"id": 1_i32, "result": {"id": "web-1"}}).to_string();
        for (sent, why) in [
            ("", "its daemon doesn't answer"),
            (r#"{"id":1,"result":{"i"#, "its daemon's answer was cut off"),
            (&whole, "its daemon's answer was cut off"),
        ] {
            let listener = UnixListener::bind(&sock).unwrap();
            let serving = async {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                drop(BufReader::new(reader).lines().next_line().await.unwrap());
                writer.write_all(sent.as_bytes()).await.unwrap();
            };
            let limit = Duration::from_secs(20);
            let no_params = json!({});
            let (answer, ()) = tokio::join!(remote_call(&sock, "exec", &no_params, limit), serving);
            drop(fs::remove_file(&sock));
            let err = answer.unwrap_err();
            assert_eq!(err.to_string(), why, "{sent:?}");
            assert!(err.downcast_ref::<Coded>().is_none(), "it may have run there");
        }
    }

    #[tokio::test]
    async fn a_moving_process_waits_then_moves_or_goes_back_in_the_queue() {
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        daemon.lock().slots.running = vec!["busy".into()];
        let queue = |id: &'static str| {
            let mut proc = my_app(id, vec![], &Lease::default(), false);
            proc.forward = Some(json!({}));
            daemon.lock().procs.push(proc);
            let dd = Arc::clone(&daemon);
            tokio::spawn(async move { Slot::take(&dd, id).await.map(|slot| slot.1.clone()) })
        };
        let settle = async || {
            for _ in 0_i32..20_i32 {
                task::yield_now().await;
            }
        };
        let moving = |id: &str| {
            let mut st = daemon.lock();
            st.slots.queued.retain(|entry| entry != id);
            st.procs.iter_mut().find(|proc| proc.id == id).unwrap().remote =
                Some(json!({"name": "mini", "id": null}));
        };
        // Moving, then back: it waits while moving (a free slot or not), then takes the slot here.
        let queued_a = queue("a");
        settle().await;
        assert_eq!(daemon.lock().slots.queued, ["a"]);
        moving("a");
        daemon.lock().slots.running.clear();
        daemon.changed();
        settle().await;
        assert!(!queued_a.is_finished(), "a moving process never also starts here");
        {
            let mut st = daemon.lock();
            st.procs[0].remote = None;
            st.slots.put_back("a".into());
        }
        daemon.changed();
        assert_eq!(queued_a.await.unwrap().as_deref(), Some("a"));
        assert!(daemon.lock().procs[0].forward.is_none(), "and can no longer move");
        // Moving, then moved: it gives up its wait and `lifecycle` leaves it to the mirror.
        daemon.lock().slots.running = vec!["busy".into()];
        let queued_b = queue("b");
        settle().await;
        moving("b");
        daemon.changed();
        settle().await;
        assert!(!queued_b.is_finished());
        daemon.lock().procs.iter_mut().find(|proc| proc.id == "b").unwrap().remote =
            Some(json!({"name": "mini", "id": "b-9"}));
        daemon.changed();
        assert_eq!(queued_b.await.unwrap(), None);
        assert!(moved(&daemon, "b") && daemon.lock().slots.queued.is_empty());
    }
}
