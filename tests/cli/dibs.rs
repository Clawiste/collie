use crate::harness::{Daemon, until};
use serde_json::Value;
use std::fs;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;
use std::time::Instant;

#[test]
fn builds_beyond_the_cap_queue_for_a_slot_in_arrival_order() {
    let daemon = Daemon::new("build-slots");
    fs::write(daemon.0.join("config.toml"), "[builds]\nmax = 1\n").unwrap();
    let (ok, first) = daemon.collie("t:p1", &["exec", "--name", "a", "--", "sleep", "2"]);
    assert!(ok, "{first}");
    let (b_ok, second) = daemon.collie("t:p1", &["exec", "--name", "b", "--", "true"]);
    assert!(b_ok, "{second}");
    let b_id = second["id"].as_str().unwrap();
    let (_, status) = daemon.collie("t:p1", &["status"]);
    let proc_b = status["processes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|proc| proc["id"] == b_id)
        .unwrap();
    assert_eq!(
        (&proc_b["state"], &proc_b["awaits_slot"]),
        (&"queued".into(), &true.into()),
        "{status}"
    );
    assert_eq!(status["builds"]["cap"], 1_i32, "{status}");
    assert_eq!(status["builds"]["queued"], serde_json::json!([b_id]), "{status}");
    let (err_ok, err) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "300", "b"]);
    assert!(!err_ok);
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("still queued for a build slot (1 of 1 build slots busy: a"),
        "{err}"
    );
    let (b_ended_ok, b_ended) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "15000", "b"]);
    assert!(b_ended_ok, "{b_ended}");
    let (_, ended_status) = daemon.collie("t:p1", &["status"]);
    drop(daemon);
    let proc_a = ended_status["processes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|proc| proc["target"] == "a")
        .unwrap();
    assert!(
        proc_a["ended_at"].as_u64() <= b_ended["ended_at"].as_u64(),
        "b ran only after a ended: {ended_status}"
    );
    assert_eq!(
        ended_status["builds"]["running"],
        serde_json::json!([]),
        "both gave their slot back: {ended_status}"
    );
}

#[test]
fn a_busy_machine_holds_the_second_build_and_says_so() {
    let daemon = Daemon::new("machine-short");
    // Any load at all is over 0%.
    fs::write(daemon.0.join("config.toml"), "[builds]\nmax = 2\nmachine_cpu = 0\n").unwrap();
    let status = || daemon.collie("t:p1", &["status"]).1;
    until("the machine counts as short of CPU", || {
        status()["builds"]["short_of"]
            .as_str()
            .is_some_and(|what| what.starts_with("CPU"))
    });
    let (ok, first) = daemon.collie("t:p1", &["exec", "--name", "a", "--", "sleep", "60"]);
    assert!(ok, "{first}");
    until("the first build starts anyway", || {
        status()["builds"]["running"] == serde_json::json!([first["id"]])
    });
    let (b_ok, second) = daemon.collie("t:p1", &["exec", "--name", "b", "--", "true"]);
    assert!(b_ok, "{second}");
    let (err_ok, err) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "300", "b"]);
    assert!(!err_ok, "b waits with 1 of 2 slots taken: {err}");
    let message = err["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("1 of 2 build slots busy: a; no other starts while the machine is short"),
        "{message}"
    );
    assert!(daemon.collie("t:p1", &["stop", "a"]).0);
    let (ended_ok, ended) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "15000", "b"]);
    drop(daemon);
    assert!(ended_ok, "b is next, however busy the machine: {ended}");
}

