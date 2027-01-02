use crate::harness::{Daemon, until};
use serde_json::{Value, json};
use std::fs;
use std::process::{self, Child, Command, Stdio};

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
    let (ok, first) = daemon.collie("t:p1", &["exec", "--name", "a", "--", "sleep", "600"]);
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
    let job = || Command::new("sleep").arg("600").spawn().unwrap();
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
    until("B queues too", || {
        status()["builds"]["queued"].as_array().map_or(0, Vec::len) >= 2
    });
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
fn a_late_release_or_renew_after_a_stop_reaches_no_dib_of_someone_else() {
    let daemon = Daemon::new("dib-numbers");
    let (ok, first) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
    assert!(ok, "{first}");
    let number = first["id"].to_string();
    assert!(daemon.collie("t:p2", &["dibs", "release", &number]).0);
    assert!(daemon.collie("t:p2", &["daemon", "stop"]).0, "the daemon stops");
    until("the daemon is gone", || !daemon.0.join("collie.sock").exists());
    let (ok_again, other) = daemon.collie("t:p3", &["dibs", "acquire", "port"]);
    assert!(ok_again, "{other}");
    let late = ["renew", "release"].map(|verb| daemon.collie("t:p2", &["dibs", verb, &number]));
    let (_, status) = daemon.collie("t:p3", &["status"]);
    drop(daemon);
    for (done, answer) in late {
        assert_eq!((done, &answer["error"]["code"]), (false, &"not_found".into()), "{answer}");
    }
    assert_eq!(status["leases"], serde_json::json!([other]), "p3 still holds its dib");
}

#[test]
fn a_dib_of_another_holder_is_neither_renewed_nor_released_unless_take() {
    let daemon = Daemon::new("held-dibs");
    let (ok, lease) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
    assert!(ok, "{lease}");
    let (number, port) = (lease["id"].to_string(), &lease["port"]);
    for verb in ["renew", "release"] {
        let out = daemon.cmd("t:p3", &["dibs", verb, &number]).output().unwrap();
        let answer: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1_i32), "{answer}");
        let message =
            format!("dibs {number} (port {port}) is held by t:p2; pass --take to {verb} it anyway");
        assert_eq!(answer, json!({"error": {"code": "held", "message": message}}));
    }
    assert_eq!(
        daemon.collie("t:p3", &["status"]).1["leases"],
        json!([lease]),
        "nothing changed"
    );
    for (holder, args) in [("t:p2", &[][..]), ("t:p3", &["--take"])] {
        let (renewed, answer) =
            daemon.collie(holder, &[&["dibs", "renew", &number], args].concat());
        assert!(renewed, "{holder}: {answer}");
        assert_eq!(answer["holder"], "t:p2", "a renewed dib stays its holder's");
        assert!(answer["expires_at"].as_u64() > lease["expires_at"].as_u64(), "{answer}");
    }
    let (taken, released) = daemon.collie("t:p3", &["dibs", "release", &number, "--take"]);
    assert!(taken, "{released}");
    let (own, second) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
    assert!(own, "{second}");
    let (own_released, answer) =
        daemon.collie("t:p2", &["dibs", "release", &second["id"].to_string()]);
    assert!(own_released, "one's own needs no --take: {answer}");
    assert_eq!(daemon.collie("t:p3", &["status"]).1["leases"], json!([]), "both are released");
    drop(daemon);
}

#[test]
fn a_process_s_build_dib_is_released_by_anyone_and_take_is_refused_there() {
    let daemon = Daemon::new("build-dib-pid");
    let pid = process::id().to_string();
    let (ok, lease) = daemon.collie("t:ci", &["dibs", "acquire", "build", "--pid", &pid]);
    assert!(ok, "{lease}");
    let args = ["dibs", "release", "--pid", &pid];
    let both = daemon.cmd("t:p3", &[&args[..], &["--take"]].concat()).output().unwrap();
    let (released, answer) = daemon.collie("t:p3", &args);
    drop(daemon);
    assert_eq!(both.status.code(), Some(2_i32), "clap refuses --take with --pid");
    assert!(released, "{answer}");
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
