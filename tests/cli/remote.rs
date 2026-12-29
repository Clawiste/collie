use crate::harness::{Daemon, lines, until, work_repo};
use serde_json::Value;
use std::fs;
use std::thread;
use std::time::Duration;

fn status(daemon: &Daemon) -> Value {
    daemon.collie("t:p0", &["status"]).1
}

/// `target`'s newest process in a `status`, or null.
fn proc_of(status: &Value, target: &str) -> Value {
    status["processes"]
        .as_array()
        .and_then(|ps| ps.iter().rfind(|proc| proc["target"] == target))
        .cloned()
        .unwrap_or_default()
}

/// A "laptop" daemon A and a "mini" daemon B on this machine, one build slot each; A's `[remote]`
/// is B, with `<A>/work` here being `<B>/mirror` there. Returns once A has read B's slots.
fn pair(name: &str) -> (Daemon, Daemon) {
    let laptop = Daemon::new(&format!("{name}-a"));
    let mini = Daemon::beside(&format!("{name}-b"));
    fs::write(mini.0.join("config.toml"), "[builds]\nmax = 1\n").unwrap();
    let sock = mini.0.join("collie.sock");
    // A daemon sees real paths; the socket keeps the short link a deep checkout needs.
    let work = fs::canonicalize(&laptop.0).unwrap().join("work");
    let mirror = fs::canonicalize(&mini.0).unwrap().join("mirror");
    let cfg = format!(
        "[builds]\nmax = 1\n\n\
        [remote]\nsocket = {sock:?}\n\n\
        [remote.paths]\n{work:?} = {mirror:?}\n"
    );
    fs::write(laptop.0.join("config.toml"), cfg).unwrap();
    let (ok, reply) = mini.collie("t:b", &["status"]);
    assert!(ok, "B starts: {reply}");
    until("A reads B's slots", || {
        let reading = &status(&laptop)["builds"]["remote"];
        reading["error"].is_null() && reading["cap"] == 1_i32
    });
    (laptop, mini)
}

#[test]
fn a_run_without_a_slot_here_runs_on_the_remote_and_reports_back() {
    let (laptop, mini) = pair("offload");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    let (ok, reply) = run(&["exec", "--name", "hold", "--", "sleep", "60"]);
    assert!(ok, "{reply}");
    // The remote's own state dir: the forwarded env drops this machine's.
    let (offloaded_ok, offloaded) = run(&[
        "exec",
        "--name",
        "test-x",
        "--",
        "sh",
        "-c",
        "pwd; echo \"$COLLIE_STATE_DIR\"",
    ]);
    assert!(offloaded_ok, "{offloaded}");
    assert_eq!(offloaded["remote"]["name"], "remote", "{offloaded}");
    let rid = offloaded["remote"]["id"].as_str().expect("a remote process id").to_owned();
    let (ended_ok, ended) = run(&["wait", "--until", "exited", "--timeout", "20000", "test-x"]);
    assert_eq!(
        (ended_ok, &ended["state"], &ended["code"]),
        (true, &"exited".into(), &0_i32.into()),
        "{ended}"
    );
    let there = &mini.collie("t:p0", &["history", "--all", "test-x"]).1["runs"][0];
    let copy = fs::canonicalize(mini.0.join("mirror/proj")).unwrap();
    assert_eq!(
        (&there["id"], &there["dir"]),
        (&rid.as_str().into(), &copy.to_str().unwrap().into()),
        "{there}"
    );
    assert!(
        there["holder"].as_str().unwrap().starts_with("t:p1@"),
        "held by A's holder at A's host: {there}"
    );
    let out = lines(&laptop, ended["id"].as_str().unwrap());
    assert!(
        out.contains(&repo.display().to_string()),
        "B's path mapped back to A's: {out:?}"
    );
    assert!(out.contains(&mini.0.display().to_string()), "it ran on B: {out:?}");
    let (_, history) = run(&["history", "test-x"]);
    assert_eq!(history["runs"][0]["remote"]["id"], rid.as_str(), "{history}");

    // Live: A shows B's slot taken; a stop here stops it there.
    let (live_ok, live) = run(&["exec", "--name", "test-z", "--", "sleep", "60"]);
    assert!(live_ok && live["remote"]["id"].is_string(), "{live}");
    until("B runs test-z", || proc_of(&status(&mini), "test-z")["state"] == "running");
    until("A sees B's slot taken", || {
        status(&laptop)["builds"]["remote"]["running"] == 1_i32
    });
    assert!(run(&["stop", "test-z"]).0);
    until("B stopped test-z", || proc_of(&status(&mini), "test-z").is_null());
    until("A sees B's slot free", || {
        status(&laptop)["builds"]["remote"]["running"] == 0_i32
    });

    // --local waits here although B is free; --remote goes there although a slot here is free.
    let (local_ok, local) = run(&["exec", "--local", "--name", "test-l", "--", "true"]);
    assert!(local_ok && local["remote"].is_null(), "{local}");
    until("test-l queues here", || {
        proc_of(&status(&laptop), "test-l")["awaits_slot"] == true
    });
    assert!(run(&["stop", "hold"]).0);
    let (local_ended_ok, local_ended) =
        run(&["wait", "--until", "exited", "--timeout", "15000", "test-l"]);
    assert!(local_ended_ok && local_ended["remote"].is_null(), "{local_ended}");
    let (anything_ok, anything) = run(&["exec", "--remote", "--name", "anything", "--", "true"]);
    assert!(anything_ok && anything["remote"]["id"].is_string(), "{anything}");
}

