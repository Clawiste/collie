use crate::harness::{Daemon, PATIENCE, until};
use crate::update::{
    COUNT, app, build, built, daemon_pid, frame_of, kill, pid_of, row, start, update,
};
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[test]
fn waiting_clients_are_told_to_run_it_again() {
    let daemon = Daemon::new("update-clients");
    let repo = app(&daemon, &[("count", COUNT)]);
    let id = start(&daemon, &repo, &["run", "count"])["id"].take();
    let (held, dib) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
    assert!(held, "{dib}");
    let port = json!({"resource": "port", "preferred": dib["port"], "wait": true});
    let mut limited_port = port.clone();
    limited_port["timeout_ms"] = 60_000_i32.into();
    let waiting = [
        ("wait", json!({"target": "count", "until": "exited"})),
        ("wait", json!({"target": "count", "until": "exited", "timeout_ms": 60_000_i32})),
        ("logs", json!({"target": "count", "follow": true})),
        ("subscribe", json!({})),
        ("lease.acquire", port),
        ("lease.acquire", limited_port),
    ];
    // Sent before the update connects, so the daemon takes them up before it.
    let mut clients = waiting.map(|(method, mut params)| {
        params["holder"] = "t:p1".into();
        params["cwd"] = repo.to_str().into();
        let mut stream = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        writeln!(stream, "{}", json!({"id": 1_i32, "method": method, "params": params})).unwrap();
        (method, BufReader::new(stream))
    });
    let first = next_answer(&mut clients[2].1);
    assert_eq!(first["event"], "log", "the follow shows a line: {first}");
    let (ok, moved) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{moved}");
    let mut resends = vec![];
    for (method, stream) in clients {
        let mut frames = stream
            .lines()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
        let refused = frames.find(|frame| !frame["error"].is_null()).unwrap();
        assert_eq!(
            refused["error"],
            json!({"code": "unavailable",
                "message": "the daemon is moving to another build; run it again"}),
            "{method}"
        );
        resends.push(refused["resend"].clone());
    }
    for limited in [1, 5] {
        let left = resends[limited]["timeout_ms"].take().as_u64().unwrap();
        assert!((1..60_000).contains(&left), "{left} ms are left");
    }
    let cursor = resends[2]["resume"].take();
    let (run, offset) = cursor.as_str().unwrap().split_once('@').unwrap();
    assert_eq!(run, id.as_str().unwrap());
    assert!(offset.parse::<u64>().unwrap() > 0, "where the follow was: {cursor}");
    let expected = [
        json!({"target": id}),
        json!({"target": id, "timeout_ms": null}),
        json!({"resume": null}),
        Value::Null,
        json!({}),
        json!({"timeout_ms": null}),
    ];
    assert_eq!(resends, expected);
    let dibs = frame_of(&daemon, "status")["result"]["leases"].take();
    assert_eq!(dibs.as_array().unwrap().len(), 1, "the refused waiter holds nothing: {dibs}");
    assert_eq!(dibs[0]["holder"], "t:p2");
    drop(daemon);
}

#[test]
fn a_client_that_reads_nothing_during_an_update_finds_its_answer_after_it() {
    let daemon = Daemon::new("update-unread");
    let flood = "i=0; while :; do i=$((i+1)); printf '%01000d\\n' $i; \
        [ $((i % 20)) = 0 ] && sleep 0.02; done";
    let repo = app(&daemon, &[("flood", flood)]);
    let id = start(&daemon, &repo, &["run", "flood"])["id"].take();
    let log = daemon.0.join("logs").join(format!("{}.log", id.as_str().unwrap()));
    let written = || fs::metadata(&log).map_or(0, |file| file.len());
    until("the log is more than a socket holds", || written() > 1_000_000);
    let start_of_log = format!("{}@0", id.as_str().unwrap());
    let asking = [
        ("logs", json!({"target": "flood", "follow": true, "tail": 1_i32})),
        ("logs", json!({"target": "flood", "follow": true, "tail": 900_i32})),
        ("logs", json!({"follow": true, "since": start_of_log})),
        ("subscribe", json!({})),
    ];
    let ask = |method: &str, params: &Value| {
        let mut request = json!({"id": 1_i32, "method": method, "params": params});
        request["params"]["holder"] = "t:p1".into();
        request["params"]["cwd"] = repo.to_str().into();
        let mut stream = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        writeln!(stream, "{request}").unwrap();
        BufReader::new(stream)
    };
    let clients = asking.map(|(method, params)| {
        let stream = ask(method, &params);
        (method, params, stream)
    });
    let before = written();
    until("every client's socket is full", || written() > before.saturating_add(1_000_000));
    let (ok, moved) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{moved}");
    let number = |frame: &Value| frame["data"]["line"].as_str()?.parse::<u64>().ok();
    for (method, params, stream) in clients {
        let mut frames: Vec<Value> = stream
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).expect("a whole line"))
            .collect();
        let refused = frames.pop().unwrap();
        assert_eq!(
            refused["error"],
            json!({"code": "unavailable",
                "message": "the daemon is moving to another build; run it again"}),
            "{method} {params}"
        );
        if method == "logs" {
            let resume = json!({"follow": true, "resume": refused["resend"]["resume"]});
            frames.push(next_answer(&mut ask(method, &resume)));
            let shown: Vec<u64> = frames.iter().filter_map(number).collect();
            let first = *shown.first().unwrap();
            assert!(shown.len() > 1, "{params}: it shows lines before and after the update");
            assert!(shown.iter().copied().eq((first..).take(shown.len())), "{params}: {shown:?}");
        }
    }
    drop(daemon);
}

