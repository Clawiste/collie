use crate::harness::{Daemon, until};
use crate::update::{COUNT, app, ask, build, built, fake, frame_of, pid_of, start};
use crate::update_wait::waiting_update;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LOST: &str = "the daemon did not come back from moving to another build (see daemon.log); \
    run it again";

fn swap(daemon: &Daemon, last: &str, during: impl FnOnce()) -> Vec<Value> {
    let script = format!(
        "case \"$*\" in *--check*)
            if [ -e checked ]; then
                touch swapping
                while [ ! -e go ]; do sleep 0.05; done
                {last}
            fi
            touch checked
        esac
        exec \"$REAL\" \"$@\""
    );
    let binary = fake(daemon, "new", &script);
    thread::scope(|scope| {
        let asking = scope.spawn(|| ask(daemon, &binary));
        until("the swap has begun", || daemon.0.join("swapping").exists());
        during();
        fs::write(daemon.0.join("go"), "").unwrap();
        asking.join().unwrap()
    })
}

pub(crate) fn open(daemon: &Daemon, repo: &Path, args: &[&str]) -> Child {
    let mut cmd = daemon.cmd("t:p1", args);
    _ = cmd.current_dir(repo).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.spawn().unwrap()
}

fn relay(daemon: &Daemon) -> impl Fn(&str) -> usize + use<> {
    let sock = daemon.0.join("collie.sock");
    let behind = daemon.0.join("behind.sock");
    fs::rename(&sock, &behind).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&requests);
    drop(thread::spawn(move || {
        while let Ok((client, _)) = listener.accept() {
            let Ok(server) = UnixStream::connect(&behind) else {
                return;
            };
            let asking = client.try_clone().unwrap();
            let asked = server.try_clone().unwrap();
            let methods = Arc::clone(&seen);
            drop(thread::spawn(move || {
                for line in BufReader::new(asking).lines().map_while(Result::ok) {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    if writeln!(&asked, "{line}").is_ok() {
                        methods.lock().unwrap().push(request["method"].as_str().unwrap().into());
                    }
                }
                asked.shutdown(Shutdown::Write)
            }));
            drop(thread::spawn(move || {
                drop(io::copy(&mut &server, &mut &client));
                client.shutdown(Shutdown::Write)
            }));
        }
    }));
    move |method| requests.lock().unwrap().iter().filter(|sent| *sent == method).count()
}

pub(crate) fn ended_with(client: Child) -> Value {
    let out = client.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "", "it says nothing about the update");
    serde_json::from_slice(&out.stdout).unwrap()
}

pub(crate) fn error_of(out: &Output) -> Value {
    assert_eq!(out.status.code(), Some(1_i32), "{out:?}");
    serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"].take()
}

fn following(daemon: &Daemon, repo: &Path, args: &[&str]) -> (Child, Arc<Mutex<Vec<usize>>>) {
    let mut follow = open(daemon, repo, args);
    let out = follow.stdout.take().unwrap();
    let shown = Arc::new(Mutex::new(vec![]));
    let seen = Arc::clone(&shown);
    drop(thread::spawn(move || {
        for text in BufReader::new(out).lines().map_while(Result::ok) {
            let record: Value = serde_json::from_str(&text).unwrap();
            let line = record["line"].as_str().unwrap_or_default();
            if let Some(number) =
                line.strip_prefix("line ").and_then(|rest| rest.strip_suffix(" end"))
            {
                seen.lock().unwrap().push(number.parse().unwrap());
            }
        }
    }));
    (follow, shown)
}