#[test]
fn an_offloaded_cargo_test_reports_its_tests_here_unless_kept_here() {
    let (laptop, _b) = pair("offload-tests");
    let repo = work_repo(&laptop, "cargo", Some("cargo-tests"));
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "300"]).0);
    let (ok, reply) = run(&["run", "cargo test"]);
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    let (ended_ok, ended) = run(&[
        "wait",
        "--until",
        "exited",
        "--timeout",
        "180000",
        "cargo test",
    ]);
    assert!(ended_ok, "{ended}");
    let totals = &ended["tests"];
    assert_eq!(
        (&totals["passed"], &totals["failed"], &totals["skipped"]),
        (&1_i32.into(), &1_i32.into(), &1_i32.into()),
        "{ended}"
    );
    let (tests_ok, tests) = run(&["tests", "cargo test"]);
    assert!(tests_ok, "{tests}");
    assert_eq!(tests["tests"].as_array().map(Vec::len), Some(3), "{tests}");
    fs::write(repo.join("collie.toml"), "[targets.\"cargo test\"]\noffload = false\n").unwrap();
    let (kept_ok, kept) = run(&["run", "cargo test"]);
    assert!(kept_ok && kept["remote"].is_null(), "{kept}");
    until("it queues here", || {
        proc_of(&status(&laptop), "cargo test")["awaits_slot"] == true
    });
}

#[test]
fn a_queued_process_moves_to_the_remote_once_it_frees_up() {
    let (laptop, mini) = pair("reroute");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    let (ok, reply) = mini.collie_in(&mini.0, &["exec", "--name", "busy", "--", "sleep", "60"]);
    assert!(ok, "{reply}");
    until("A sees B busy", || status(&laptop)["builds"]["remote"]["running"] == 1_i32);
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "60"]).0);
    let (test_y_ok, test_y) = run(&[
        "exec",
        "--name",
        "test-y",
        "--",
        "sh",
        "-c",
        "echo \"$COLLIE_STATE_DIR\"",
    ]);
    assert!(
        test_y_ok && test_y["remote"].is_null(),
        "B is busy too: it queues here: {test_y}"
    );
    until("test-y queues here", || {
        proc_of(&status(&laptop), "test-y")["awaits_slot"] == true
    });
    assert!(mini.collie_in(&mini.0, &["stop", "busy"]).0);
    let (ended_ok, ended) = run(&["wait", "--until", "exited", "--timeout", "20000", "test-y"]);
    assert_eq!((ended_ok, &ended["state"]), (true, &"exited".into()), "{ended}");
    assert!(ended["remote"]["id"].is_string(), "{ended}");
    let out = lines(&laptop, ended["id"].as_str().unwrap());
    let at = out
        .iter()
        .position(|line| line.starts_with("collie: moved to remote"))
        .unwrap_or_else(|| panic!("a moved record: {out:?}"));
    assert!(out[at..].contains(&mini.0.display().to_string()), "it ran on B: {out:?}");
    assert!(!out.contains(&laptop.0.display().to_string()), "and never here: {out:?}");
}

#[test]
fn a_build_held_for_a_busy_machine_goes_to_the_remote() {
    let (laptop, _mini) = pair("held-away");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    let config = laptop.0.join("config.toml");
    let cfg = fs::read_to_string(&config).unwrap();
    // Any load at all is over 0%.
    fs::write(&config, cfg.replace("max = 1", "max = 2\nmachine_cpu = 0")).unwrap();
    // A raised `max` lifts the cap only after 30 s of calm, a new daemon starts at it.
    assert!(run(&["daemon", "stop"]).0);
    until("A counts as short of CPU", || {
        let builds = &status(&laptop)["builds"];
        builds["cap"] == 2_i32
            && builds["short_of"].as_str().is_some_and(|what| what.starts_with("CPU"))
    });
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "60"]).0);
    until("hold runs here", || {
        status(&laptop)["builds"]["running"].as_array().map_or(0, Vec::len) == 1
    });
    let (ok, away) = run(&["exec", "--name", "test-h", "--", "true"]);
    assert!(ok && away["remote"]["id"].is_string(), "1 of 2 slots here taken: {away}");
    let out = lines(&laptop, away["id"].as_str().unwrap());
    assert!(
        out.iter()
            .any(|line| line.starts_with("collie: runs on remote (this machine is short of CPU")),
        "{out:?}"
    );
}

