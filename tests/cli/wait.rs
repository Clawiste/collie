use crate::harness::{Daemon, work_repo};
use serde_json::Value;
use std::fs;
use std::process::Command;

#[test]
fn a_wait_that_times_out_says_on_stdout_what_still_runs() {
    let daemon = Daemon::new("wait-still");
    let (ok, started) = daemon.collie("t:p1", &["exec", "--name", "nap", "--", "sleep", "3"]);
    assert!(ok, "{started}");
    let out = daemon
        .cmd("t:p1", &["wait", "--until", "exited", "--timeout", "300", "nap"])
        .output()
        .unwrap();
    drop(daemon);
    assert_eq!(out.status.code(), Some(1_i32));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("still running") && stdout.contains("elapsed"), "{stdout}");
}

#[test]
fn stop_and_wait_take_several_targets_and_wait_defaults_to_exited() {
    let daemon = Daemon::new("several");
    for (name, secs) in [("a", "0.2"), ("b", "0.4")] {
        let (ok, started) = daemon.collie("t:p1", &["exec", "--name", name, "--", "sleep", secs]);
        assert!(ok, "{started}");
    }
    let out = daemon.cmd("t:p1", &["wait", "--timeout", "10000", "a", "b"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ended: Vec<Value> = out
        .stdout
        .split(|&byte| byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    let states: Vec<_> = ended.iter().map(|proc| (&proc["target"], &proc["state"])).collect();
    assert_eq!(
        states,
        [
            (&"a".into(), &"exited".into()),
            (&"b".into(), &"exited".into())
        ]
    );
    for name in ["a", "b"] {
        let (ok, started) = daemon.collie("t:p1", &["exec", "--name", name, "--", "sleep", "30"]);
        assert!(ok, "{started}");
    }
    let (stopped_ok, stopped) = daemon.collie("t:p1", &["stop", "a", "b"]);
    drop(daemon);
    assert!(stopped_ok, "{stopped}");
    assert_eq!(
        stopped["stopped"].as_array().map(Vec::len),
        Some(2),
        "one result for both: {stopped}"
    );
}

#[test]
fn stop_fails_not_found_for_a_missing_name_stops_the_rest_and_a_repeated_name_once() {
    let daemon = Daemon::new("stop-unknown");
    let (ok, started) = daemon.collie("t:p1", &["exec", "--name", "a", "--", "sleep", "30"]);
    assert!(ok, "{started}");
    let (typo_ok, typo) = daemon.collie("t:p1", &["stop", "nope"]);
    assert_eq!((typo_ok, &typo["error"]["code"]), (false, &"not_found".into()), "{typo}");
    let out = daemon.cmd("t:p1", &["stop", "nope", "a"]).output().unwrap();
    let stopped: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    let error: Value = serde_json::from_slice(&out.stderr).unwrap_or(Value::Null);
    let (b_ok, started_b) = daemon.collie("t:p1", &["exec", "--name", "b", "--", "sleep", "30"]);
    assert!(b_ok, "{started_b}");
    let (twice_ok, twice) = daemon.collie("t:p1", &["stop", "b", "b"]);
    let (bare_ok, bare) = daemon.collie("t:p1", &["stop"]);
    drop(daemon);
    assert_eq!(out.status.code(), Some(1_i32));
    let ids = |value: &Value| -> Vec<String> {
        let ids = value["stopped"].as_array().into_iter().flatten();
        ids.filter_map(|id| id.as_str().map(String::from)).collect()
    };
    let only_a = matches!(ids(&stopped).as_slice(), [id] if id.starts_with("a-"));
    assert!(only_a, "a is stopped: {stopped}");
    assert_eq!(error["error"]["code"], "not_found", "{error}");
    let only_b = matches!(ids(&twice).as_slice(), [id] if id.starts_with("b-"));
    assert!(twice_ok && only_b, "a name given twice is stopped once: {twice}");
    assert!(
        bare_ok && bare["stopped"] == Value::Array(vec![]),
        "nothing held is no error: {bare}"
    );
}

#[test]
fn exec_wait_prints_a_verdict_and_exits_by_it() {
    let daemon = Daemon::new("verdict");
    let plain = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_collie"))
            .args(args)
            .current_dir(&daemon.0)
            .env("COLLIE_STATE_DIR", &daemon.0)
            .env("HERDR_SOCKET_PATH", daemon.0.join("no-herdr.sock"))
            .env("HERDR_PANE_ID", "t:p1")
            .env_remove("RUNNER_TRACKING_ID")
            .output()
            .unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let (ok_code, ok) = plain(&["exec", "--wait", "--name", "ok", "--", "true"]);
    assert_eq!((ok_code, ok.split(" \u{b7} ").next()), (Some(0_i32), Some("ok: ok")), "{ok}");
    let failing = "echo 'error: x' >&2; exit 3";
    let (bad_code, bad) = plain(&["exec", "--wait", "--name", "bad", "--", "sh", "-c", failing]);
    assert_eq!(bad_code, Some(1_i32), "{bad}");
    assert!(
        bad.starts_with("bad: failed (code 3) \u{b7} 1 error \u{b7} ")
            && bad.contains("\n  error: x"),
        "{bad}"
    );
    let (slow_code, slow) = plain(&["exec", "--wait=500", "--name", "slow", "--", "sleep", "30"]);
    drop(daemon);
    assert_eq!(slow_code, Some(124_i32), "{slow}");
    assert!(
        slow.contains("still running")
            && slow.contains("continue: collie wait --timeout 540000 slow"),
        "{slow}"
    );
}

#[test]
fn run_wait_fails_a_server_that_ends_before_it_is_ready() {
    let daemon = Daemon::new("verdict-early");
    let repo = work_repo(&daemon, "early", None);
    let pkg = r#"{"name": "early", "private": true, "scripts": {"dev": "node -e 0"}}"#;
    fs::write(repo.join("package.json"), pkg).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_collie"))
        .args(["run", "--wait", "dev"])
        .current_dir(&repo)
        .env("COLLIE_STATE_DIR", &daemon.0)
        .env("HERDR_SOCKET_PATH", daemon.0.join("no-herdr.sock"))
        .env("HERDR_PANE_ID", "t:p1")
        .env_remove("RUNNER_TRACKING_ID")
        .output()
        .unwrap();
    drop(daemon);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1_i32), "{text}");
    assert!(text.starts_with("dev: exited (0) before it was ready \u{b7} "), "{text}");
}
