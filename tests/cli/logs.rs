use crate::harness::{Daemon, lines, until};
use serde_json::Value;
use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn logs_all_reads_a_whole_run_and_a_cursor_from_an_old_run_warns() {
    let d = Daemon::new("logs-all");
    let (ok, started) = d.collie("t:p1", &["exec", "--name", "many", "--", "sh", "-c", "seq 300"]);
    assert!(ok, "{started}");
    let (ended_ok, ended) =
        d.collie("t:p1", &["wait", "--until", "exited", "--timeout", "10000", "many"]);
    assert!(ended_ok, "{ended}");
    let count = |args: &[&str]| {
        let out = d.cmd("t:p1", args).output().unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains("\"line\""))
            .count()
    };
    assert_eq!(count(&["logs", "--all", "many"]), 300);
    assert_eq!(count(&["logs", "many"]), 200);
    let (err_ok, err) = d.collie("t:p1", &["logs", "--since", "0"]);
    assert_eq!((err_ok, &err["error"]["code"]), (false, &"bad_request".into()), "{err}");
    assert!(
        err["error"]["message"].as_str().unwrap().contains("<process id>@<byte offset>"),
        "{err}"
    );
    // A cursor taken in the first run of `say`, read after the second started.
    let say = |word: &str| {
        let (spoke_ok, spoke) = d.collie("t:p1", &["exec", "--name", "say", "--", "echo", word]);
        assert!(spoke_ok, "{spoke}");
        let (said_ok, said) =
            d.collie("t:p1", &["wait", "--until", "exited", "--timeout", "10000", "say"]);
        assert!(said_ok, "{said}");
        said["id"].as_str().unwrap().to_owned()
    };
    let first = say("one");
    let mark =
        String::from_utf8(d.cmd("t:p1", &["logs", "--mark", "say"]).output().unwrap().stdout)
            .unwrap();
    let mark = serde_json::from_str::<Value>(mark.trim()).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    let second = say("two");
    // `cmd` passes --json; the plain form needs its own command.
    let json_out = d.cmd("t:p1", &["logs", "--since", &mark]).output().unwrap();
    let mut plain = Command::new(env!("CARGO_BIN_EXE_collie"));
    _ = plain
        .args(["logs", "--since", &mark])
        .env("COLLIE_STATE_DIR", &d.0)
        .env("HERDR_SOCKET_PATH", d.0.join("no-herdr.sock"))
        .env("HERDR_PANE_ID", "t:p1");
    let text = String::from_utf8_lossy(&plain.output().unwrap().stderr).to_string();
    drop(d);
    assert!(
        text.starts_with("warning: cursor is for ended run")
            && text.contains(&first)
            && text.contains(&second),
        "{text}"
    );
    let json: Value =
        serde_json::from_slice(json_out.stderr.split(|&b| b == b'\n').next().unwrap()).unwrap();
    assert!(
        json["warning"]
            .as_str()
            .is_some_and(|w| w.contains(&first) && w.contains(&second)),
        "{json}"
    );
}