#[test]
fn without_the_remote_runs_stay_here_and_say_why() {
    let (laptop, mini) = pair("fallback");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    assert!(mini.collie("t:p0", &["daemon", "stop"]).0);
    until("A notices B is gone", || {
        status(&laptop)["builds"]["remote"]["error"]
            .as_str()
            .is_some_and(|err| err.starts_with("unreachable"))
    });
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "60"]).0);
    let (ok, reply) = run(&["exec", "--name", "test-f", "--", "true"]);
    assert!(ok && reply["remote"].is_null(), "{reply}");
    until("test-f queues here", || {
        proc_of(&status(&laptop), "test-f")["awaits_slot"] == true
    });
    let id = reply["id"].as_str().unwrap();
    assert!(
        lines(&laptop, id)
            .iter()
            .any(|line| line.contains("takes no work now (unreachable")),
        "{:?}",
        lines(&laptop, id)
    );
    let (err_ok, err) = run(&["exec", "--remote", "--name", "test-g", "--", "true"]);
    assert_eq!((err_ok, &err["error"]["code"]), (false, &"unavailable".into()), "{err}");
}

#[test]
fn a_run_the_remote_refuses_runs_here_with_the_reason() {
    let (laptop, mini) = pair("refused");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    // Someone's own files where the copy would go: no copy of collie's, so it never syncs over
    // them.
    let theirs = mini.0.join("mirror/proj");
    fs::create_dir_all(&theirs).unwrap();
    fs::write(theirs.join("notes.txt"), "mine").unwrap();
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "60"]).0);
    let (ok, reply) = run(&["exec", "--name", "test-r", "--", "true"]);
    assert!(ok && reply["remote"].is_null(), "{reply}");
    let out = lines(&laptop, reply["id"].as_str().unwrap());
    assert!(
        out.iter().any(|line| line.starts_with("collie: couldn't run on remote")
            && line.contains("no copy of collie's")
            && line.ends_with("runs here")),
        "{out:?}"
    );
    // It stays here, although B is idle: it doesn't try again every sample.
    until("test-r queues here", || {
        proc_of(&status(&laptop), "test-r")["awaits_slot"] == true
    });
    thread::sleep(Duration::from_secs(6));
    assert!(proc_of(&status(&laptop), "test-r")["remote"].is_null());
    assert!(run(&["stop", "hold"]).0);
    let (ended_ok, ended) = run(&["wait", "--until", "exited", "--timeout", "15000", "test-r"]);
    assert!(ended_ok && ended["code"] == 0_i32 && ended["remote"].is_null(), "{ended}");
    assert_eq!(fs::read_dir(&theirs).unwrap().count(), 1, "their dir is as it was");
}

#[test]
fn stopping_the_daemon_here_stops_its_runs_on_the_remote() {
    let (laptop, mini) = pair("stop-daemon");
    let repo = work_repo(&laptop, "proj", None);
    let (ok, reply) = laptop.collie_in(
        &repo,
        &[
            "exec",
            "--remote",
            "--name",
            "test-long",
            "--",
            "sleep",
            "300",
        ],
    );
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    until("B runs test-long", || {
        proc_of(&status(&mini), "test-long")["state"] == "running"
    });
    assert!(laptop.collie("t:p0", &["daemon", "stop"]).0);
    until("B stopped test-long", || proc_of(&status(&mini), "test-long").is_null());
    let there = &mini.collie("t:p0", &["history", "--all", "test-long"]).1["runs"][0];
    assert_eq!(there["state"], "stopped", "stopped, not ended on its own: {there}");
}

#[test]
fn a_run_stopped_on_the_remote_ends_stopped_here_without_problems() {
    let (laptop, mini) = pair("stopped-there");
    let repo = work_repo(&laptop, "proj", None);
    fs::write(repo.join("collie.toml"), "[tasks.test-long]\ncmd = \"sleep 300\"\n").unwrap();
    let (ok, reply) = laptop.collie_in(&repo, &["run", "--remote", "test-long"]);
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    until("B runs test-long", || {
        proc_of(&status(&mini), "test-long")["state"] == "running"
    });
    assert!(mini.collie_in(&mini.0.join("mirror/proj"), &["stop", "test-long"]).0);
    let (ended_ok, ended) = laptop.collie_in(
        &repo,
        &[
            "wait",
            "--until",
            "exited",
            "--timeout",
            "20000",
            "test-long",
        ],
    );
    assert_eq!(
        (ended_ok, &ended["state"], &ended["problems"]),
        (true, &"stopped".into(), &Value::Null),
        "{ended}"
    );
}