/// A run whose whole log is an answer of more than 12 MB. A socket takes at most 8 MB of it: Linux
/// doubles the 4 MB of `SO_SNDBUF` that an update asks for.
fn flooded(daemon: &Daemon) -> Value {
    let flood = "yes \"$(printf '%01000d' 0)\" | head -n 12000; exec sleep 600";
    let repo = app(daemon, &[("flood", flood)]);
    let id = start(daemon, &repo, &["run", "flood"])["id"].take();
    let log = daemon.0.join("logs").join(format!("{}.log", id.as_str().unwrap()));
    until("the log is long", || {
        fs::metadata(&log).is_ok_and(|file| file.len() > 12_000_000)
    });
    id
}

#[test]
fn an_update_goes_on_without_clients_that_read_nothing_of_their_answer() {
    let daemon = Daemon::new("update-stalled");
    let id = flooded(&daemon);
    let mut clients = vec![
        held(&daemon, "logs", &json!({"process": id, "tail": 250_i32})),
        held(&daemon, "logs", &json!({"process": id, "all": true})),
    ];
    let binary = build(&daemon, "second", 60);
    let (done, updated) = mpsc::channel();
    let (ok, answer) = thread::scope(|scope| {
        drop(scope.spawn(|| done.send(update(&daemon, &binary))));
        let moved = updated.recv_timeout(PATIENCE);
        if moved.is_err() {
            clients.clear();
        }
        moved.expect("the update doesn't wait until they read")
    });
    assert!(ok, "{answer}");
    let whole = next_answer(&mut clients[0]);
    assert_eq!(whole["result"]["records"].as_array().unwrap().len(), 250, "a whole answer");
    let mut cut = vec![];
    _ = clients[1].read_until(b'\n', &mut cut).unwrap();
    let start = String::from_utf8_lossy(&cut[..cut.len().min(200)]);
    let end = String::from_utf8_lossy(&cut[cut.len().saturating_sub(200)..]);
    let got = format!("{} bytes: {start:?} \u{2026} {end:?}", cut.len());
    assert!(cut.starts_with(b"{"), "a part of the answer came, not {got}");
    assert!(!cut.ends_with(b"\n"), "no whole line, so the client can tell it was cut: {got}");
    drop(daemon);
}

#[test]
fn an_update_goes_on_though_a_client_keeps_its_connection_open_after_its_answer() {
    let daemon = Daemon::new("update-idle");
    assert!(daemon.collie("t:p1", &["daemon"]).0, "a daemon starts");
    let mut client = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
    client.set_read_timeout(Some(PATIENCE)).unwrap();
    writeln!(client, "{}", json!({"id": 1_i32, "method": "status", "params": {}})).unwrap();
    let mut answers = BufReader::new(client);
    assert_eq!(next_answer(&mut answers)["id"], 1_i32, "it has its answer");
    let binary = build(&daemon, "second", 60);
    let (done, updated) = mpsc::channel();
    let (ok, moved) = thread::scope(|scope| {
        drop(scope.spawn(|| done.send(update(&daemon, &binary))));
        let over = updated.recv_timeout(PATIENCE);
        if over.is_err() {
            drop(answers);
        }
        over.expect("the update doesn't wait until the client closes its connection")
    });
    assert!(ok, "{moved}");
    assert_eq!(moved["updated"], true, "{moved}");
    drop(daemon);
}