#[test]
fn a_wait_returns_the_real_end_whichever_build_goes_on() {
    for (name, last) in [
        ("reconnect-wait", "exec \"$REAL\" \"$@\""),
        ("reconnect-refused", "exit 1"),
    ] {
        let daemon = Daemon::new(name);
        let until_file = |file: &str| format!("while [ ! -e {file} ]; do sleep 0.05; done; exit 7");
        let scripts = ["during", "after"].map(until_file);
        let repo = app(&daemon, &[("during", &scripts[0]), ("after", &scripts[1])]);
        for target in ["during", "after"] {
            drop(start(&daemon, &repo, &["run", target]));
            drop(pid_of(&daemon, target));
        }
        let asked = relay(&daemon);
        let waits = ["during", "after"]
            .map(|target| open(&daemon, &repo, &["wait", "--until", "exited", target]));
        until("both have asked", || asked("wait") == 2);
        let from = built(&daemon);
        let frames = swap(&daemon, last, || {
            fs::write(repo.join("during"), "").unwrap();
            thread::sleep(Duration::from_secs(1));
        });
        let refused = last == "exit 1";
        assert_eq!(frames.last().unwrap()["error"].is_object(), refused, "{frames:?}");
        assert_eq!(built(&daemon) == from, refused, "the build that goes on");
        let [during, mut after] = waits;
        let end = ended_with(during);
        assert_eq!((&end["state"], &end["code"]), (&json!("crashed"), &json!(7_i32)), "{end}");
        assert!(after.try_wait().unwrap().is_none(), "the other one still waits");
        fs::write(repo.join("after"), "").unwrap();
        let later = ended_with(after);
        assert_eq!((&later["target"], &later["code"]), (&json!("after"), &json!(7_i32)));
        assert_eq!(asked("wait"), 4, "each was refused and asked again");
        drop(daemon);
    }
}

#[test]
fn a_follow_shows_every_line_once_through_an_update() {
    let daemon = Daemon::new("reconnect-follow");
    let repo = app(&daemon, &[("count", COUNT)]);
    let run = start(&daemon, &repo, &["run", "count"]);
    let since = format!("{}@0", run["id"].as_str().unwrap());
    let (mut by_name, named) = following(&daemon, &repo, &["logs", "--follow", "count"]);
    let (mut by_cursor, pinned) =
        following(&daemon, &repo, &["logs", "--follow", "--since", &since]);
    let shown = |lines: &Mutex<Vec<usize>>| lines.lock().unwrap().len();
    until("both follow", || shown(&named) > 10 && shown(&pinned) > 10);
    let frames = swap(&daemon, "exec \"$REAL\" \"$@\"", || {
        thread::sleep(Duration::from_secs(1));
    });
    assert_eq!((frames.len(), &frames[0]["event"]), (1, &json!("swapping")), "{frames:?}");
    let before = (shown(&named), shown(&pinned));
    until("both go on", || shown(&named) > before.0 + 60 && shown(&pinned) > before.1 + 60);

    drop(start(&daemon, &repo, &["run", "count"]));
    until("the next run is followed", || {
        named.lock().unwrap().iter().skip(1).any(|number| *number == 1)
    });
    for follow in [&mut by_name, &mut by_cursor] {
        assert!(follow.try_wait().unwrap().is_none(), "it still follows");
        follow.kill().unwrap();
        _ = follow.wait().unwrap();
    }
    drop(daemon);
    let numbers = named.lock().unwrap().clone();
    let next = numbers.iter().skip(1).position(|number| *number == 1).unwrap() + 1;
    let (first_run, next_run) = numbers.split_at(next);
    let first = pinned.lock().unwrap().clone();
    for (run_of, lines) in [
        ("by name", first_run),
        ("next", next_run),
        ("by cursor", &first),
    ] {
        let counted: Vec<usize> = (lines[0]..).take(lines.len()).collect();
        assert_eq!(lines, counted, "{run_of}: each line once");
    }
    assert_eq!(first[0], 1, "from the cursor on");
}

