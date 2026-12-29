use crate::harness::{Daemon, until};
use crate::update::{build, kill, row};
use crate::update_wait::{now_ms, waiting_update};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::time::Duration;

/// A window's connection to the daemon's local port.
struct Window(BufReader<TcpStream>);

impl Window {
    /// Connects and sends `hello` with the port's own protocol and token under it.
    fn open(daemon: &Daemon, hello: &Value) -> Self {
        let address = address(daemon);
        let port = u16::try_from(address["port"].as_u64().unwrap()).unwrap();
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut full = json!({"protocol": address["protocol"], "token": address["token"]});
        for (key, value) in hello.as_object().unwrap() {
            full[key] = value.clone();
        }
        let mut window = Self(BufReader::new(stream));
        window.say(&full);
        window
    }

    fn say(&mut self, message: &Value) {
        writeln!(self.0.get_mut(), "{message}").unwrap();
    }

    /// The next message; None when the daemon has closed the connection.
    fn next(&mut self) -> Option<Value> {
        let mut line = String::new();
        let read = self.0.read_line(&mut line).unwrap_or_default();
        assert!(line.is_ascii(), "{line}");
        (read > 0).then(|| serde_json::from_str(&line).unwrap())
    }

    /// The first message to come that `fits`.
    fn wait(&mut self, fits: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.next().expect("the connection stays open");
            if fits(&message) {
                return message;
            }
        }
    }
}

fn address(daemon: &Daemon) -> Value {
    let text = fs::read(daemon.0.join("desktop.json")).unwrap();
    serde_json::from_slice(&text).unwrap()
}

/// A daemon that listens for the desktop app.
fn listening(name: &str) -> Daemon {
    let daemon = Daemon::new(name);
    fs::write(daemon.0.join("config.toml"), "[desktop]\nenabled = true\n").unwrap();
    assert!(daemon.collie("t:p1", &["daemon"]).0, "the daemon starts");
    until("the daemon listens", || daemon.0.join("desktop.json").exists());
    daemon
}

fn exec(daemon: &Daemon, name: &str, script: &str) -> String {
    let (ok, started) = daemon.collie("t:p1", &["exec", "--name", name, "--", "sh", "-c", script]);
    assert!(ok, "{started}");
    started["id"].as_str().unwrap().to_owned()
}

#[test]
fn events_go_on_from_a_cursor_and_start_over_with_a_new_daemon() {
    let daemon = Daemon::new("events");
    let (up, refused) = daemon.collie("t:p1", &["events"]);
    assert_eq!((up, &refused["error"]["code"]), (false, &"unavailable".into()), "{refused}");
    assert!(!daemon.0.join("collie.sock").exists(), "`events` starts no daemon");
    assert!(daemon.collie("t:p1", &["daemon"]).0, "the daemon starts");

    let (ok, first) = daemon.collie("t:p1", &["events"]);
    assert!(ok && first["reset"] == true && first["protocol"] == 1_i32, "{first}");
    let run = exec(&daemon, "say", "echo '\u{17e}lu\u{165}'; sleep 60");
    let mut cursor = first["cursor"].as_str().unwrap().to_owned();
    let (mut seen, mut lines) = (false, vec![]);
    until("the run and its line come", || {
        let args = [
            "events",
            "--since",
            &cursor,
            "--logs",
            &run,
            "--timeout",
            "2s",
        ];
        let (told, message) = daemon.collie("t:p1", &args);
        assert!(told && message["reset"] == false, "{message}");
        cursor = message["cursor"].as_str().unwrap().to_owned();
        seen |= message["processes"][0]["id"] == *run;
        lines.extend(message["records"].as_array().cloned().unwrap_or_default());
        seen && !lines.is_empty()
    });
    assert_eq!(lines.len(), 1);
    assert_eq!(
        (&lines[0]["line"], &lines[0]["process"]),
        (&json!("\u{17e}lu\u{165}"), &json!(run))
    );

    assert!(daemon.collie("t:p1", &["daemon", "stop"]).0, "the daemon stops");
    assert!(daemon.collie("t:p1", &["daemon"]).0, "another starts");
    let (again, reset) = daemon.collie("t:p1", &["events", "--since", &cursor]);
    drop(daemon);
    assert!(again && reset["reset"] == true, "another daemon's cursor: {reset}");
    assert_eq!(reset["processes"], Value::Null, "the old daemon's run is over");
}