#[test]
fn an_update_waits_for_a_client_that_reads_its_answer_slowly() {
    let daemon = Daemon::new("update-slow");
    let id = flooded(&daemon);
    let mut slow = held(&daemon, "logs", &json!({"process": id, "all": true}));
    let (hurry, hurried) = mpsc::channel();
    let reading = thread::spawn(move || {
        let mut line = vec![];
        while hurried.try_recv().is_err() {
            let at = line.len();
            line.resize(at.saturating_add(16_000), 0);
            slow.read_exact(&mut line[at..]).unwrap();
            thread::sleep(Duration::from_millis(200));
        }
        _ = slow.read_until(b'\n', &mut line).unwrap();
        line
    });
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &["--json"]);
    thread::sleep(Duration::from_secs(8));
    let early = updating.try_wait().unwrap();
    hurry.send(()).unwrap();
    let line = reading.join().unwrap();
    assert_eq!(early, None, "it waits longer than for a client that reads nothing");
    assert!(line.ends_with(b"\n"), "the line is whole");
    let answer: Value = serde_json::from_slice(&line).unwrap();
    assert!(answer["result"]["records"].as_array().unwrap().len() > 11_000, "the whole log");
    let done = updating.wait_with_output().unwrap();
    let moved: Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!(moved["updated"], true, "{moved}");
    drop(daemon);
}

#[test]
fn a_docker_that_never_answers_does_not_block_an_update() {
    let daemon = Daemon::new("update-docker");
    let bin = daemon.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let asked = daemon.0.join("asked");
    let docker = format!("#!/bin/sh\ntouch '{}'\nexec sleep 120\n", asked.display());
    fs::write(bin.join("docker"), docker).unwrap();
    fs::set_permissions(bin.join("docker"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), env::var("PATH").unwrap());
    let up = daemon.cmd("t:p1", &["daemon"]).env("PATH", path).output().unwrap();
    assert!(up.status.success(), "{up:?}");
    until("docker was asked", || asked.exists());
    let began = Instant::now();
    let (ok, moved) = update(&daemon, &build(&daemon, "second", 60));
    drop(daemon);
    assert!(ok, "{moved}");
    assert!(began.elapsed() < Duration::from_secs(60), "it waited for docker to end");
}

#[test]
fn an_update_with_nothing_to_do_says_why() {
    let daemon = Daemon::new("update-nothing");
    let this = Path::new(env!("CARGO_BIN_EXE_collie"));
    let none = json!({"updated": false, "running": false});
    assert_eq!(update(&daemon, this), (true, none));
    assert!(!daemon.0.join("collie.sock").exists(), "no daemon was started");

    assert!(daemon.collie("t:p1", &["daemon"]).0, "a daemon starts");
    let current = json!({"updated": false, "running": true,
        "version": env!("CARGO_PKG_VERSION"), "built": built(&daemon)});
    assert_eq!(update(&daemon, this), (true, current));
    drop(daemon);
}

pub(crate) fn waiting_update(daemon: &Daemon, binary: &Path, args: &[&str]) -> Child {
    let mut cmd = Command::new(binary);
    _ = cmd.args(["daemon", "update"]).args(args).current_dir(&daemon.0);
    for (key, value) in daemon.cmd("t:p9", &[]).get_envs() {
        _ = match value {
            Some(set) => cmd.env(key, set),
            None => cmd.env_remove(key),
        };
    }
    let said = File::create(daemon.0.join("said")).unwrap();
    let child = cmd.stdout(Stdio::piped()).stderr(said).spawn().unwrap();
    until("the update waits", || {
        frame_of(daemon, "status")["result"]["update"]["holder"] == "t:p9"
    });
    child
}

fn next_answer(answers: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    _ = answers.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_default()
}

/// Sends the request together with a `status`, whose answer says that the daemon has read both.
fn held(daemon: &Daemon, method: &str, params: &Value) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let status = json!({"id": 0_i32, "method": "status", "params": {}});
    let request = json!({"id": 1_i32, "method": method, "params": params});
    stream.write_all(format!("{status}\n{request}\n").as_bytes()).unwrap();
    let mut answers = BufReader::new(stream);
    assert_eq!(next_answer(&mut answers)["id"], 0_i32);
    answers
}

fn sleeps(name: &str, repo: &Path) -> Value {
    json!({"name": name, "args": ["sleep", "600"], "holder": "t:p1", "cwd": repo})
}