#[test]
fn a_held_exec_runs_once_after_the_update() {
    let daemon = Daemon::new("reconnect-held");
    fs::write(daemon.0.join("config.toml"), "[builds]\nmachine_cpu = 100\n").unwrap();
    let repo = app(&daemon, &[]);
    drop(start(&daemon, &repo, &["exec", "--name", "hold", "--", "sleep", "60"]));
    let updating = waiting_update(&daemon, &build(&daemon, "second", 60), &["--json"]);
    let script = "echo ran >> ran";
    let args = ["exec", "--name", "late", "--wait", "--", "sh", "-c", script];
    let asked = relay(&daemon);
    let mut late = open(&daemon, &repo, &args);
    until("it has asked", || asked("exec") == 1);
    assert!(late.try_wait().unwrap().is_none(), "it is held");
    assert!(!repo.join("ran").exists(), "it is held");
    drop(start(&daemon, &repo, &["stop", "hold"]));
    let done = updating.wait_with_output().unwrap();
    let moved: Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!(moved["updated"], true, "{moved}");
    let out = late.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_to_string(repo.join("ran")).unwrap(), "ran\n", "once");
    assert_eq!(asked("exec"), 2, "it was refused and asked again");
    drop(daemon);
}

#[test]
fn the_time_limit_of_a_wait_counts_through_an_update() {
    let daemon = Daemon::new("reconnect-limit");
    let repo = app(&daemon, &[("quiet", "sleep 60")]);
    drop(start(&daemon, &repo, &["run", "quiet"]));
    drop(pid_of(&daemon, "quiet"));
    let asked = relay(&daemon);
    let began = Instant::now();
    let args = ["wait", "--until", "exited", "--timeout", "10000", "quiet"];
    let wait = open(&daemon, &repo, &args);
    until("it has asked", || asked("wait") == 1);
    drop(swap(&daemon, "exec \"$REAL\" \"$@\"", || {
        thread::sleep(Duration::from_secs(6));
    }));
    let out = wait.wait_with_output().unwrap();
    let took = began.elapsed();
    drop(daemon);
    let error = error_of(&out);
    assert_eq!(error["code"], "timeout", "{error}");
    let still: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(still["still"].as_str().unwrap().contains(" still running "), "{still}");
    assert!(took >= Duration::from_secs(10), "it waited its whole limit: {took:?}");
    assert!(took < Duration::from_secs(15), "and not from the start again: {took:?}");
    assert_eq!(asked("wait"), 2, "it was refused and asked again");
}

#[test]
fn a_queued_dib_is_granted_once_after_the_update() {
    let daemon = Daemon::new("reconnect-dib");
    let repo = app(&daemon, &[]);
    let (held, dib) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
    assert!(held, "{dib}");
    let port = dib["port"].to_string();
    let args = ["dibs", "acquire", "port", "--preferred", &port, "--wait"];
    let asked = relay(&daemon);
    let mut queued = open(&daemon, &repo, &args);
    until("it has asked", || asked("lease.acquire") == 1);
    drop(swap(&daemon, "exec \"$REAL\" \"$@\"", || {}));
    let dibs = || frame_of(&daemon, "status")["result"]["leases"].take();
    assert_eq!(dibs().as_array().unwrap().len(), 1, "{}", dibs());
    assert!(queued.try_wait().unwrap().is_none(), "it still waits");
    let (freed, answer) = daemon.collie("t:p2", &["dibs", "release", &dib["id"].to_string()]);
    assert!(freed, "{answer}");
    assert_eq!(ended_with(queued)["port"], dib["port"]);
    let left = dibs();
    assert_eq!(left.as_array().unwrap().len(), 1, "{left}");
    assert_eq!((&left[0]["holder"], &left[0]["port"]), (&json!("t:p1"), &dib["port"]));
    assert_eq!(asked("lease.acquire"), 2, "it was refused and asked again");
    drop(daemon);
}

#[test]
fn events_start_over_after_an_update() {
    let daemon = Daemon::new("reconnect-events");
    let repo = app(&daemon, &[]);
    assert!(daemon.collie("t:p1", &["status"]).0, "`events` starts no daemon");
    let (ok, first) = daemon.collie("t:p1", &["events", "--timeout", "1s"]);
    assert!(ok, "{first}");
    let cursor = first["cursor"].as_str().unwrap();
    let asked = relay(&daemon);
    let mut events = open(&daemon, &repo, &["events", "--since", cursor, "--timeout", "60s"]);
    until("it has asked", || asked("events") == 1);
    assert!(events.try_wait().unwrap().is_none(), "nothing changed yet");
    drop(swap(&daemon, "exec \"$REAL\" \"$@\"", || {}));
    let message = ended_with(events);
    assert_eq!(message["reset"], true, "{message}");
    assert_eq!(asked("events"), 2, "it was refused and asked again");
    drop(daemon);
}