#[test]
fn an_offloaded_run_prepares_on_the_remote_when_a_wildcards_matches_change() {
    use std::fs::File;
    use std::time::UNIX_EPOCH;

    let (laptop, mini) = pair("prepare-away");
    let repo = work_repo(&laptop, "proj", None);
    let add = |module: &str| {
        let dir = repo.join("Projects").join(module);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Project.swift"), "").unwrap();
    };
    add("Cart");
    // It logs the state dir of the daemon that runs it: the forwarded env drops this machine's.
    fs::write(
        repo.join("collie.toml"),
        "[prepare]\ncmd = 'echo \"$COLLIE_STATE_DIR\"'\n\
        watch = [\"Projects/*/Project.swift\", \"Gone.swift\"]\n\
        [tasks.hi]\ncmd = \"true\"\n",
    )
    .unwrap();
    let warning = format!(
        "[prepare] in {}: watch entry \"Gone.swift\" matches nothing",
        repo.join("collie.toml").display()
    );
    let prepares_there = || {
        let args = ["run", "--remote", "hi", "--wait"];
        let out = laptop.cmd("t:p1", &args).current_dir(&repo).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let ended: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(ended["remote"]["id"].is_string(), "it ran on B: {ended}");
        let err: Value = serde_json::from_slice(&out.stderr).expect("one warning on stderr");
        assert_eq!(err["warning"], *warning, "warned here, with A's path");
        let log = lines(&laptop, ended["id"].as_str().unwrap());
        let count = |text: &str| log.iter().filter(|line| *line == text).count();
        assert_eq!(count(&format!("collie: {warning}")), 1, "warned in the log here: {log:?}");
        let there = count(&mini.0.display().to_string());
        let begun = log.iter().filter(|line| line.starts_with("collie: prepare: ")).count();
        assert_eq!(begun, there, "each prepare ran on B: {log:?}");
        there
    };
    assert_eq!(prepares_there(), 1, "never prepared there");
    assert_eq!(prepares_there(), 0, "nothing changed");
    add("Shop");
    let shop = "Projects/Shop/Project.swift";
    File::open(repo.join(shop)).unwrap().set_modified(UNIX_EPOCH).unwrap();
    assert_eq!(prepares_there(), 1, "a new match with an old modification time");
    let copy = mini.0.join("mirror/proj");
    let copied = fs::metadata(copy.join(shop)).unwrap().modified().unwrap();
    assert_eq!(copied, UNIX_EPOCH, "B's copy of the new match is as old as A's");
    assert_eq!(prepares_there(), 0, "nothing changed since the new match");
    fs::remove_dir_all(repo.join("Projects/Cart")).unwrap();
    assert_eq!(prepares_there(), 1, "a removed match");
    assert!(!copy.join("Projects/Cart/Project.swift").exists(), "removed from B's copy too");
    assert!(!laptop.0.join("prepared.json").exists(), "A never prepared");
}

#[test]
fn a_worktree_removed_here_is_deleted_on_the_remote_unless_something_runs_there() {
    let (laptop, mini) = pair("cleanup");
    let (gone, busy) = (work_repo(&laptop, "gone", None), work_repo(&laptop, "busy", None));
    let (ok, reply) =
        laptop.collie_in(&gone, &["exec", "--remote", "--name", "test-a", "--", "true"]);
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    let (waited_ok, waited) =
        laptop.collie_in(&gone, &["wait", "--until", "exited", "--timeout", "20000", "test-a"]);
    assert!(waited_ok, "{waited}");
    let (test_b_ok, test_b) =
        laptop.collie_in(&busy, &["exec", "--remote", "--name", "test-b", "--", "sleep", "60"]);
    assert!(test_b_ok && test_b["remote"]["id"].is_string(), "{test_b}");
    let ledger = || fs::read_to_string(laptop.0.join("remote.json")).unwrap_or_default();
    assert!(
        ledger().contains(gone.to_str().unwrap()) && ledger().contains(busy.to_str().unwrap()),
        "{}",
        ledger()
    );
    assert!(mini.0.join("mirror/gone").is_dir() && mini.0.join("mirror/busy").is_dir());
    fs::remove_dir_all(&gone).unwrap();
    fs::remove_dir_all(&busy).unwrap();
    until("B's copy is deleted", || !mini.0.join("mirror/gone").exists());
    until("the ledger forgets it", || !ledger().contains(gone.to_str().unwrap()));
    // Two samples more: test-b still runs in its copy.
    thread::sleep(Duration::from_secs(11));
    assert!(
        mini.0.join("mirror/busy").is_dir() && ledger().contains(busy.to_str().unwrap()),
        "{}",
        ledger()
    );
}