pub(crate) fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    u64::try_from(since.as_millis()).unwrap()
}

fn targets(daemon: &Daemon) -> Vec<String> {
    let status = frame_of(daemon, "status")["result"].take();
    let procs = status["processes"].as_array().unwrap().iter();
    procs.map(|proc| proc["target"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn a_cancelled_update_starts_the_runs_it_held_once() {
    let daemon = Daemon::new("update-cancelled");
    let repo = app(&daemon, &[("quiet", "sleep 600")]);
    let run = start(&daemon, &repo, &["exec", "--name", "hold", "--", "sleep", "600"]);
    let own = (daemon_pid(&daemon), built(&daemon));
    let binary = build(&daemon, "second", 60);
    let mut updating = waiting_update(&daemon, &binary, &[]);

    let update_of = || frame_of(&daemon, "status")["result"]["update"].take();
    let id = run["id"].as_str().unwrap();
    let mut waits = update_of();
    assert!(waits.as_object_mut().unwrap().remove("since").unwrap().is_u64());
    let hold = json!({"id": id, "target": "hold", "holder": "t:p1", "device": null});
    assert_eq!(waits, json!({"holder": "t:p9", "holds_runs": true, "for": [hold]}));
    let mut status = Command::new(&binary);
    for (key, value) in daemon.cmd("t:p1", &[]).get_envs() {
        if let Some(set) = value {
            _ = status.env(key, set);
        }
    }
    let text = status.arg("status").current_dir(&repo).output().unwrap().stdout;
    let shown = String::from_utf8(text).unwrap();
    let line = format!("update: waiting for {id} (t:p1); new runs are held");
    assert_eq!(shown.lines().last(), Some(line.as_str()), "{shown}");
    let (second, refused) = update(&daemon, &binary);
    assert!(!second, "{refused}");
    let busy = "another `collie daemon update` is under way (t:p9)";
    assert_eq!(refused["error"], json!({"code": "busy", "message": busy}));

    drop(held(&daemon, "exec", &sleeps("left", &repo)));
    let quiet = json!({"target": "quiet", "holder": "t:p1", "cwd": repo});
    let mut kept_out = held(&daemon, "run", &quiet);
    let (granted, dib) = daemon.collie("t:p1", &["dibs", "acquire", "port"]);
    assert!(granted, "a port needs no new run: {dib}");

    let cancelled = now_ms();
    kill("-INT", &updating.id().to_string());
    assert!(!updating.wait().unwrap().success());
    let started = next_answer(&mut kept_out);
    assert!(started["result"]["id"].is_string(), "the held run starts: {started}");
    drop(pid_of(&daemon, "quiet"));
    assert!(row(&daemon, "quiet")["since"].as_u64().unwrap() >= cancelled, "only then");
    assert_eq!(targets(&daemon), ["hold", "quiet"], "once, and none whose client left");
    assert_eq!(update_of(), Value::Null, "no update waits");
    assert_eq!((daemon_pid(&daemon), built(&daemon)), own, "the same build goes on");
    let said = fs::read_to_string(daemon.0.join("said")).unwrap();
    let told = format!("waiting for {id} (t:p1); new runs are held, Ctrl-C cancels");
    assert!(said.lines().any(|told_line| told_line == told), "{said}");
    drop(daemon);
}

#[test]
fn a_cancelled_update_starts_no_run_whose_client_left() {
    let daemon = Daemon::new("update-left");
    let repo = app(&daemon, &[]);
    drop(start(&daemon, &repo, &["exec", "--name", "hold", "--", "sleep", "600"]));
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let mut kept_out = held(&daemon, "exec", &sleeps("kept", &repo));
    let mut listening = held(&daemon, "exec", &sleeps("listening", &repo));
    listening.get_ref().shutdown(Shutdown::Write).unwrap();
    let told = next_answer(&mut listening);
    assert_eq!(told["error"]["code"], "timeout", "it closed only its sending side: {told}");
    for turn in 0_i32..150_i32 {
        let mut client = held(&daemon, "exec", &sleeps(&format!("left-{turn}"), &repo));
        if turn % 2_i32 == 0_i32 {
            writeln!(client.get_mut(), "{}", json!({"id": 2_i32, "method": "status"})).unwrap();
        }
    }

    kill("-INT", &updating.id().to_string());
    assert!(!updating.wait().unwrap().success());
    let started = next_answer(&mut kept_out);
    assert!(started["result"]["id"].is_string(), "the held run starts: {started}");
    drop(start(&daemon, &repo, &["exec", "--name", "later", "--", "sleep", "600"]));
    assert_eq!(targets(&daemon), ["hold", "kept", "later"], "none whose client left");
    drop(daemon);
}

#[test]
fn a_waiting_update_goes_on_once_nothing_is_in_the_way() {
    let daemon = Daemon::new("update-waits");
    let repo = app(&daemon, &[("quiet", "sleep 600")]);
    drop(start(&daemon, &repo, &["run", "quiet"]));
    drop(pid_of(&daemon, "quiet"));
    let before = row(&daemon, "quiet");
    drop(start(&daemon, &repo, &["exec", "--name", "hold", "--", "sleep", "600"]));
    let updating = waiting_update(&daemon, &build(&daemon, "second", 60), &["--json"]);
    let dib = |resource: &str| json!({"resource": resource, "holder": "t:p1", "cwd": repo});
    let requests = [
        ("exec", sleeps("late", &repo)),
        ("lease.acquire", dib("simulator")),
        ("lease.acquire", dib("postgres")),
        ("lease.acquire", dib("redis")),
    ];
    let waiting = requests.map(|(method, params)| {
        let answers = held(&daemon, method, &params);
        (params, answers)
    });
    let (stopped, answer) = daemon.collie_in(&repo, &["stop", "hold"]);
    assert!(stopped, "a stop is not held: {answer}");
    let done = updating.wait_with_output().unwrap();
    let moved: Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!((&moved["updated"], &moved["kept"]), (&json!(true), &json!([before["id"]])));
    let said = fs::read_to_string(daemon.0.join("said")).unwrap();
    assert_eq!(said, "", "nothing about the wait with --json");
    for (params, mut answers) in waiting {
        let refused = next_answer(&mut answers);
        assert_eq!(
            refused["error"],
            json!({"code": "unavailable", "message": "the daemon is moving to another build and \
                started nothing; run it again"}),
            "{params}"
        );
        assert_eq!(refused["resend"], json!({}), "{params}");
    }
    assert_eq!(row(&daemon, "quiet"), before);
    assert!(!targets(&daemon).contains(&"late".into()), "it started nothing");
    drop(daemon);
}

#[test]
fn a_job_the_update_waits_for_may_start_a_run_and_take_a_database() {
    let daemon = Daemon::new("update-inner");
    fs::write(daemon.0.join("config.toml"), "[builds]\nmachine_cpu = 100\n").unwrap();
    let bin = daemon.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let docker = "#!/bin/sh\ncase \"$1\" in exec) echo PONG;; esac\n";
    fs::write(bin.join("docker"), docker).unwrap();
    fs::set_permissions(bin.join("docker"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), env::var("PATH").unwrap());
    let up = daemon.cmd("t:p1", &["daemon"]).env("PATH", path).output().unwrap();
    assert!(up.status.success(), "{up:?}");
    let repo = app(&daemon, &[]);
    let tasks = "[tasks.job]\ncmd = \"sh job.sh\"\n\n[tasks.inner]\ncmd = \"sh inner.sh\"\n";
    fs::write(repo.join("collie.toml"), tasks).unwrap();
    let outer = "until [ -e go ]; do sleep 0.05; done
        \"$COLLIE\" run inner --wait && \"$COLLIE\" dibs acquire redis &&
            \"$COLLIE\" exec --name last -- touch last\n";
    fs::write(repo.join("job.sh"), outer).unwrap();
    let nested = "\"$COLLIE\" exec --name innermost --wait -- true && touch nested\n";
    fs::write(repo.join("inner.sh"), nested).unwrap();
    let mut job = daemon.cmd("t:p1", &["run", "job"]);
    // An inherited id, of a run nobody has, must not win.
    _ = job.env("COLLIE", env!("CARGO_BIN_EXE_collie")).env("COLLIE_RUN", "gone-1");
    let begun = job.current_dir(&repo).output().unwrap();
    assert!(begun.status.success(), "{begun:?}");

    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &["--json"]);
    let mut late = sleeps("late", &repo);
    late["within"] = "gone-1".into();
    let mut kept_out = held(&daemon, "exec", &late);
    fs::write(repo.join("go"), "").unwrap();
    until("the update went through", || updating.try_wait().unwrap().is_some());
    let done = updating.wait_with_output().unwrap();
    let moved: Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!(moved["updated"], true, "{moved}");
    assert_eq!(next_answer(&mut kept_out)["error"]["code"], "unavailable", "held to the end");
    assert!(repo.join("nested").exists(), "a job inside a job may start runs too");
    assert!(repo.join("last").exists(), "it got its database and went on");
    let ran = targets(&daemon);
    assert!(!ran.contains(&"late".into()), "{ran:?}");
    let dibs = frame_of(&daemon, "status")["result"]["leases"].take();
    assert!(dibs.as_array().unwrap().iter().any(|dib| dib["resource"] == "redis"), "{dibs}");
    drop(daemon);
}

#[test]
fn a_prepare_script_the_update_waits_for_may_start_a_run() {
    let daemon = Daemon::new("update-prepare");
    let repo = app(&daemon, &[]);
    fs::write(repo.join("collie.toml"), "[prepare]\ncmd = \"sh prepare.sh\"\n").unwrap();
    let script = "touch begun; until [ -e go ]; do sleep 0.05; done
        \"$COLLIE\" exec --name made --wait -- touch made\n";
    fs::write(repo.join("prepare.sh"), script).unwrap();
    let mut unknown = daemon.cmd("t:p1", &["run", "generated"]);
    _ = unknown.env("COLLIE", env!("CARGO_BIN_EXE_collie")).stderr(Stdio::null());
    let mut asking = unknown.current_dir(&repo).spawn().unwrap();
    until("the script runs", || repo.join("begun").exists());
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &["--json"]);
    fs::write(repo.join("go"), "").unwrap();
    until("the update went through", || updating.try_wait().unwrap().is_some());
    assert!(updating.wait().unwrap().success(), "it only waited for the script");
    assert!(!asking.wait().unwrap().success(), "the script made no such target");
    assert!(repo.join("made").exists(), "the run it asked for was not held");
    drop(daemon);
}

#[test]
fn an_update_from_inside_a_job_it_would_wait_for_is_refused() {
    let daemon = Daemon::new("update-inside");
    let repo = app(&daemon, &[]);
    let binary = build(&daemon, "second", 60);
    let script = "\"$0\" --json daemon update 2>refused";
    let mut job = daemon.cmd("t:p1", &["exec", "--name", "job", "--wait=20000", "--", "sh", "-c"]);
    let ended = job
        .args([script, binary.to_str().unwrap()])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(ended.status.code(), Some(1_i32), "the job ends, and failed: {ended:?}");
    let text = fs::read_to_string(repo.join("refused")).unwrap();
    let refused: Value = serde_json::from_str(&text).unwrap();
    let job_id = row(&daemon, "job")["id"].take();
    let id = job_id.as_str().unwrap();
    let message = format!(
        "{id} started this update, which would wait for {id} to end: run `collie daemon update` \
        outside it"
    );
    assert_eq!(refused["error"], json!({"code": "bad_request", "message": message}));
    assert_eq!(frame_of(&daemon, "status")["result"]["update"], Value::Null, "no update waits");
    drop(daemon);
}

#[test]
fn the_time_limit_of_a_held_run_counts_and_it_never_starts() {
    let daemon = Daemon::new("update-limit");
    let repo = app(&daemon, &[]);
    drop(start(&daemon, &repo, &["exec", "--name", "hold", "--", "sleep", "600"]));
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let mut late = daemon.cmd("t:p1", &["exec", "--name", "late", "--wait=500", "--", "true"]);
    _ = late.current_dir(&repo).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut asking = late.spawn().unwrap();
    until("its limit ran out", || asking.try_wait().unwrap().is_some());
    let out = asking.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(124_i32), "{out:?}");
    let message = "it did not start: a waiting `collie daemon update` holds new runs. Run it again";
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(error, json!({"error": {"code": "timeout", "message": message}}));
    let still: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(still, json!({"still": message}));
    kill("-INT", &updating.id().to_string());
    _ = updating.wait().unwrap();
    until("the update is over", || {
        frame_of(&daemon, "status")["result"]["update"].is_null()
    });
    drop(start(&daemon, &repo, &["exec", "--name", "next", "--", "sleep", "600"]));
    assert_eq!(targets(&daemon), ["hold", "next"], "the held run never starts");
    drop(daemon);
}