#[test]
fn a_new_build_that_dies_ends_every_waiting_command_and_no_daemon_starts() {
    let daemon = Daemon::new("reconnect-dies");
    let repo = app(&daemon, &[("quiet", "sleep 120")]);
    drop(start(&daemon, &repo, &["run", "quiet"]));
    drop(pid_of(&daemon, "quiet"));
    drop(start(&daemon, &repo, &["exec", "--name", "hold", "--", "sleep", "60"]));
    let script = "case \"$*\" in *--resume*) exit 1;; esac
        exec \"$REAL\" \"$@\"";
    let binary = fake(&daemon, "new", script);
    let outs = thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&daemon, &binary));
        until("the update waits", || {
            frame_of(&daemon, "status")["result"]["update"].is_object()
        });
        let asked = relay(&daemon);
        let clients = [
            &["wait", "--until", "exited", "quiet"][..],
            &["logs", "--follow", "quiet"],
            &["exec", "--name", "late", "--wait", "--", "touch", "late"],
        ]
        .map(|args| open(&daemon, &repo, args));
        until("all have asked", || {
            ["wait", "logs", "exec"].iter().all(|method| asked(method) == 1)
        });
        drop(start(&daemon, &repo, &["stop", "hold"]));
        assert_eq!(asking.join().unwrap().len(), 1, "it went ahead");
        clients.map(|client| client.wait_with_output().unwrap())
    });
    let sock = daemon.0.join("collie.sock");
    assert!(UnixStream::connect(&sock).is_err(), "no daemon was started");
    assert!(daemon.collie("t:p1", &["status"]).0, "the next command starts one");
    drop(daemon);
    for out in &outs {
        let error = error_of(out);
        assert_eq!(error["code"], "unavailable", "{error}");
        assert!(error["message"].as_str().unwrap().starts_with(LOST), "{error}");
    }
    assert!(!repo.join("late").exists(), "the held run never started");
}

#[test]
fn a_stopped_daemon_ends_a_wait_and_a_follow_and_stays_stopped() {
    let daemon = Daemon::new("reconnect-stop");
    let repo = app(&daemon, &[("quiet", "sleep 120")]);
    drop(start(&daemon, &repo, &["run", "quiet"]));
    drop(pid_of(&daemon, "quiet"));
    let asked = relay(&daemon);
    let mut clients = [
        &["wait", "--until", "exited", "quiet"][..],
        &["logs", "--follow", "quiet"],
    ]
    .map(|args| open(&daemon, &repo, args));
    until("both have asked", || asked("wait") == 1 && asked("logs") == 1);
    assert!(daemon.collie("t:p1", &["daemon", "stop"]).0, "it stops");
    until("both end", || {
        clients.iter_mut().all(|client| client.try_wait().unwrap().is_some())
    });
    assert_eq!((asked("wait"), asked("logs")), (1, 1), "neither asked again");
    let sock = daemon.0.join("collie.sock");
    assert!(UnixStream::connect(&sock).is_err(), "no daemon was started");
    drop(daemon);
}

fn accepted(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let mut stream = None;
    until("a client connects", || {
        stream = listener.accept().ok();
        stream.is_some()
    });
    let (accepted, _) = stream.unwrap();
    accepted.set_nonblocking(false).unwrap();
    accepted
}

fn answers(listener: &UnixListener, frame: &Value) -> Value {
    let stream = accepted(listener);
    let mut line = String::new();
    _ = BufReader::new(&stream).read_line(&mut line).unwrap();
    writeln!(&stream, "{frame}").unwrap();
    serde_json::from_str(&line).unwrap()
}

