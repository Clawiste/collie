use crate::harness::{Daemon, lines, until, work_repo};
use serde_json::Value;
use std::time::Duration;

fn status(d: &Daemon) -> Value {
    d.collie("t:p0", &["status"]).1
}

/// `target`'s newest process in a `status`, or null.
fn proc_of(status: &Value, target: &str) -> Value {
    status["processes"]
        .as_array()
        .and_then(|ps| ps.iter().rfind(|p| p["target"] == target))
        .cloned()
        .unwrap_or_default()
}

/// A "laptop" daemon A and a "mini" daemon B on this machine, one build slot each; A's `[remote]`
/// is B, with `<A>/work` here being `<B>/mirror` there. Returns once A has read B's slots.
fn pair(name: &str) -> (Daemon, Daemon) {
    let a = Daemon::new(&format!("{name}-a"));
    let b = Daemon::beside(&format!("{name}-b"));
    std::fs::write(b.0.join("config.toml"), "[builds]\nmax = 1\n").unwrap();
    let (sock, work, mirror) = (b.0.join("collie.sock"), a.0.join("work"), b.0.join("mirror"));
    let cfg = format!(
        "[builds]\nmax = 1\n\n\
        [remote]\nsocket = {sock:?}\n\n\
        [remote.paths]\n{work:?} = {mirror:?}\n"
    );
    std::fs::write(a.0.join("config.toml"), cfg).unwrap();
    let (ok, v) = b.collie("t:b", &["status"]);
    assert!(ok, "B starts: {v}");
    until("A reads B's slots", || {
        let r = &status(&a)["builds"]["remote"];
        r["error"].is_null() && r["cap"] == 1_i32
    });
    (a, b)
}

#[test]
fn a_run_without_a_slot_here_runs_on_the_remote_and_reports_back() {
    let (a, b) = pair("offload");
    let repo = work_repo(&a, "proj", None);
    let run = |args: &[&str]| a.collie_in(&repo, args);
    let (ok, v) = run(&["exec", "--name", "hold", "--", "sleep", "60"]);
    assert!(ok, "{v}");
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
    let there = &b.collie("t:p0", &["history", "--all", "test-x"]).1["runs"][0];
    assert_eq!(
        (&there["id"], &there["dir"]),
        (&rid.as_str().into(), &b.0.join("mirror/proj").to_str().unwrap().into()),
        "{there}"
    );
    assert!(
        there["holder"].as_str().unwrap().starts_with("t:p1@"),
        "held by A's holder at A's host: {there}"
    );
    let out = lines(&a, ended["id"].as_str().unwrap());
    assert!(
        out.contains(&repo.display().to_string()),
        "B's path mapped back to A's: {out:?}"
    );
    assert!(out.contains(&b.0.display().to_string()), "it ran on B: {out:?}");
    let (_, history) = run(&["history", "test-x"]);
    assert_eq!(history["runs"][0]["remote"]["id"], rid.as_str(), "{history}");

    // Live: A shows B's slot taken; a stop here stops it there.
    let (live_ok, live) = run(&["exec", "--name", "test-z", "--", "sleep", "60"]);
    assert!(live_ok && live["remote"]["id"].is_string(), "{live}");
    until("B runs test-z", || proc_of(&status(&b), "test-z")["state"] == "running");
    until("A sees B's slot taken", || status(&a)["builds"]["remote"]["running"] == 1_i32);
    assert!(run(&["stop", "test-z"]).0);
    until("B stopped test-z", || proc_of(&status(&b), "test-z").is_null());
    until("A sees B's slot free", || status(&a)["builds"]["remote"]["running"] == 0_i32);

    // --local waits here although B is free; --remote goes there although a slot here is free.
    let (local_ok, local) = run(&["exec", "--local", "--name", "test-l", "--", "true"]);
    assert!(local_ok && local["remote"].is_null(), "{local}");
    until("test-l queues here", || proc_of(&status(&a), "test-l")["awaits_slot"] == true);
    assert!(run(&["stop", "hold"]).0);
    let (local_ended_ok, local_ended) =
        run(&["wait", "--until", "exited", "--timeout", "15000", "test-l"]);
    assert!(local_ended_ok && local_ended["remote"].is_null(), "{local_ended}");
    let (anything_ok, anything) = run(&["exec", "--remote", "--name", "anything", "--", "true"]);
    assert!(anything_ok && anything["remote"]["id"].is_string(), "{anything}");
}