#[test]
fn a_killed_update_starts_the_runs_it_held() {
    let daemon = Daemon::new("update-killed");
    let repo = app(&daemon, &[]);
    let run = start(&daemon, &repo, &["exec", "--name", "hold", "--", "sleep", "600"]);
    let own = (daemon_pid(&daemon), built(&daemon));
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let mut kept_out = held(&daemon, "exec", &sleeps("late", &repo));
    let mut inner = sleeps("inner", &repo);
    inner["within"] = run["id"].clone();
    let let_in = next_answer(&mut held(&daemon, "exec", &inner));
    assert!(let_in["result"]["id"].is_string(), "one from inside the job starts: {let_in}");
    assert_eq!(targets(&daemon), ["hold", "inner"], "late, asked for before it, is held");
    kill("-KILL", &updating.id().to_string());
    _ = updating.wait().unwrap();
    let started = next_answer(&mut kept_out);
    assert!(started["result"]["id"].is_string(), "the held run starts: {started}");
    assert_eq!(frame_of(&daemon, "status")["result"]["update"], Value::Null, "no update waits");
    assert_eq!((daemon_pid(&daemon), built(&daemon)), own, "the same build goes on");
    drop(daemon);
}

#[test]
fn a_daemon_stopped_while_an_update_waits_starts_nothing_and_stays_stopped() {
    let daemon = Daemon::new("update-stop");
    let repo = app(&daemon, &[]);
    let run = start(&daemon, &repo, &["exec", "--name", "hold", "--", "sleep", "600"]);
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &["--json"]);
    let mut kept_out = held(&daemon, "exec", &sleeps("late", &repo));
    let mut inner = sleeps("inner", &repo);
    inner["within"] = run["id"].clone();
    let let_in = next_answer(&mut held(&daemon, "exec", &inner));
    assert!(let_in["result"]["id"].is_string(), "one from inside the job starts: {let_in}");
    assert_eq!(targets(&daemon), ["hold", "inner"], "late, asked for before it, is held");
    let (stopped, reply) = daemon.collie("t:p1", &["daemon", "stop"]);
    assert!(stopped, "{reply}");
    assert!(!updating.wait().unwrap().success(), "the update fails");
    let started = next_answer(&mut kept_out);
    assert_eq!(started["result"], Value::Null, "the held run doesn't start: {started}");
    until("the daemon is gone", || {
        UnixStream::connect(daemon.0.join("collie.sock")).is_err()
    });
    drop(daemon);
}

