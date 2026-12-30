use crate::harness::{Daemon, lines, work_repo};
use serde_json::Value;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;
use std::time::Instant;

#[test]
fn node_dev_reaches_port_open() {
    let daemon = Daemon::new("port-open");
    let (ok, run) = daemon.collie("t:p1", &["run", "dev"]);
    assert!(ok, "{run}");
    assert!(run["port"].as_u64().is_some(), "{run}");
    let (waited_ok, waited) =
        daemon.collie("t:p1", &["wait", "--until", "port-open", "--timeout", "15000", "dev"]);
    drop(daemon);
    assert!(waited_ok, "{waited}");
    assert_eq!(waited["state"], "running");
}

#[test]
fn second_holder_is_refused_unless_take() {
    let daemon = Daemon::new("held");
    let (ok, first) = daemon.collie("t:p1", &["run", "dev"]);
    assert!(ok, "{first}");
    let logs = || fs::read_dir(daemon.0.join("logs")).unwrap().count();
    let before = logs();
    let (err_ok, err) = daemon.collie("t:p2", &["run", "dev"]);
    assert!(!err_ok);
    assert_eq!(err["error"]["code"], "held", "{err}");
    assert_eq!(logs(), before, "a refused run leaves no log file");
    let (taken_ok, taken) = daemon.collie("t:p2", &["run", "dev", "--take"]);
    assert!(taken_ok, "{taken}");
    let (_, status) = daemon.collie("t:p2", &["status"]);
    drop(daemon);
    let holders: Vec<_> = status["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|proc| proc["holder"].as_str().unwrap())
        .collect();
    assert_eq!(holders, ["t:p2"]);
}

#[test]
fn prepare_runs_before_a_build_only_when_a_watched_path_changed() {
    let daemon = Daemon::new("prepare");
    let repo = daemon.0.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    // The generated "project" is a package.json: its script exists only once prepare has run.
    let prep = include_str!("../fixtures/prepare-collie.toml");
    fs::write(repo.join("collie.toml"), prep).unwrap();
    let run = || {
        let out = daemon.cmd("t:p1", &["run", "hi"]).current_dir(&repo).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let (ok, waited) =
            daemon.collie_in(&repo, &["wait", "--until", "exited", "--timeout", "10000", "hi"]);
        assert!(ok, "{waited}");
        fs::read_to_string(repo.join("generated.txt")).unwrap().lines().count()
    };
    assert_eq!(run(), 1, "a fresh checkout has no `hi` until prepare runs");
    assert_eq!(run(), 1, "nothing watched changed");
    thread::sleep(Duration::from_millis(20));
    fs::write(repo.join("src/new.swift"), "").unwrap();
    assert_eq!(run(), 2, "a file added under a watched dir");
    let out = daemon.cmd("t:p1", &["logs", "hi"]).current_dir(&repo).output().unwrap();
    drop(daemon);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("collie: prepare"),
        "logged with the build: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn a_match_that_the_prepare_command_adds_does_not_make_prepare_due_again() {
    let daemon = Daemon::new("prepare-adds");
    let repo = work_repo(&daemon, "prepare-adds", None);
    fs::write(
        repo.join("collie.toml"),
        "[prepare]\ncmd = \"echo gen >> generated.txt; mkdir -p App/Core; touch App/Core/a.gen\"\n\
        watch = [\"**/a.gen\"]\n[tasks.hi]\ncmd = \"true\"\n",
    )
    .unwrap();
    for run in ["a run that prepares", "a run with nothing new"] {
        let out = daemon
            .cmd("t:p1", &["run", "hi", "--wait"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "{run}: {out:?}");
        assert_eq!(fs::read_to_string(repo.join("generated.txt")).unwrap(), "gen\n", "{run}");
    }
    drop(daemon);
}

#[test]
fn a_run_warns_once_of_each_watch_entry_that_matches_nothing() {
    let daemon = Daemon::new("watch-warn");
    let repo = work_repo(&daemon, "watch-warn", None);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("collie.toml"),
        "[prepare]\ncmd = \"echo gen >> generated.txt\"\n\
        watch = [\"src\", \"s*\", \"Gone.swift\", \"Projects/*/Project.swift\"]\n\
        [tasks.hi]\ncmd = \"true\"\n",
    )
    .unwrap();
    let texts = ["Gone.swift", "Projects/*/Project.swift"].map(|entry| {
        let file = repo.join("collie.toml");
        format!("[prepare] in {}: watch entry \"{entry}\" matches nothing", file.display())
    });
    let start_in = |cwd: &Path, dir: &Path, args: &[&str]| {
        let out = daemon.cmd("t:p1", args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "a warning doesn't fail {args:?}: {out:?}");
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reply["dir"], *dir.to_string_lossy(), "stdout is the process alone: {reply}");
        let err = String::from_utf8(out.stderr).unwrap();
        let warnings = err.lines().map(|line| serde_json::from_str::<Value>(line).unwrap());
        warnings
            .map(|line| line["warning"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let start = |args: &[&str]| start_in(&repo, &repo, args);
    assert_eq!(start(&["run", "hi", "--wait"]), texts, "a run that prepares");
    assert_eq!(start(&["run", "hi", "--wait"]), texts, "a run that has nothing to prepare");
    let logs = daemon.cmd("t:p1", &["logs", "hi"]).current_dir(&repo).output().unwrap().stdout;
    assert_eq!(start(&["run", "hi"]), texts, "without --wait");
    assert_eq!(start(&["exec", "--name", "own", "--wait", "--", "true"]), [""; 0], "an exec");
    let (web, pages) = (repo.join("web"), repo.join("web/pages"));
    fs::create_dir_all(&pages).unwrap();
    fs::write(web.join("package.json"), "{\"scripts\": {\"lint\": \"true\"}}").unwrap();
    fs::write(pages.join("collie.toml"), "").unwrap();
    assert_eq!(
        start_in(&pages, &web, &["run", "lint"]),
        texts,
        "the collie.toml above the target's dir, not the one in the caller's"
    );
    let mut plain = Command::new(env!("CARGO_BIN_EXE_collie"));
    _ = plain
        .args(["run", "hi", "--wait"])
        .current_dir(&repo)
        .env("COLLIE_STATE_DIR", &daemon.0)
        .env("HERDR_SOCKET_PATH", daemon.0.join("no-herdr.sock"))
        .env("HERDR_PANE_ID", "t:p1");
    let out = plain.output().unwrap();
    let (nope_ok, nope) = daemon.collie_in(&repo, &["run", "nope"]);
    let prepared = fs::read_to_string(repo.join("generated.txt")).unwrap();
    drop(daemon);
    let logged = String::from_utf8(logs).unwrap();
    let records = logged.lines().map(|line| serde_json::from_str::<Value>(line).unwrap());
    let warned: Vec<_> = records
        .filter(|record| record["level"] == "warn")
        .map(|record| record["line"].as_str().unwrap().to_owned())
        .collect();
    let want = texts.each_ref().map(|text| format!("collie: {text}"));
    assert_eq!(warned, want, "once each in the run's log: {logged}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(err.lines().collect::<Vec<_>>(), texts.map(|text| format!("warning: {text}")));
    assert!(out.status.success() && out.stdout.starts_with(b"hi: ok"), "{:?}", out.stdout);
    assert_eq!(
        (nope_ok, &nope["error"]["code"]),
        (false, &"not_found".into()),
        "a refused run prints its error alone: {nope}"
    );
    assert_eq!(prepared, "gen\n", "an entry that matches nothing doesn't make prepare due");
}

#[test]
fn a_run_from_a_deleted_folder_starts_no_target_of_a_folder_above_it() {
    let daemon = Daemon::new("run-gone");
    let repo = work_repo(&daemon, "run-gone", None);
    fs::write(repo.join("collie.toml"), "[tasks.hi]\ncmd = \"true\"\n").unwrap();
    let (kept, gone) = (repo.join("kept"), repo.join("gone"));
    fs::create_dir_all(&kept).unwrap();
    let (kept_ok, from_kept) = daemon.collie_in(&kept, &["run", "hi", "--wait"]);
    let call = |method: &str, forwarded: bool| {
        let request = serde_json::json!({"id": 1_i32, "method": method, "params": {
            "cwd": gone, "target": "hi", "holder": "t:p1", "forwarded": forwarded
        }});
        let mut socket = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
        writeln!(socket, "{request}").unwrap();
        let mut line = String::new();
        _ = BufReader::new(socket).read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let refused = ["run", "build"].map(|method| call(method, false));
    let (_, status) = daemon.collie_in(&repo, &["status"]);
    let offloaded = call("run", true);
    drop(daemon);
    assert!(kept_ok, "a folder that exists still finds the target above it: {from_kept}");
    for reply in refused {
        assert_eq!(reply["error"]["code"], "not_found", "{reply}");
        assert_eq!(
            reply["error"]["message"],
            format!("{} no longer exists, so hi can't run there", gone.display())
        );
    }
    let ids: Vec<&Value> =
        status["processes"].as_array().unwrap().iter().map(|proc| &proc["id"]).collect();
    assert_eq!(ids, [&from_kept["id"]], "a refused run starts nothing: {status}");
    assert_eq!(
        offloaded["result"]["dir"],
        *repo.to_string_lossy(),
        "an offloaded run's folder may be missing where it goes: {offloaded}"
    );
}

#[test]
fn a_profile_runs_only_where_its_keys_apply() {
    let daemon = Daemon::new("profiles");
    let repo = work_repo(&daemon, "profiles", Some("node-app"));
    fs::write(
        repo.join("collie.toml"),
        "[profiles.german]\nlanguage = \"de\"\n[profiles.plain]\n",
    )
    .unwrap();
    let (targets_ok, targets) = daemon.collie_in(&repo, &["targets"]);
    assert!(targets_ok, "{targets}");
    let dev = targets["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|target| target["name"] == "dev");
    assert_eq!(dev.unwrap()["profiles"], serde_json::json!(["german", "plain"]), "{targets}");
    assert_eq!(dev.unwrap()["pinned"], false, "{targets}");
    let logs = || fs::read_dir(daemon.0.join("logs")).map_or(0, Iterator::count);
    let before = logs();
    let (german_ok, german) = daemon.collie_in(&repo, &["run", "dev", "--profile", "german"]);
    assert_eq!(
        (german_ok, &german["error"]["code"]),
        (false, &"bad_request".into()),
        "{german}"
    );
    let msg = german["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("language") && msg.contains("node"), "{german}");
    assert_eq!(logs(), before, "a refused run leaves no log file");
    let (nope_ok, nope) = daemon.collie_in(&repo, &["run", "dev", "--profile", "nope"]);
    assert_eq!((nope_ok, &nope["error"]["code"]), (false, &"not_found".into()), "{nope}");
    let (plain_ok, plain) = daemon.collie_in(&repo, &["run", "dev", "--profile", "plain"]);
    assert!(plain_ok, "an empty profile sets nothing a node target can't apply: {plain}");
    let (_, status) = daemon.collie_in(&repo, &["status"]);
    drop(daemon);
    assert_eq!(status["processes"][0]["profile"], "plain", "{status}");
}

#[test]
fn slimming_is_asked_for_a_simulator_only_and_needs_simslim() {
    let daemon = Daemon::new("slim");
    let code = |reply: &Value| reply["error"]["code"].clone();
    // The daemon, started by this first call, sees a PATH without simslim (xcrun is in /usr/bin).
    let out = daemon
        .cmd("t:p1", &["exec", "--sim", "--slim", "--name", "slim", "--", "true"])
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let err: Value = serde_json::from_slice(&out.stderr).unwrap_or_default();
    match code(&err).as_str() {
        Some("no_xcode" | "not_installed") => {
            eprintln!("skipped simslim_missing: no iOS runtime here");
        }
        _ => assert_eq!(code(&err), "simslim_missing", "{err}"),
    }
    let clap_out = daemon.cmd("t:p1", &["run", "dev", "--slim", "--stock"]).output().unwrap();
    assert!(
        !clap_out.status.success()
            && String::from_utf8_lossy(&clap_out.stderr).contains("cannot be used with"),
        "a clap error"
    );
    let (physical_ok, physical_err) =
        daemon.collie("t:p1", &["exec", "--physical", "x", "--slim", "--", "true"]);
    assert_eq!(
        (physical_ok, code(&physical_err)),
        (false, "bad_request".into()),
        "{physical_err}"
    );
    let (set_ok, set_err) = daemon.collie("t:p1", &["sims", "set", "dev", "--slim", "on"]);
    drop(daemon);
    assert_eq!(
        (set_ok, code(&set_err)),
        (false, "bad_request".into()),
        "dev runs on no simulator: {set_err}"
    );
}

#[test]
fn a_destination_is_asked_for_and_only_for_commands() {
    let daemon = Daemon::new("dest");
    let code = |value: &Value| value["error"]["code"].clone();
    let (ok, err) = daemon.collie("t:p1", &["exec", "--", "echo", "{udid}"]);
    assert_eq!((ok, code(&err)), (false, "bad_request".into()), "{{udid}} without --sim: {err}");
    let (physical_ok, physical_err) =
        daemon.collie("t:p1", &["exec", "--physical", "no-such-device", "--", "true"]);
    assert_eq!(
        (physical_ok, code(&physical_err)),
        (
            false,
            if cfg!(target_os = "macos") {
                "not_found"
            } else {
                "no_xcode"
            }
            .into()
        ),
        "{physical_err}"
    );
    let (sim_ok, sim_err) = daemon.collie_in(
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cargo-tests")),
        &["run", "--sim", "cargo test"],
    );
    drop(daemon);
    assert_eq!((sim_ok, code(&sim_err)), (false, "bad_request".into()), "{sim_err}");
}

#[test]
fn a_build_only_run_builds_without_dibs_and_ends_exited() {
    let daemon = Daemon::new("build-only");
    let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cargo-ws"));
    let run = |args: &[&str]| {
        let out = daemon
            .cmd("t:p1", args)
            .current_dir(dir)
            .env("CARGO_TARGET_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/target/fixtures"))
            .output()
            .unwrap();
        let text = if out.status.success() { out.stdout } else { out.stderr };
        (
            out.status.success(),
            serde_json::from_slice::<Value>(&text).unwrap_or(Value::Null),
        )
    };
    let (ok, started) = run(&["run", "--build-only", "alpha"]);
    assert!(ok, "{started}");
    let (ended_ok, ended) = run(&["wait", "--timeout", "120000", "alpha"]);
    let lint_out = daemon
        .cmd("t:p1", &["run", "--build-only", "--wait", "lint"])
        .current_dir(dir)
        .output();
    let lint = lint_out.unwrap();
    drop(daemon);
    let task: Value = serde_json::from_slice(&lint.stdout).unwrap_or_default();
    assert!(ended_ok, "{ended}");
    assert_eq!(
        (
            &ended["state"],
            &ended["scope"],
            &ended["stage"],
            &ended["port"],
            &ended["leases"]
        ),
        (
            &"exited".into(),
            &"build-only".into(),
            &"built".into(),
            &Value::Null,
            &serde_json::json!([])
        ),
        "no port though alpha needs one: {ended}"
    );
    assert_eq!(
        (lint.status.code(), &task["state"]),
        (Some(1_i32), &"crashed".into()),
        "a task has no build, and --wait --json prints the process: {task}"
    );
}

#[test]
fn exec_runs_in_the_callers_dir_and_env_and_ends_with_its_code() {
    let daemon = Daemon::new("exec");
    let out = daemon
        .cmd(
            "t:p1",
            &[
                "exec",
                "--name",
                "env",
                "--",
                "sh",
                "-c",
                "echo \"$(pwd -P) $COLLIE_PROBE\"; exit 3",
            ],
        )
        .env("COLLIE_PROBE", "from-caller")
        .output()
        .unwrap();
    let started: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        (&started["target"], &started["kind"], &started["ended_at"]),
        (&"env".into(), &"exec".into(), &Value::Null)
    );
    // A second name in the same dir runs alongside; the default name is the command's first two
    // words.
    let (ok, other) = daemon.collie("t:p2", &["exec", "--", "sleep", "0.2"]);
    assert!(ok, "{other}");
    assert_eq!(other["target"], "sleep 0.2");
    let (ended_ok, ended) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "15000", "env"]);
    assert!(ended_ok, "{ended}");
    assert_eq!((&ended["state"], &ended["code"]), (&"crashed".into(), &3_i32.into()), "{ended}");
    assert!(
        ended["ended_at"].as_u64().unwrap() >= ended["since"].as_u64().unwrap(),
        "{ended}"
    );
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/node-app");
    assert_eq!(lines(&daemon, "env"), [format!("{dir} from-caller")]);
    let (done_ok, done) = daemon.collie(
        "t:p2",
        &[
            "wait",
            "--until",
            "exited",
            "--timeout",
            "15000",
            "sleep 0.2",
        ],
    );
    assert_eq!(
        (done_ok, &done["state"], &done["code"]),
        (true, &"exited".into(), &0_i32.into()),
        "{done}"
    );
    let (err_ok, err) = daemon.collie("t:p1", &["exec", "--name", "sleep 0.2", "--", "true"]);
    drop(daemon);
    assert!(err_ok, "an ended process holds nothing: {err}");
}

#[test]
fn an_exec_past_its_kill_limit_ends_timed_out() {
    let daemon = Daemon::new("timeout");
    let t0 = Instant::now();
    // Ignores the TERM, so it lives on through kill_group's 3 s grace until the KILL.
    let (ok, started) = daemon.collie(
        "t:p1",
        &[
            "exec",
            "--timeout",
            "300",
            "--name",
            "hang",
            "--",
            "sh",
            "-c",
            "trap '' TERM; sleep 30",
        ],
    );
    assert!(ok, "{started}");
    // wait's own --timeout only bounds the waiting; the kill limit ends the process.
    let (ended_ok, ended) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "10000", "hang"]);
    assert!(ended_ok, "{ended}");
    assert!(t0.elapsed() < Duration::from_secs(6), "{:?}", t0.elapsed());
    // `exited` returns only once it is really gone: ended_at set, killed by the KILL after the
    // ignored TERM.
    assert_eq!(
        (&ended["state"], &ended["signal"], &ended["pid"]),
        (&"timed-out".into(), &9_i32.into(), &Value::Null),
        "{ended}"
    );
    assert!(
        ended["ended_at"].as_u64().unwrap() - ended["since"].as_u64().unwrap() >= 3000,
        "{ended}"
    );
    let (err_ok, err) =
        daemon.collie("t:p1", &["wait", "--until", "crashed", "--timeout", "1000", "hang"]);
    assert_eq!(
        (err_ok, &err["error"]["code"]),
        (false, &"ended".into()),
        "timed-out is no crash: {err}"
    );
    assert!(lines(&daemon, "hang").iter().any(|line| {
        line.starts_with("collie: killed: its run phase outlived its kill limit of 300 ms")
    }));
    drop(daemon);
}

#[test]
fn run_args_reach_the_script_and_an_app_refuses_them() {
    let daemon = Daemon::new("run-args");
    let (ok, run) = daemon.collie("t:p1", &["run", "lint", "--", "--fix", "a b"]);
    assert!(ok, "{run}");
    drop(daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "30000", "lint"]));
    assert!(
        lines(&daemon, "lint").contains(&"lint ok --fix a b".into()),
        "{:?}",
        lines(&daemon, "lint")
    );
    let xcode = daemon
        .cmd("t:p1", &["run", "My App", "--", "-x"])
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/xcode-ws"))
        .output()
        .unwrap();
    drop(daemon);
    let err: Value = serde_json::from_slice(&xcode.stderr).unwrap();
    assert_eq!(err["error"]["code"], "bad_request", "{err}");
}