#[test]
fn an_offloaded_cargo_test_reports_its_tests_here_unless_kept_here() {
    let (a, _b) = pair("offload-tests");
    let repo = work_repo(&a, "cargo", Some("cargo-tests"));
    let run = |args: &[&str]| a.collie_in(&repo, args);
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "300"]).0);
    let (ok, v) = run(&["run", "cargo test"]);
    assert!(ok && v["remote"]["id"].is_string(), "{v}");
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
    std::fs::write(repo.join("collie.toml"), "[targets.\"cargo test\"]\noffload = false\n")
        .unwrap();
    let (kept_ok, kept) = run(&["run", "cargo test"]);
    assert!(kept_ok && kept["remote"].is_null(), "{kept}");
    until("it queues here", || proc_of(&status(&a), "cargo test")["awaits_slot"] == true);
}

#[test]
fn a_queued_process_moves_to_the_remote_once_it_frees_up() {
    let (a, b) = pair("reroute");
    let repo = work_repo(&a, "proj", None);
    let run = |args: &[&str]| a.collie_in(&repo, args);
    let (ok, v) = b.collie_in(&b.0, &["exec", "--name", "busy", "--", "sleep", "60"]);
    assert!(ok, "{v}");
    until("A sees B busy", || status(&a)["builds"]["remote"]["running"] == 1_i32);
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
    until("test-y queues here", || proc_of(&status(&a), "test-y")["awaits_slot"] == true);
    assert!(b.collie_in(&b.0, &["stop", "busy"]).0);
    let (ended_ok, ended) = run(&["wait", "--until", "exited", "--timeout", "20000", "test-y"]);
    assert_eq!((ended_ok, &ended["state"]), (true, &"exited".into()), "{ended}");
    assert!(ended["remote"]["id"].is_string(), "{ended}");
    let out = lines(&a, ended["id"].as_str().unwrap());
    let at = out
        .iter()
        .position(|l| l.starts_with("collie: moved to remote"))
        .unwrap_or_else(|| panic!("a moved record: {out:?}"));
    assert!(out[at..].contains(&b.0.display().to_string()), "it ran on B: {out:?}");
    assert!(!out.contains(&a.0.display().to_string()), "and never here: {out:?}");
}

#[test]
fn without_the_remote_runs_stay_here_and_say_why() {
    let (a, b) = pair("fallback");
    let repo = work_repo(&a, "proj", None);
    let run = |args: &[&str]| a.collie_in(&repo, args);
    assert!(b.collie("t:p0", &["daemon", "stop"]).0);
    until("A notices B is gone", || {
        status(&a)["builds"]["remote"]["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("unreachable"))
    });
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "60"]).0);
    let (ok, v) = run(&["exec", "--name", "test-f", "--", "true"]);
    assert!(ok && v["remote"].is_null(), "{v}");
    until("test-f queues here", || proc_of(&status(&a), "test-f")["awaits_slot"] == true);
    let id = v["id"].as_str().unwrap();
    assert!(
        lines(&a, id).iter().any(|l| l.contains("takes no work now (unreachable")),
        "{:?}",
        lines(&a, id)
    );
    let (err_ok, err) = run(&["exec", "--remote", "--name", "test-g", "--", "true"]);
    assert_eq!((err_ok, &err["error"]["code"]), (false, &"unavailable".into()), "{err}");
}