#[test]
fn held_runs_start_once_a_run_is_queued_for_a_device() {
    let daemon = Daemon::new("update-device");
    let repo = app(&daemon, &[]);
    let bin = daemon.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let (gate, asked) = (daemon.0.join("gate"), daemon.0.join("asked"));
    let list = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/devicectl-devices.json");
    let xcrun = format!(
        "#!/bin/sh\n[ -e '{0}' ] && touch '{1}'\nwhile [ -e '{0}' ]; do sleep 0.1; done\n\
        cat '{list}'\n",
        gate.display(),
        asked.display()
    );
    fs::write(bin.join("xcrun"), xcrun).unwrap();
    fs::set_permissions(bin.join("xcrun"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), env::var("PATH").unwrap());
    let up = daemon.cmd("t:p1", &["daemon"]).env("PATH", path).output().unwrap();
    assert!(up.status.success(), "{up:?}");

    let phone = |name| {
        [
            "exec",
            "--name",
            name,
            "--physical",
            "Test iPhone",
            "--",
            "sleep",
            "600",
        ]
    };
    drop(start(&daemon, &repo, &phone("first")));
    fs::write(&gate, "").unwrap();
    let mut second = daemon.cmd("t:p2", &phone("second"));
    let mut queueing = second.current_dir(&repo).stdout(Stdio::null()).spawn().unwrap();
    until("the devices are asked for", || asked.exists());
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let update_of = || frame_of(&daemon, "status")["result"]["update"].take();
    assert_eq!(update_of()["holds_runs"], true, "no run is queued yet");
    let mut kept_out = held(&daemon, "exec", &sleeps("late", &repo));

    let queued = now_ms();
    fs::remove_file(&gate).unwrap();
    let started = next_answer(&mut kept_out);
    assert!(started["result"]["id"].is_string(), "the held run starts: {started}");
    assert!(row(&daemon, "late")["since"].as_u64().unwrap() >= queued, "only then");
    assert!(queueing.wait().unwrap().success());
    drop(start(&daemon, &repo, &["exec", "--name", "new", "--", "sleep", "600"]));
    let waits = update_of();
    assert_eq!(waits["holds_runs"], false, "{waits}");
    let id = row(&daemon, "second")["id"].take();
    let device = json!({"name": "Test iPhone", "holder": "t:p1"});
    let waiter = json!({"id": id, "target": "second", "holder": "t:p2", "device": device});
    assert!(waits["for"].as_array().unwrap().contains(&waiter), "{waits}");
    let told = format!("{}, queued for Test iPhone (held by t:p1)", id.as_str().unwrap());
    until("the command says so", || {
        let said = fs::read_to_string(daemon.0.join("said")).unwrap();
        let normal = "; new runs start as normal, Ctrl-C cancels";
        said.lines().any(|line| line.contains(&told) && line.ends_with(normal))
    });
    kill("-INT", &updating.id().to_string());
    _ = updating.wait().unwrap();
    drop(daemon);
}