fn comes_back(sock: &Path) -> UnixListener {
    let next = sock.with_extension("next");
    let listener = UnixListener::bind(&next).unwrap();
    fs::rename(next, sock).unwrap();
    listener
}

#[test]
fn a_refused_connection_is_tried_again_and_a_missing_socket_is_not() {
    let daemon = Daemon::new("reconnect-listener");
    let repo = app(&daemon, &[]);
    let sock = daemon.0.join("collie.sock");
    let refusal = json!({"id": 1_i32, "built": u64::MAX,
        "error": {"code": "unavailable", "message": "moving"},
        "resend": {"target": "web-1", "timeout_ms": 60_000_i32}});
    let args = ["wait", "--until", "exited", "--timeout", "90000", "web"];

    let listener = UnixListener::bind(&sock).unwrap();
    let waiting = open(&daemon, &repo, &args);
    let first = answers(&listener, &refusal)["params"].take();
    assert_eq!(first["target"], "web");
    drop(listener);
    thread::sleep(Duration::from_secs(1));
    let stream = accepted(&comes_back(&sock));
    let mut requests = BufReader::new(&stream).lines();
    let probe: Value = serde_json::from_str(&requests.next().unwrap().unwrap()).unwrap();
    assert_eq!(probe["method"], "status");
    writeln!(&stream, "{}", json!({"id": 1_i32, "result": {}})).unwrap();
    let again: Value = serde_json::from_str(&requests.next().unwrap().unwrap()).unwrap();
    writeln!(
        &stream,
        "{}",
        json!({"id": 1_i32, "built": u64::MAX, "result": {"id": "web-1"}})
    )
    .unwrap();
    assert_eq!(ended_with(waiting), json!({"id": "web-1"}));
    assert_eq!(
        (&again["method"], &again["params"]["target"]),
        (&json!("wait"), &json!("web-1"))
    );
    assert_eq!(again["params"]["until"], "exited", "the rest stays as it was");
    let left = again["params"]["timeout_ms"].as_u64().unwrap();
    assert!((1..=59_000).contains(&left), "less the time without a daemon: {left}");

    fs::remove_file(&sock).unwrap();
    let last = UnixListener::bind(&sock).unwrap();
    let gone = open(&daemon, &repo, &args);
    let stream_of_gone = accepted(&last);
    fs::remove_file(&sock).unwrap();
    let began = Instant::now();
    writeln!(&stream_of_gone, "{refusal}").unwrap();
    let error = error_of(&gone.wait_with_output().unwrap());
    assert!(began.elapsed() < Duration::from_secs(10), "at once");
    assert_eq!(error["code"], "unavailable", "{error}");
    assert!(error["message"].as_str().unwrap().starts_with(LOST), "{error}");
    assert!(!sock.exists(), "no daemon was started");
    drop(daemon);
}

#[test]
fn a_daemon_that_dies_after_it_came_back_is_said_to_have_closed_the_connection() {
    let daemon = Daemon::new("reconnect-closes");
    let repo = app(&daemon, &[]);
    let sock = daemon.0.join("collie.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let running = open(&daemon, &repo, &["exec", "--name", "late", "--wait", "--", "true"]);
    let refusal = json!({"id": 1_i32, "built": u64::MAX,
        "error": {"code": "unavailable", "message": "moving"}, "resend": {}});
    assert_eq!(answers(&listener, &refusal)["method"], "exec");
    let status = json!({"id": 1_i32, "built": u64::MAX, "result": {}});
    assert_eq!(answers(&listener, &status)["method"], "status");
    drop(listener);
    let error = error_of(&running.wait_with_output().unwrap());
    assert_eq!(error["message"], "daemon closed the connection", "{error}");
    drop(daemon);
}

#[test]
fn a_command_whose_answer_was_cut_off_says_to_run_it_again() {
    let daemon = Daemon::new("reconnect-cut");
    let listener = UnixListener::bind(daemon.0.join("collie.sock")).unwrap();
    let reading = open(&daemon, &daemon.0, &["logs", "--all", "web"]);
    let stream = accepted(&listener);
    let mut request = String::new();
    _ = BufReader::new(&stream).read_line(&mut request).unwrap();
    write!(&stream, "{{\"id\":1,\"result\":{{\"records\":[{{\"line\":\"a").unwrap();
    drop(stream);
    let out = reading.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "nothing that looks like the answer");
    let message = "the daemon's answer was cut off, as when nothing reads it for 5 s during an \
        update; run it again";
    assert_eq!(error_of(&out)["message"], message);
    drop(daemon);
}