#[test]
fn events_answer_a_caller_whose_dir_is_gone() {
    let daemon = Daemon::new("events-gone");
    assert!(daemon.collie("t:p1", &["daemon"]).0, "the daemon starts");
    let dir = daemon.0.join("gone");
    fs::create_dir_all(&dir).unwrap();
    let from = daemon.cmd("t:p1", &["events"]);
    let mut cmd = Command::new("sh");
    _ = cmd.args(["-c", "rmdir \"$PWD\" && exec \"$@\"", "sh"]);
    _ = cmd.arg(from.get_program()).args(from.get_args()).current_dir(&dir);
    for (key, value) in from.get_envs() {
        _ = match value {
            Some(set) => cmd.env(key, set),
            None => cmd.env_remove(key),
        };
    }
    let out = cmd.output().unwrap();
    drop(daemon);
    let message = serde_json::from_slice::<Value>(&out.stdout).unwrap_or_default();
    assert_eq!(message["reset"], true, "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn the_port_is_off_until_the_config_turns_it_on_and_goes_with_it() {
    let daemon = Daemon::new("events-off");
    assert!(daemon.collie("t:p1", &["daemon"]).0, "the daemon starts");
    let file = daemon.0.join("desktop.json");
    assert!(!file.exists(), "off by default");
    fs::write(daemon.0.join("config.toml"), "[desktop]\nenabled = true\n").unwrap();
    until("the port opens", || file.exists());
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "only the user reads the token");
    let mut window = Window::open(&daemon, &json!({}));
    assert_eq!(window.next().unwrap()["reset"], true);
    // Half saved: the config is read every 5 s, so at least once meanwhile.
    fs::write(daemon.0.join("config.toml"), "[desktop").unwrap();
    until("the daemon reports the config", || {
        daemon.collie("t:p1", &["status"]).1["builds"]["config_error"].is_string()
    });
    window.say(&json!({"id": 1_i32, "method": "status", "params": {}}));
    assert!(
        window.wait(|message| message["id"] == 1_i32)["result"].is_object(),
        "still open"
    );
    fs::write(daemon.0.join("config.toml"), "[desktop]\nenabled = false\n").unwrap();
    until("the port closes", || !file.exists());
    while window.next().is_some() {}
    drop(daemon);
}