#[test]
fn the_client_reports_an_old_daemon_and_lost_processes() {
    let daemon = Daemon::new("update-client");
    let this = Path::new(env!("CARGO_BIN_EXE_collie"));
    let answer = |frames: Vec<Value>, stays_open: bool| {
        let sock = daemon.0.join("collie.sock");
        drop(fs::remove_file(&sock));
        let mut listening = Some(UnixListener::bind(sock).unwrap());
        thread::spawn(move || {
            let mut left = frames.iter().peekable();
            while let Some(frame) = left.next() {
                let (stream, _) = listening.as_ref().unwrap().accept().unwrap();
                if left.peek().is_none() {
                    drop(listening.take());
                }
                let mut line = String::new();
                _ = BufReader::new(&stream).read_line(&mut line).unwrap();
                writeln!(&stream, "{frame}").unwrap();
                if stays_open {
                    drop(thread::spawn(move || {
                        thread::sleep(Duration::from_mins(1));
                        drop(stream);
                    }));
                }
            }
        })
    };
    let error = json!({"code": "unknown_method", "message": "unknown method daemon.update"});
    let old = answer(vec![json!({"id": 1_i32, "error": error})], false);
    let (old_ok, too_old) = update(&daemon, this);
    old.join().unwrap();
    assert!(!old_ok, "{too_old}");
    assert_eq!(
        too_old["error"],
        json!({"code": "unknown_method", "message": "this daemon is from before `collie daemon \
            update`: `collie daemon stop` once, which stops every process it runs, then the next \
            command starts this build"})
    );

    let from = json!({"version": "0.3.0", "built": i64::MAX});
    let swapping = |kept: &Value| {
        let data = json!({"kept": kept, "from": from});
        json!({"id": 1_i32, "event": "swapping", "pid": 7_i32, "data": data})
    };
    let built = u64::MAX;
    let status =
        |pid: i32| json!({"id": 1_i32, "built": built, "result": {"pid": pid, "processes": []}});
    let kept = json!(["web-1", "api-2"]);
    let lost = "the new build failed while taking over, and these processes were lost: web-1, \
        api-2. See daemon.log";
    let nothing_lost = "the new build failed while taking over. See daemon.log";
    let silent = "the daemon still runs its old build and did not say why in 10 s: check `collie \
        status` and daemon.log";
    let old_build = json!({"id": 1_i32, "built": from["built"], "result": {"pid": 7_i32}});
    let failures = [
        ("nobody answers", vec![swapping(&kept)], false, lost),
        (
            "a daemon started since answers",
            vec![swapping(&kept), status(8_i32)],
            false,
            lost,
        ),
        ("nothing was kept", vec![swapping(&json!([]))], false, nothing_lost),
        (
            "nobody answers, and the connection stays open",
            vec![swapping(&kept)],
            true,
            lost,
        ),
        (
            "the old build goes on in silence",
            vec![swapping(&kept), old_build],
            true,
            silent,
        ),
    ];
    for (case, frames, stays_open, message) in failures {
        let failing = answer(frames, stays_open);
        let (ok, failed) = update(&daemon, this);
        failing.join().unwrap();
        assert!(!ok, "{case}: {failed}");
        assert_eq!(failed["error"], json!({"code": "error", "message": message}), "{case}");
    }

    let taken_over = answer(vec![swapping(&kept), status(7_i32)], false);
    let (ok, moved) = update(&daemon, this);
    taken_over.join().unwrap();
    drop(daemon);
    assert!(ok, "{moved}");
    let to = json!({"version": env!("CARGO_PKG_VERSION"), "built": built});
    assert_eq!(
        moved,
        json!({"updated": true, "from": from, "to": to, "kept": kept}),
        "a server that ended since doesn't make it a failure"
    );
}
