use crate::harness::{Daemon, PATIENCE, lines, until};
use serde_json::Value;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;

#[test]
fn logs_all_reads_a_whole_run_and_a_cursor_from_an_old_run_warns() {
    let daemon = Daemon::new("logs-all");
    let (ok, started) =
        daemon.collie("t:p1", &["exec", "--name", "many", "--", "sh", "-c", "seq 300"]);
    assert!(ok, "{started}");
    let (ended_ok, ended) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "10000", "many"]);
    assert!(ended_ok, "{ended}");
    let count = |args: &[&str]| {
        let out = daemon.cmd("t:p1", args).output().unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| line.contains("\"line\""))
            .count()
    };
    assert_eq!(count(&["logs", "--all", "many"]), 300);
    assert_eq!(count(&["logs", "many"]), 200);
    let (err_ok, err) = daemon.collie("t:p1", &["logs", "--since", "0"]);
    assert_eq!((err_ok, &err["error"]["code"]), (false, &"bad_request".into()), "{err}");
    assert!(
        err["error"]["message"].as_str().unwrap().contains("<process id>@<byte offset>"),
        "{err}"
    );
    // A cursor taken in the first run of `say`, read after the second started.
    let say = |word: &str| {
        let (spoke_ok, spoke) =
            daemon.collie("t:p1", &["exec", "--name", "say", "--", "echo", word]);
        assert!(spoke_ok, "{spoke}");
        let (said_ok, said) =
            daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "10000", "say"]);
        assert!(said_ok, "{said}");
        said["id"].as_str().unwrap().to_owned()
    };
    let first = say("one");
    let mark =
        String::from_utf8(daemon.cmd("t:p1", &["logs", "--mark", "say"]).output().unwrap().stdout)
            .unwrap();
    let cursor = serde_json::from_str::<Value>(mark.trim()).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    let second = say("two");
    // `cmd` passes --json; the plain form needs its own command.
    let json_out = daemon.cmd("t:p1", &["logs", "--since", &cursor]).output().unwrap();
    let mut plain = Command::new(env!("CARGO_BIN_EXE_collie"));
    _ = plain
        .args(["logs", "--since", &cursor])
        .env("COLLIE_STATE_DIR", &daemon.0)
        .env("HERDR_SOCKET_PATH", daemon.0.join("no-herdr.sock"))
        .env("HERDR_PANE_ID", "t:p1");
    let text = String::from_utf8_lossy(&plain.output().unwrap().stderr).to_string();
    drop(daemon);
    assert!(
        text.starts_with("warning: cursor is for ended run")
            && text.contains(&first)
            && text.contains(&second),
        "{text}"
    );
    let json: Value =
        serde_json::from_slice(json_out.stderr.split(|&byte| byte == b'\n').next().unwrap())
            .unwrap();
    assert!(
        json["warning"]
            .as_str()
            .is_some_and(|w| w.contains(&first) && w.contains(&second)),
        "{json}"
    );
}

#[test]
fn a_cargo_execs_progress_bar_stays_out_of_its_log_and_history() {
    let daemon = Daemon::new("cargo-bar");
    let fake_cargo = daemon.0.join("cargo");
    let script = "#!/bin/sh\n[ \"$CARGO_TERM_PROGRESS_WHEN\" = always ] || exit 9\n\
                printf '    Building [==>  ] 3/9: a\\r   Compiling x v1.0\
                \\n    Building [===> ] 4/9: b\\r' >&2\n";
    fs::write(&fake_cargo, script).unwrap();
    fs::set_permissions(&fake_cargo, PermissionsExt::from_mode(0o755)).unwrap();
    let out = daemon
        .cmd(
            "t:p1",
            &[
                "exec",
                "--name",
                "bar",
                "--",
                fake_cargo.to_str().unwrap(),
                "build",
            ],
        )
        .env_remove("CARGO_TERM_PROGRESS_WHEN")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (ok, reply) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "10000", "bar"]);
    assert!(ok && reply["code"] == 0_i32, "{reply}");
    assert_eq!(
        lines(&daemon, "bar"),
        ["   Compiling x v1.0"],
        "the bar's segments are dropped, the line after one kept"
    );
    let (h_ok, history) = daemon.collie("t:p1", &["history", "bar"]);
    drop(daemon);
    let run = &history["runs"][0];
    assert!(h_ok && run["progress"].is_null() && run.get("steps").is_none(), "{history}");
}