#[test]
fn a_ci_build_dib_holds_a_slot_goes_first_and_ends_with_its_pid() {
    let daemon = Daemon::new("build-dibs");
    fs::write(daemon.0.join("config.toml"), "[builds]\nmax = 1\n").unwrap();
    // Stand-ins for CI job workers; reaped once killed, as a zombie still shows in `ps`.
    let job = || Command::new("sleep").arg("60").spawn().unwrap();
    let (mut job_a, mut job_b, mut job_c) = (job(), job(), job());
    let pid = |child: &Child| child.id().to_string();
    let status = || daemon.collie("t:p1", &["status"]).1;
    let (ok, la) = daemon.collie(
        "t:ci",
        &[
            "dibs",
            "acquire",
            "build",
            "--pid",
            &pid(&job_a),
            "--name",
            "A",
        ],
    );
    assert!(ok, "{la}");
    let snap = status();
    assert_eq!(snap["leases"][0]["pid"], job_a.id(), "{snap}");
    assert_eq!(
        snap["builds"]["running"],
        serde_json::json!([format!("dibs:{}", la["id"])]),
        "{snap}"
    );
    let (exec_ok, exec) = daemon.collie("t:p1", &["exec", "--name", "x", "--", "true"]);
    assert!(exec_ok, "{exec}");
    assert_eq!(status()["processes"][0]["awaits_slot"], true);
    let waiter = daemon
        .cmd(
            "t:ci",
            &[
                "dibs",
                "acquire",
                "build",
                "--wait",
                "--priority",
                "ci",
                "--pid",
                &pid(&job_b),
                "--name",
                "B",
            ],
        )
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    while status()["builds"]["queued"].as_array().map_or(0, Vec::len) < 2
        && t0.elapsed() < Duration::from_secs(10)
    {
        thread::sleep(Duration::from_millis(50));
    }
    let queued_snap = status();
    assert!(
        queued_snap["builds"]["queued"][0]
            .as_str()
            .is_some_and(|entry| entry.starts_with("dibs:")),
        "B goes ahead of the earlier exec: {queued_snap}"
    );
    assert_eq!(
        (&queued_snap["queue"][0]["resource"], &queued_snap["queue"][0]["priority"]),
        (&"build".into(), &"ci".into()),
        "{queued_snap}"
    );
    let (err_ok, err) = daemon.collie("t:ci", &["dibs", "acquire", "build", "--pid", &pid(&job_c)]);
    assert_eq!((err_ok, &err["error"]["code"]), (false, &"busy".into()), "{err}");
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("1 of 1 busy (A), 2 queued ahead"),
        "{err}"
    );
    let (released_ok, released) =
        daemon.collie("t:ci", &["dibs", "release", "--pid", &pid(&job_a)]);
    assert!(released_ok, "{released}");
    let lb: Value =
        serde_json::from_slice(&waiter.wait_with_output().unwrap().stdout).unwrap_or_default();
    assert_eq!(
        (&lb["pid"], &lb["priority"], &lb["name"]),
        (&job_b.id().into(), &"ci".into(), &"B".into()),
        "{lb}"
    );
    assert_eq!(status()["processes"][0]["awaits_slot"], true, "the exec still waits behind B");
    job_b.kill().unwrap();
    _ = job_b.wait().unwrap();
    // One 5 s sample notices; the rest is slack for a loaded machine.
    let (ran_ok, ran) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "15000", "x"]);
    assert!(ran_ok, "B's slot is freed once its pid is gone: {ran}");
    assert_eq!(status()["leases"], serde_json::json!([]));
    let (gone_ok, gone) = daemon.collie("t:ci", &["dibs", "release", "--pid", &pid(&job_a)]);
    drop(daemon);
    assert_eq!((gone_ok, &gone["error"]["code"]), (false, &"not_found".into()), "{gone}");
    for child in [&mut job_a, &mut job_c] {
        drop(child.kill());
        drop(child.wait());
    }
}

#[test]
fn a_ci_job_never_starts_the_daemon() {
    let daemon = Daemon::new("ci-no-daemon");
    let out = daemon
        .cmd("t:ci", &["dibs", "acquire", "build", "--pid", "1"])
        .env("RUNNER_TRACKING_ID", "github_1")
        .output()
        .unwrap();
    let err: Value = serde_json::from_slice(&out.stderr).unwrap_or_default();
    assert_eq!(err["error"]["code"], "unavailable", "{err}");
    assert!(!daemon.0.join("collie.sock").exists(), "no daemon started");
    drop(daemon);
}

#[test]
fn database_dibs_neither_queue_nor_take_a_preferred_port() {
    let daemon = Daemon::new("db-dibs");
    for extra in [["--preferred", "3000"], ["--wait", "--timeout"]] {
        let mut args = vec!["dibs", "acquire", "postgres"];
        args.extend(extra);
        if extra[0] == "--wait" {
            args.push("1000");
        }
        let (ok, err) = daemon.collie("t:p1", &args);
        assert_eq!((ok, &err["error"]["code"]), (false, &"bad_request".into()), "{args:?}: {err}");
    }
    drop(daemon);
}