#[test]
fn a_run_the_remote_refuses_runs_here_with_the_reason() {
    let (a, b) = pair("refused");
    let repo = work_repo(&a, "proj", None);
    let run = |args: &[&str]| a.collie_in(&repo, args);
    // Someone's own files where the copy would go: no copy of collie's, so it never syncs over
    // them.
    let theirs = b.0.join("mirror/proj");
    std::fs::create_dir_all(&theirs).unwrap();
    std::fs::write(theirs.join("notes.txt"), "mine").unwrap();
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "60"]).0);
    let (ok, v) = run(&["exec", "--name", "test-r", "--", "true"]);
    assert!(ok && v["remote"].is_null(), "{v}");
    let out = lines(&a, v["id"].as_str().unwrap());
    assert!(
        out.iter().any(|l| l.starts_with("collie: couldn't run on remote")
            && l.contains("no copy of collie's")
            && l.ends_with("runs here")),
        "{out:?}"
    );
    // It stays here, although B is idle: it doesn't try again every sample.
    until("test-r queues here", || proc_of(&status(&a), "test-r")["awaits_slot"] == true);
    std::thread::sleep(Duration::from_secs(6));
    assert!(proc_of(&status(&a), "test-r")["remote"].is_null());
    assert!(run(&["stop", "hold"]).0);
    let (ended_ok, ended) = run(&["wait", "--until", "exited", "--timeout", "15000", "test-r"]);
    assert!(ended_ok && ended["code"] == 0_i32 && ended["remote"].is_null(), "{ended}");
    assert_eq!(std::fs::read_dir(&theirs).unwrap().count(), 1, "their dir is as it was");
}

#[test]
fn stopping_the_daemon_here_stops_its_runs_on_the_remote() {
    let (a, b) = pair("stop-daemon");
    let repo = work_repo(&a, "proj", None);
    let (ok, v) = a.collie_in(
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
    assert!(ok && v["remote"]["id"].is_string(), "{v}");
    until("B runs test-long", || proc_of(&status(&b), "test-long")["state"] == "running");
    assert!(a.collie("t:p0", &["daemon", "stop"]).0);
    until("B stopped test-long", || proc_of(&status(&b), "test-long").is_null());
    let there = &b.collie("t:p0", &["history", "--all", "test-long"]).1["runs"][0];
    assert_eq!(there["state"], "stopped", "stopped, not ended on its own: {there}");
}

#[test]
fn a_run_stopped_on_the_remote_ends_stopped_here_without_problems() {
    let (a, b) = pair("stopped-there");
    let repo = work_repo(&a, "proj", None);
    std::fs::write(repo.join("collie.toml"), "[tasks.test-long]\ncmd = \"sleep 300\"\n").unwrap();
    let (ok, v) = a.collie_in(&repo, &["run", "--remote", "test-long"]);
    assert!(ok && v["remote"]["id"].is_string(), "{v}");
    until("B runs test-long", || proc_of(&status(&b), "test-long")["state"] == "running");
    assert!(b.collie_in(&b.0.join("mirror/proj"), &["stop", "test-long"]).0);
    let (ended_ok, ended) = a.collie_in(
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
fn a_worktree_removed_here_is_deleted_on_the_remote_unless_something_runs_there() {
    let (a, b) = pair("cleanup");
    let (gone, busy) = (work_repo(&a, "gone", None), work_repo(&a, "busy", None));
    let (ok, v) = a.collie_in(&gone, &["exec", "--remote", "--name", "test-a", "--", "true"]);
    assert!(ok && v["remote"]["id"].is_string(), "{v}");
    let (waited_ok, waited) =
        a.collie_in(&gone, &["wait", "--until", "exited", "--timeout", "20000", "test-a"]);
    assert!(waited_ok, "{waited}");
    let (test_b_ok, test_b) =
        a.collie_in(&busy, &["exec", "--remote", "--name", "test-b", "--", "sleep", "60"]);
    assert!(test_b_ok && test_b["remote"]["id"].is_string(), "{test_b}");
    let ledger = || std::fs::read_to_string(a.0.join("remote.json")).unwrap_or_default();
    assert!(
        ledger().contains(gone.to_str().unwrap()) && ledger().contains(busy.to_str().unwrap()),
        "{}",
        ledger()
    );
    assert!(b.0.join("mirror/gone").is_dir() && b.0.join("mirror/busy").is_dir());
    std::fs::remove_dir_all(&gone).unwrap();
    std::fs::remove_dir_all(&busy).unwrap();
    until("B's copy is deleted", || !b.0.join("mirror/gone").exists());
    until("the ledger forgets it", || !ledger().contains(gone.to_str().unwrap()));
    // Two samples more: test-b still runs in its copy.
    std::thread::sleep(Duration::from_secs(11));
    assert!(
        b.0.join("mirror/busy").is_dir() && ledger().contains(busy.to_str().unwrap()),
        "{}",
        ledger()
    );
}