#[test]
fn a_request_the_daemon_did_not_read_before_it_closed_runs_once_after_the_update() {
    for (name, last) in [
        ("reconnect-unread", "exec \"$REAL\" \"$@\""),
        ("reconnect-unread-back", "exit 1"),
    ] {
        let daemon = Daemon::new(name);
        let repo = app(&daemon, &[]);
        assert!(daemon.collie("t:p1", &["status"]).0, "it runs");
        let sock = daemon.0.join("collie.sock");
        let behind = daemon.0.join("behind.sock");
        fs::rename(&sock, &behind).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        let args = [
            "exec",
            "--name",
            "late",
            "--wait",
            "--",
            "sh",
            "-c",
            "echo ran >> ran",
        ];
        let late = open(&daemon, &repo, &args);
        let client = accepted(&listener);
        let mut request = String::new();
        _ = BufReader::new(&client).read_line(&mut request).unwrap();
        let server = UnixStream::connect(&behind).unwrap();
        fs::rename(&behind, &sock).unwrap();
        drop(swap(&daemon, last, || {
            drop((&server).write_all(request.as_bytes()));
            drop(io::copy(&mut &server, &mut &client));
        }));
        drop((client, server));
        let out = late.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fs::read_to_string(repo.join("ran")).unwrap(), "ran\n", "once");
        drop(daemon);
    }
}

