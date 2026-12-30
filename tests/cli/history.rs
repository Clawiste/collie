use crate::harness::{Daemon, lines, work_repo};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn an_earlier_runs_log_stays_readable_through_history() {
    let daemon = Daemon::new("history");
    for word in ["first", "second"] {
        let (ok, started) = daemon.collie("t:p1", &["exec", "--name", "say", "--", "echo", word]);
        assert!(ok, "{started}");
        let (waited_ok, waited) =
            daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "10000", "say"]);
        assert!(waited_ok, "{waited}");
    }
    let (ok, history) = daemon.collie("t:p1", &["history", "say"]);
    assert!(ok, "{history}");
    let ids: Vec<_> = history["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 2, "{history}");
    assert_eq!(lines(&daemon, "say"), ["second"]);
    let out = daemon.cmd("t:p1", &["logs", "--run", &ids[1]]).output().unwrap();
    drop(daemon);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("\"first\""),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn a_run_stores_the_repo_its_worktree_belongs_to_and_null_outside_git() {
    let daemon = Daemon::new("history-repo");
    let repo = work_repo(&daemon, "history-repo", None);
    for args in [
        &["commit", "-q", "--allow-empty", "-m", "init"][..],
        &["worktree", "add", "-q", "../linked"],
    ] {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status();
        assert!(status.unwrap().success(), "git {args:?}");
    }
    let linked = repo.parent().unwrap().join("linked");
    let plain = daemon.0.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let stored = |dir: &Path| {
        // The daemon, started by the first call, finds no repo above the state dir: without the
        // ceiling it would find collie's own.
        let out = daemon
            .cmd("t:p1", &["exec", "--name", "say", "--wait", "--", "echo", "hi"])
            .current_dir(dir)
            .env("GIT_CEILING_DIRECTORIES", fs::canonicalize(&daemon.0).unwrap())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let (ok, history) = daemon.collie_in(dir, &["history", "say"]);
        assert!(ok, "{history}");
        history["runs"][0].as_object().unwrap().get("repo").cloned()
    };
    let (in_repo, in_linked, outside) = (stored(&repo), stored(&linked), stored(&plain));
    drop(daemon);
    let common = Some(Value::from(repo.join(".git").to_str().unwrap()));
    assert_eq!(in_repo, common);
    assert_eq!(in_linked, common, "a linked worktree's run stores the main repo's git dir");
    assert_eq!(outside, Some(Value::Null), "not the folder itself");
}

#[test]
fn a_stopped_run_reaches_the_history() {
    let daemon = Daemon::new("stopped");
    let (ok, started) = daemon.collie("t:p1", &["exec", "--name", "nap", "--", "sleep", "30"]);
    assert!(ok, "{started}");
    let (stopped_ok, stopped) = daemon.collie("t:p1", &["stop", "nap"]);
    assert!(stopped_ok, "{stopped}");
    let (history_ok, history) = daemon.collie("t:p1", &["history", "nap"]);
    drop(daemon);
    assert!(history_ok, "{history}");
    let runs = history["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{history}");
    assert_eq!(
        (&runs[0]["id"], &runs[0]["state"], &runs[0]["signal"]),
        (&started["id"], &"stopped".into(), &15_i32.into()),
        "{history}"
    );
    assert!(runs[0]["ended_at"].is_u64(), "{history}");
}

#[test]
fn a_cargo_test_runs_totals_reach_the_history_and_its_tests_are_listed() {
    let daemon = Daemon::new("cargo-tests");
    let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cargo-tests"));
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
    let (ok, started) = run(&["run", "cargo test"]);
    assert!(ok, "{started}");
    let (ended_ok, ended) = run(&[
        "wait",
        "--until",
        "exited",
        "--timeout",
        "120000",
        "cargo test",
    ]);
    assert!(ended_ok, "{ended}");
    let (history_ok, history) = run(&["history", "cargo test"]);
    assert!(history_ok, "{history}");
    let totals = &history["runs"][0]["tests"];
    assert_eq!(
        (&totals["passed"], &totals["failed"], &totals["skipped"]),
        (&1_i32.into(), &1_i32.into(), &1_i32.into()),
        "{history}"
    );
    let (tests_ok, tests) = run(&["tests", "cargo test"]);
    assert!(tests_ok, "{tests}");
    assert_eq!(tests["tests"].as_array().map(Vec::len), Some(3), "{tests}");
    assert_eq!(tests["sep"], "::");
    let (one_ok, one) = run(&["tests", "--run", started["id"].as_str().unwrap()]);
    assert!(one_ok && one["totals"] == *totals, "{one}");
    // Another project's `cargo test` is another target.
    let (err_ok, err) = daemon.collie("t:p1", &["tests", "cargo test"]);
    assert_eq!(
        (err_ok, &err["error"]["code"]),
        (false, &"not_found".into()),
        "from the node fixture: {err}"
    );
    let (path_ok, path_err) = daemon.collie("t:p1", &["tests", "--run", "../x"]);
    assert_eq!(
        (path_ok, &path_err["error"]["code"]),
        (false, &"bad_request".into()),
        "{path_err}"
    );
    // One test only: it passes, and the merged list still holds all three.
    let (only_ok, only_started) = run(&["run", "cargo test", "--only", "tests::passes"]);
    assert!(only_ok, "{only_started}");
    let (only_ended_ok, only_ended) = run(&[
        "wait",
        "--until",
        "exited",
        "--timeout",
        "120000",
        "cargo test",
    ]);
    assert_eq!((only_ended_ok, &only_ended["state"]), (true, &"exited".into()), "{only_ended}");
    assert_eq!(
        (
            &only_ended["tests"]["passed"],
            &only_ended["tests"]["failed"],
            &only_ended["scope"]
        ),
        (&1_i32.into(), &0_i32.into(), &"some-tests".into()),
        "{only_ended}"
    );
    let (_, merged_tests) = run(&["tests", "cargo test"]);
    assert_eq!(merged_tests["tests"].as_array().map(Vec::len), Some(3), "{merged_tests}");
    let (npm_ok, npm_err) = daemon.collie("t:p1", &["run", "test", "--only", "x"]);
    drop(daemon);
    assert_eq!(
        (npm_ok, &npm_err["error"]["code"]),
        (false, &"bad_request".into()),
        "npm: {npm_err}"
    );
}