#[test]
fn logs_search_the_run_and_read_a_stopped_targets_last_run() {
    let daemon = Daemon::new("logs-search");
    let lines_300 = "for i in $(seq 300); do echo \"line $i\"; done";
    let (ok, started) =
        daemon.collie("t:p1", &["exec", "--name", "many", "--", "sh", "-c", lines_300]);
    assert!(ok, "{started}");
    let (ended_ok, ended) = daemon.collie("t:p1", &["wait", "--timeout", "10000", "many"]);
    assert!(ended_ok, "{ended}");
    let found = |args: &[&str]| {
        let out = daemon.cmd("t:p1", args).output().unwrap();
        let recs = out
            .stdout
            .split(|&byte| byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok());
        recs.filter_map(|record| record["line"].as_str().map(String::from))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        found(&["logs", "--grep", "line 2[0-9]$", "many"]).len(),
        10,
        "the whole run, not the last 200"
    );
    assert_eq!(found(&["logs", "--tail", "2", "many"]), ["line 299", "line 300"]);
    assert_eq!(
        found(&["logs", "--since", "1h", "many"]).len(),
        300,
        "from a time on, every record"
    );
    let (bad_ok, bad) = daemon.collie("t:p1", &["logs", "--grep", "(", "many"]);
    assert_eq!((bad_ok, &bad["error"]["code"]), (false, &"bad_request".into()), "{bad}");
    let (tail_ok, tail) =
        daemon.collie("t:p1", &["logs", "--since", "abc@1", "--tail", "2", "many"]);
    assert_eq!((tail_ok, &tail["error"]["code"]), (false, &"bad_request".into()), "{tail}");
    let (nap_ok, nap) = daemon.collie(
        "t:p1",
        &[
            "exec",
            "--name",
            "nap",
            "--",
            "sh",
            "-c",
            "echo hi; sleep 600",
        ],
    );
    assert!(nap_ok, "{nap}");
    until("nap printed", || found(&["logs", "nap"]) == ["hi"]);
    let (stopped_ok, stopped) = daemon.collie("t:p1", &["stop", "nap"]);
    assert!(stopped_ok, "{stopped}");
    let out = daemon.cmd("t:p1", &["logs", "nap"]).output().unwrap();
    let (by_id, none) = (
        found(&["logs", nap["id"].as_str().unwrap()]),
        daemon.collie("t:p1", &["logs", "nosuch"]).1,
    );
    drop(daemon);
    let warning: Value = serde_json::from_slice(&out.stderr).unwrap_or_default();
    assert!(
        warning["warning"]
            .as_str()
            .is_some_and(|w| w.contains("showing its last run") && w.contains("stopped")),
        "{warning}"
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("\"hi\""));
    assert_eq!(by_id, ["hi"], "a run's id names it");
    assert_eq!(none["error"]["code"], "not_found", "{none}");
}

#[test]
fn a_python_child_output_arrives_before_it_ends() {
    let python = Command::new("python3").arg("--version").output();
    drop(python.expect("this test needs python3"));
    let daemon = Daemon::new("unbuffered");
    let (ok, started) = daemon.collie(
        "t:p1",
        &[
            "exec",
            "--name",
            "py",
            "--",
            "python3",
            "-c",
            "import time; print('a'); time.sleep(600); print('b')",
        ],
    );
    assert!(ok, "{started}");
    until("python's first line comes", || !lines(&daemon, "py").is_empty());
    let got = lines(&daemon, "py");
    drop(daemon);
    assert_eq!(got, ["a"], "'a' while python still sleeps");
}