#[test]
fn a_window_sees_changes_and_logs_and_gets_its_requests_answered() {
    let daemon = listening("events-window");
    let mut window = Window::open(&daemon, &json!({}));
    assert_eq!(window.next().unwrap()["reset"], true);
    let run = exec(&daemon, "count", "seq 5000; sleep 60");
    drop(window.wait(|message| message["processes"][0]["id"] == *run));

    window.say(&json!({"id": 1_i32, "method": "follow", "params": {"logs": [run]}}));
    let mut last = 0_u64;
    while last < 5000 {
        let message = window.wait(|message| message["records"].is_array());
        for record in message["records"].as_array().unwrap() {
            let number = record["line"].as_str().unwrap().parse::<u64>().unwrap();
            assert!(last == 0 || number == last + 1, "{number} after {last}");
            last = number;
        }
    }

    window.say(&json!({"id": 7_i32, "method": "history", "params": {}}));
    let answer = window.wait(|message| message["id"] == 7_i32);
    assert!(answer["result"]["runs"].is_array(), "{answer}");
    for method in ["daemon.stop", "nonsense"] {
        window.say(&json!({"id": method, "method": method, "params": {}}));
        let refusal = window.wait(|message| message["id"] == method);
        assert!(refusal["error"]["message"].is_string(), "{refusal}");
    }
    window.say(&json!({"id": 9_i32, "method": "daemon.update", "params": {"binary": "/"}}));
    assert_eq!(
        window.wait(|message| message["id"] == 9_i32)["error"],
        json!({"code": "bad_request", "message": "daemon.update works on collie's socket only"})
    );
    let too_long = "x".repeat(600 * 1024);
    for (bad, about) in [("nonsense", "JSON object"), (too_long.as_str(), "256 KB")] {
        writeln!(window.0.get_mut(), "{bad}").unwrap();
        let refusal = window.wait(|message| message["error"].is_object());
        assert_eq!(refusal["error"]["code"], "bad_request");
        assert!(refusal["error"]["message"].as_str().unwrap().contains(about), "{refusal}");
    }
    let params = json!({"target": "count", "holder": "t:p1",
        "cwd": concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/node-app")});
    window.say(&json!({"id": 8_i32, "method": "stop", "params": params}));
    let stopped = window.wait(|message| message["id"] == 8_i32);
    assert_eq!(stopped["result"]["stopped"], json!([run]), "{stopped}");

    assert!(daemon.collie("t:p1", &["daemon", "stop"]).0, "the daemon stops");
    while window.next().is_some() {}
    assert!(!daemon.0.join("desktop.json").exists(), "a stopped daemon leaves no address");
    drop(daemon);
}

#[test]
fn a_run_asked_for_over_the_port_waits_for_an_update_too() {
    let daemon = listening("events-update");
    drop(exec(&daemon, "hold", "sleep 60"));
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let mut window = Window::open(&daemon, &json!({}));
    let late = json!({"name": "late", "args": ["sleep", "60"], "holder": "t:p1", "cwd": "/"});
    window.say(&json!({"id": 1_i32, "method": "exec", "params": late}));
    window.say(&json!({"id": 2_i32, "method": "status", "params": {}}));
    let first = window.wait(|message| message["id"].is_i64());
    assert_eq!(first["id"], 2_i32, "others are answered meanwhile: {first}");
    let (granted, dib) = daemon.collie("t:p1", &["dibs", "acquire", "port"]);
    assert!(granted, "a port needs no new run: {dib}");
    let cancelled = now_ms();
    kill("-INT", &updating.id().to_string());
    _ = updating.wait().unwrap();
    let started = window.wait(|message| message["id"] == 1_i32);
    assert!(started["result"]["id"].is_string(), "the held run starts: {started}");
    assert!(row(&daemon, "late")["since"].as_u64().unwrap() >= cancelled, "only then");
    drop(daemon);
}

#[test]
fn a_long_answer_comes_in_parts() {
    let daemon = listening("events-parts");
    let run = exec(&daemon, "long", "yes '\"quoted\" words' | head -20000");
    let (ok, ended) =
        daemon.collie("t:p1", &["wait", "--until", "exited", "--timeout", "20000", "long"]);
    assert!(ok, "{ended}");
    let mut window = Window::open(&daemon, &json!({}));
    window.say(&json!({"id": 1_i32, "method": "logs", "params": {"process": run, "all": true}}));
    let mut text = String::new();
    loop {
        let message = window.wait(|message| message["id"] == 1_i32);
        assert!(message.to_string().len() <= 256 * 1024, "a part is at most 256 KB");
        text.push_str(message["part"].as_str().unwrap());
        if message["more"] == false {
            break;
        }
    }
    drop(daemon);
    let answer = serde_json::from_str::<Value>(&text).unwrap();
    assert_eq!(answer["result"]["records"].as_array().unwrap().len(), 20000);
}

#[test]
fn a_wrong_hello_is_refused_with_its_reason() {
    let daemon = listening("events-refused");
    for (hello, code) in [
        (json!({"protocol": 99_i32}), "protocol"),
        (json!({"token": "nope"}), "bad_token"),
        (json!({"token": null}), "bad_token"),
        (json!({"since": "nope"}), "bad_request"),
    ] {
        let mut window = Window::open(&daemon, &hello);
        let refusal = window.next().unwrap();
        assert_eq!(
            (&refusal["error"]["code"], &refusal["protocol"]),
            (&json!(code), &json!(1_i32))
        );
        assert_eq!(window.next(), None, "{code} closes the connection");
    }
    drop(daemon);
}

#[test]
fn a_killed_daemon_leaves_an_address_that_the_next_one_replaces() {
    let daemon = listening("events-killed");
    let mut window = Window::open(&daemon, &json!({}));
    let cursor = window.next().unwrap()["cursor"].clone();
    let before = address(&daemon);
    // The socket's holder is the daemon.
    let sock = daemon.0.join("collie.sock");
    let found = Command::new("lsof").arg("-t").arg(&sock).output();
    let Ok(pids) = found else {
        eprintln!("skipped: no lsof");
        return;
    };
    let text = String::from_utf8(pids.stdout).unwrap();
    let pid = text.lines().next().unwrap();
    assert!(Command::new("kill").args(["-9", pid]).status().unwrap().success());
    while window.next().is_some() {}
    assert!(daemon.collie("t:p1", &["daemon"]).0, "another starts");
    until("the new daemon listens", || {
        daemon.0.join("desktop.json").exists() && address(&daemon) != before
    });
    let mut back = Window::open(&daemon, &json!({"since": cursor}));
    assert_eq!(back.next().unwrap()["reset"], true);
    drop(daemon);
}

#[test]
fn a_run_knows_the_desktop_terminal_it_was_started_from() {
    let daemon = Daemon::new("events-terminal");
    let start = |name: &str, terminal: Option<&str>| {
        let mut cmd = daemon.cmd("t:p1", &["exec", "--name", name, "--", "sleep", "60"]);
        _ = cmd.env_remove("HC_TERMINAL_ID");
        if let Some(id) = terminal {
            _ = cmd.env("HC_TERMINAL_ID", id);
        }
        serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap()
    };
    let with = start("with", Some("t1cf"));
    assert_eq!((&with["terminal"], &with["holder"]), (&json!("t1cf"), &json!("t:p1")));
    assert_eq!(start("without", None)["terminal"], Value::Null);
}