#[test]
fn a_cargo_execs_progress_bar_stays_out_of_its_log_and_history() {
    let d = Daemon::new("cargo-bar");
    let fake_cargo = d.0.join("cargo");
    let script = "#!/bin/sh\n[ \"$CARGO_TERM_PROGRESS_WHEN\" = always ] || exit 9\n\
                printf '    Building [==>  ] 3/9: a\\r   Compiling x v1.0\
                \\n    Building [===> ] 4/9: b\\r' >&2\n";
    std::fs::write(&fake_cargo, script).unwrap();
    std::fs::set_permissions(&fake_cargo, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .unwrap();
    let out = d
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
    let (ok, v) = d.collie("t:p1", &["wait", "--until", "exited", "--timeout", "10000", "bar"]);
    assert!(ok && v["code"] == 0_i32, "{v}");
    assert_eq!(
        lines(&d, "bar"),
        ["   Compiling x v1.0"],
        "the bar's segments are dropped, the line after one kept"
    );
    let (h_ok, h) = d.collie("t:p1", &["history", "bar"]);
    drop(d);
    let run = &h["runs"][0];
    assert!(h_ok && run["progress"].is_null() && run.get("steps").is_none(), "{h}");
}

#[test]
fn logs_search_the_run_and_read_a_stopped_targets_last_run() {
    let d = Daemon::new("logs-search");
    let lines_300 = "for i in $(seq 300); do echo \"line $i\"; done";
    let (ok, started) = d.collie("t:p1", &["exec", "--name", "many", "--", "sh", "-c", lines_300]);
    assert!(ok, "{started}");
    let (ended_ok, ended) = d.collie("t:p1", &["wait", "--timeout", "10000", "many"]);
    assert!(ended_ok, "{ended}");
    let found = |args: &[&str]| {
        let out = d.cmd("t:p1", args).output().unwrap();
        let recs = out
            .stdout
            .split(|&b| b == b'\n')
            .filter_map(|l| serde_json::from_slice::<Value>(l).ok());
        recs.filter_map(|r| r["line"].as_str().map(String::from)).collect::<Vec<_>>()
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
    let (bad_ok, bad) = d.collie("t:p1", &["logs", "--grep", "(", "many"]);
    assert_eq!((bad_ok, &bad["error"]["code"]), (false, &"bad_request".into()), "{bad}");
    let (tail_ok, tail) = d.collie("t:p1", &["logs", "--since", "abc@1", "--tail", "2", "many"]);
    assert_eq!((tail_ok, &tail["error"]["code"]), (false, &"bad_request".into()), "{tail}");
    let (nap_ok, nap) = d.collie(
        "t:p1",
        &[
            "exec",
            "--name",
            "nap",
            "--",
            "sh",
            "-c",
            "echo hi; sleep 30",
        ],
    );
    assert!(nap_ok, "{nap}");
    until("nap printed", || found(&["logs", "nap"]) == ["hi"]);
    let (stopped_ok, stopped) = d.collie("t:p1", &["stop", "nap"]);
    assert!(stopped_ok, "{stopped}");
    let out = d.cmd("t:p1", &["logs", "nap"]).output().unwrap();
    let (by_id, none) = (
        found(&["logs", nap["id"].as_str().unwrap()]),
        d.collie("t:p1", &["logs", "nosuch"]).1,
    );
    drop(d);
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
    if Command::new("python3").arg("--version").output().is_err() {
        return eprintln!("skipped: no python3");
    }
    let d = Daemon::new("unbuffered");
    let (ok, started) = d.collie(
        "t:p1",
        &[
            "exec",
            "--name",
            "py",
            "--",
            "python3",
            "-c",
            "import time; print('a'); time.sleep(20); print('b')",
        ],
    );
    assert!(ok, "{started}");
    let t0 = std::time::Instant::now();
    while lines(&d, "py").is_empty() && t0.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let got = lines(&d, "py");
    drop(d);
    assert_eq!(got, ["a"], "'a' while python still sleeps");
}

#[test]
fn follow_moves_on_to_the_restarted_process() {
    let d = Daemon::new("follow");
    let (ok, first) = d.collie("t:p1", &["run", "dev"]);
    assert!(ok, "{first}");
    let mut follow = d
        .cmd("t:p1", &["logs", "--follow", "dev"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let out = follow.stdout.take().unwrap();
    drop(std::thread::spawn(move || {
        for l in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    }));
    let seen = |want: &str| loop {
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(l) if l.contains(want) => return true,
            Ok(l) => assert!(!l.contains("listening on"), "{want} was skipped: {l}"),
            Err(_) => return false,
        }
    };
    assert!(seen("listening on"), "the first process's start");
    assert!(d.collie("t:p1", &["run", "dev"]).0, "same holder restarts it");
    // The old process's last line comes after the new process is registered, and must still be
    // followed.
    assert!(seen("shutting down"), "the old process's log is read to its end");
    assert!(seen("listening on"), "follow streams the restarted process");
    drop(follow.kill());
    drop(follow.wait());
    drop(d);
}