#[test]
fn follow_since_a_position_past_the_end_waits_for_the_log_to_reach_it() {
    let daemon = Daemon::new("follow-past-end");
    let count = "i=0; while :; do i=$((i+1)); echo $i; sleep 0.02; done";
    let (ok, started) =
        daemon.collie("t:p1", &["exec", "--name", "count", "--", "sh", "-c", count]);
    assert!(ok, "{started}");
    until("it counts", || lines(&daemon, "count").len() > 5);
    let (marked, mark) = daemon.collie("t:p1", &["logs", "--mark", "count"]);
    assert!(marked, "{mark}");
    let (id, end) = mark["cursor"].as_str().unwrap().split_once('@').unwrap();
    let past = format!("{id}@{}", end.parse::<u64>().unwrap() + 10_000);
    let mut follow = daemon
        .cmd("t:p1", &["logs", "--follow", "--since", &past])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let out = follow.stdout.take().unwrap();
    drop(thread::spawn(move || tx.send(BufReader::new(out).lines().next())));
    let shown = rx.recv_timeout(PATIENCE);
    drop(follow.kill());
    drop(follow.wait());
    drop(daemon);
    let first = shown.expect("the log reaches the position").unwrap().unwrap();
    let record: Value = serde_json::from_str(&first).unwrap();
    let number: u32 = record["line"].as_str().unwrap().parse().unwrap();
    assert!(number > 20, "the log isn't replayed from its start: {first}");
}

#[test]
fn follow_streams_a_long_tail_in_order_and_whole() {
    let daemon = Daemon::new("follow-long");
    let print = "seq 80000; sleep 600";
    let (ok, started) = daemon.collie("t:p1", &["exec", "--name", "many", "--", "sh", "-c", print]);
    assert!(ok, "{started}");
    until("it printed all", || {
        lines(&daemon, "many").last().is_some_and(|last| last == "80000")
    });
    let mut follow = daemon
        .cmd("t:p1", &["logs", "--follow", "--tail", "75000", "many"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let out = follow.stdout.take().unwrap();
    drop(thread::spawn(move || {
        let shown = BufReader::new(out).lines().map_while(Result::ok).take(75_000);
        tx.send(shown.collect::<Vec<_>>())
    }));
    let shown = rx.recv_timeout(PATIENCE);
    drop(follow.kill());
    drop(follow.wait());
    drop(daemon);
    let numbers = shown.expect("all 75000 lines come").into_iter().map(|line| {
        let record: Value = serde_json::from_str(&line).unwrap();
        record["line"].as_str().unwrap().parse::<u32>().unwrap()
    });
    assert!(numbers.eq(5001..=80_000), "each of the last 75000 lines once, in order");
}

#[test]
fn follow_moves_on_to_the_restarted_process() {
    let daemon = Daemon::new("follow");
    let (ok, first) = daemon.collie("t:p1", &["run", "dev"]);
    assert!(ok, "{first}");
    let mut follow = daemon
        .cmd("t:p1", &["logs", "--follow", "dev"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let out = follow.stdout.take().unwrap();
    drop(thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    }));
    let seen = |want: &str| loop {
        match rx.recv_timeout(PATIENCE) {
            Ok(line) if line.contains(want) => return true,
            Ok(line) => assert!(!line.contains("listening on"), "{want} was skipped: {line}"),
            Err(_) => return false,
        }
    };
    assert!(seen("listening on"), "the first process's start");
    assert!(daemon.collie("t:p1", &["run", "dev"]).0, "same holder restarts it");
    // The old process's last line comes after the new process is registered, and must still be
    // followed.
    assert!(seen("shutting down"), "the old process's log is read to its end");
    assert!(seen("listening on"), "follow streams the restarted process");
    drop(follow.kill());
    drop(follow.wait());
    drop(daemon);
}