#[test]
fn a_command_that_could_not_send_its_whole_request_sends_it_to_the_next_build() {
    let daemon = Daemon::new("reconnect-half-sent");
    let sock = daemon.0.join("collie.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    // More than a socket holds, so the command is still sending when the connection closes.
    let long = "x".repeat(100_000);
    let mut args = vec!["exec", "--name", "late", "--", "true"];
    args.extend([long.as_str(); 5]);
    let late = open(&daemon, &daemon.0, &args);
    let refusal = json!({"id": null, "built": u64::MAX,
        "error": {"code": "unavailable", "message": "moving"}, "resend": {}});
    writeln!(accepted(&listener), "{refusal}").unwrap();
    drop(listener);
    let stream = accepted(&comes_back(&sock));
    let mut requests = BufReader::new(&stream).lines();
    let probe: Value = serde_json::from_str(&requests.next().unwrap().unwrap()).unwrap();
    assert_eq!(probe["method"], "status");
    writeln!(&stream, "{}", json!({"id": 1_i32, "result": {}})).unwrap();
    let again: Value = serde_json::from_str(&requests.next().unwrap().unwrap()).unwrap();
    assert_eq!((&again["method"], &again["params"]["name"]), (&json!("exec"), &json!("late")));
    writeln!(
        &stream,
        "{}",
        json!({"id": 1_i32, "built": u64::MAX, "result": {"id": "late-1"}})
    )
    .unwrap();
    assert_eq!(ended_with(late), json!({"id": "late-1"}));
    drop(daemon);
}

#[test]
fn the_time_limit_of_a_wait_the_daemon_did_not_read_goes_on_counting() {
    let daemon = Daemon::new("reconnect-unread-limit");
    let repo = app(&daemon, &[]);
    let sock = daemon.0.join("collie.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let args = ["wait", "--until", "exited", "--timeout", "90000", "web"];
    let waiting = open(&daemon, &repo, &args);
    let refusal = json!({"id": null, "built": u64::MAX,
        "error": {"code": "unavailable", "message": "moving"}, "resend": {}});
    let first = answers(&listener, &refusal)["params"]["timeout_ms"].as_u64().unwrap();
    drop(listener);
    thread::sleep(Duration::from_secs(1));
    let stream = accepted(&comes_back(&sock));
    let mut requests = BufReader::new(&stream).lines();
    drop(requests.next().unwrap().unwrap());
    writeln!(&stream, "{}", json!({"id": 1_i32, "result": {}})).unwrap();
    let again: Value = serde_json::from_str(&requests.next().unwrap().unwrap()).unwrap();
    let left = again["params"]["timeout_ms"].as_u64().unwrap();
    assert!(left < first, "{left} ms of {first} are left");
    writeln!(&stream, "{}", json!({"id": 1_i32, "built": u64::MAX, "result": {}})).unwrap();
    drop(waiting.wait_with_output().unwrap());
    drop(daemon);
}

#[test]
fn a_silent_connection_is_told_to_send_again_by_an_update_but_not_by_a_stop() {
    let daemon = Daemon::new("reconnect-silent");
    assert!(daemon.collie("t:p1", &["status"]).0, "it runs");
    let silent = || {
        let stream = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        stream
    };
    let told = |stream: UnixStream| {
        BufReader::new(stream).lines().map_while(Result::ok).collect::<Vec<String>>()
    };
    let mut half = silent();
    half.write_all(b"{\"id\":1,\"method\":\"exec\"").unwrap();
    let updated = [silent(), half];
    drop(swap(&daemon, "exec \"$REAL\" \"$@\"", || {}));
    for stream in updated {
        let lines = told(stream);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let frame: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!((&frame["id"], &frame["resend"]), (&Value::Null, &json!({})), "{frame}");
        assert_eq!(frame["error"]["code"], "unavailable", "{frame}");
    }
    let stopped = silent();
    assert!(daemon.collie("t:p1", &["daemon", "stop"]).0, "it stops");
    assert_eq!(told(stopped), Vec::<String>::new(), "nothing to send again to");
    drop(daemon);
}

#[test]
fn a_stop_does_not_pass_a_daemon_that_did_not_come_back_for_none() {
    let daemon = Daemon::new("reconnect-stop-lost");
    let sock = daemon.0.join("collie.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let stopping = open(&daemon, &daemon.0, &["daemon", "stop"]);
    let stream = accepted(&listener);
    fs::remove_file(&sock).unwrap();
    let refusal = json!({"id": 1_i32, "built": u64::MAX,
        "error": {"code": "unavailable", "message": "moving"}, "resend": {}});
    writeln!(&stream, "{refusal}").unwrap();
    let error = error_of(&stopping.wait_with_output().unwrap());
    assert_eq!(error["code"], "unavailable", "{error}");
    assert!(error["message"].as_str().unwrap().starts_with(LOST), "{error}");
    drop(daemon);
}

#[test]
fn an_update_reports_no_loss_after_a_short_refusal() {
    let daemon = Daemon::new("reconnect-probe");
    let sock = daemon.0.join("collie.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let updating = open(&daemon, &daemon.0, &["daemon", "update"]);
    let from = json!({"version": "0.3.0", "built": i64::MAX});
    let kept = json!(["web-1"]);
    let swapping = json!({"id": 1_i32, "event": "swapping", "pid": 7_i32,
        "data": {"kept": kept, "from": from}});
    assert_eq!(answers(&listener, &swapping)["method"], "daemon.update");
    drop(listener);
    thread::sleep(Duration::from_secs(1));
    let status = json!({"id": 1_i32, "built": u64::MAX, "result": {"pid": 7_i32}});
    assert_eq!(answers(&comes_back(&sock), &status)["method"], "status");
    let moved = ended_with(updating);
    assert_eq!((&moved["updated"], &moved["kept"]), (&json!(true), &kept), "{moved}");
    drop(daemon);
}
