use super::methods::send;
use super::remote_copy::{safe_dir, sync};
use super::{At as _, Coded, D, Proc, VERSION, coded, home, now_ms, worktree};
use crate::builds;
use crate::eco::Target;
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::UnixStream;

/// How long a forwarded `run`/`exec` may take to answer: the remote creates (and maybe slims) a
/// simulator first.
const FORWARD_LIMIT: Duration = Duration::from_secs(600);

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
    *q.at_mut("holder") = format!("{holder}@{}", hostname()).into();
    *q.at_mut("env") = json!(forward_env(&env, home, prefixes));
    *q.at_mut("offload") = "never".into();
    for k in ["device", "runtime", "slim"].into_iter().filter(|_| choice.is_object()) {
        if q.at(k).is_null() {
            *q.at_mut(k) = choice[k].clone();
        }
    }
    let method = if t.kind.as_str() == "exec" {
        "exec"
    } else {
        *q.at_mut("target") = t.name.clone().into();
        "run"
    };
    json!({"method": method, "params": q})
}

/// `text` with each path under a `paths` prefix (here → there; with `back`, there → here)
/// rewritten, the longest prefix first, matching whole path components only: `/a/b` rewrites `/a/b`
/// and `/a/b/c`, never `/a/bc` or `/x/a/b`.
pub(super) fn map_paths(
    text: &str,
    paths: &std::collections::BTreeMap<String, String>,
    back: bool,
) -> String {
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
            i = i.saturating_add(from.len());
        } else {
            out.push(c);
            i = i.saturating_add(c.len_utf8());
        }
    }
    out
}

/// Where `r`'s daemon answers here: the ssh forward's end in the state dir, or without a `host`,
/// its socket itself.
pub(super) fn remote_sock(d: &D, r: &builds::Remote) -> PathBuf {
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
pub(super) async fn remote_call(
    sock: &Path,
    method: &str,
    params: &Value,
    limit: Duration,
) -> Result<Value> {
    let call = async {
        let s = UnixStream::connect(sock)
            .await
            .map_err(|e| coded("unreachable", format!("connecting to {}: {e}", sock.display())))?;
        let (r, mut w) = s.into_split();
        send(&mut w, &json!({"id": 1_i32, "method": method, "params": params})).await?;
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
    Ok(v.at("result")
        .at("processes")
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
    match stopped {
        Err(e) if e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "not_found") => {}
        Err(e) => elog!("collie: couldn't stop {} on {}: {e:#}", t.name, r.name()),
        Ok(_) => {}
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
        *forward.at_mut("method") = "build".into();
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
pub(super) fn on_the_way(procs: &[Proc]) -> usize {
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
        req.at("method").as_str().unwrap_or_default(),
        req.at("params"),
        FORWARD_LIMIT,
    )
    .await;
    let said = answer
        .as_ref()
        .ok()
        .and_then(|v| v.at("result").at("id").as_str().map(String::from));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::slots::Slot;
    use crate::daemon::testkit::*;
    use std::sync::{Arc, Mutex};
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
            for _ in 0_i32..20_i32 {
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
