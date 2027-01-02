use crate::harness::{Daemon, until, work_repo};
use crate::tui::{HeldBack, Pane, pass_on};
use crate::update::{build, kill, update};
use crate::update_wait::waiting_update;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// A pane with `api` running and on show, and next to it a port that `t:p2` holds.
fn pane_with_api_and_port(daemon: &Daemon) -> (Pane, String) {
    let (ok, lease) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
    assert!(ok, "{lease}");
    let pane = Pane::open(daemon);
    pane.shows("held without a run");
    // Scripts, not tasks: an update waits for a task.
    let scripts = json!({"scripts": {"api": "sleep 300", "web": "sleep 300"}});
    let shop = work_repo(daemon, "shop", None);
    fs::write(shop.join("package.json"), scripts.to_string()).unwrap();
    pane.press("1");
    pane.shows("web");
    pane.press("api\r");
    pane.shows("\u{2606} api \u{25be} not running");
    pane.press("r");
    pane.shows("\u{2606} api \u{25be} [running");
    (pane, format!("port {}", lease["port"]))
}

fn leases_left(daemon: &Daemon) -> usize {
    daemon.collie("t:p2", &["status"]).1["leases"].as_array().unwrap().len()
}

fn live_apis(daemon: &Daemon) -> usize {
    let (_, status) = daemon.collie("t:p2", &["status"]);
    let procs = status["processes"].as_array().unwrap().iter();
    procs
        .filter(|proc| proc["target"] == "api" && proc["ended_at"].is_null())
        .count()
}

fn refuse(mut client: &UnixStream) {
    let error = json!({"code": "unavailable", "message": "moving to another build"});
    writeln!(client, "{}", json!({"id": 1_i32, "error": error, "resend": {}})).unwrap();
}

/// A pane whose runs are more than a socket holds, since they carry its environment: one is still
/// being sent when its connection closes. `api` is on show and doesn't run.
fn pane_with_long_runs(daemon: &Daemon) -> Pane {
    let tasks = "[tasks.api]\ncmd = \"sleep 300\"\n\n[tasks.web]\ncmd = \"sleep 300\"\n";
    let shop = work_repo(daemon, "shop", Some("node-app"));
    fs::write(shop.join("collie.toml"), tasks).unwrap();
    let long = "x".repeat(100_000);
    let env = ["LONG_1", "LONG_2", "LONG_3", "LONG_4", "LONG_5"].map(|name| (name, long.as_str()));
    let pane = Pane::open_with(daemon, &env);
    pane.shows("\u{25be} not running");
    pane.press("1api\r");
    pane.shows("\u{2606} api \u{25be} not running");
    pane
}

/// Refuses the next run that comes to `listener` and closes its connection before the whole run is
/// sent; the daemon `behind` it answers the rest.
fn refuse_a_half_sent_run(listener: &UnixListener, behind: &Path) {
    until("a run is being sent", || {
        let Ok((client, _)) = listener.accept() else {
            return false;
        };
        client.set_nonblocking(false).unwrap();
        let mut reader = BufReader::new(&client);
        if String::from_utf8_lossy(reader.fill_buf().unwrap()).contains("\"method\":\"run\"") {
            refuse(&client);
            return true;
        }
        let mut line = String::new();
        _ = reader.read_line(&mut line).unwrap();
        drop(reader);
        assert!(pass_on(&line, client, behind), "the daemon listens");
        false
    });
}

/// The runs and stops that came to `listener` since the last call, in order; the daemon `behind` it
/// answers the rest. A request that was refused comes after a `status` on the same connection.
fn runs_and_stops(listener: &UnixListener, behind: &Path) -> Vec<(Value, UnixStream)> {
    let mut came = vec![];
    while let Ok((client, _)) = listener.accept() {
        client.set_nonblocking(false).unwrap();
        let mut lines = BufReader::new(&client).lines();
        let mut line = lines.next().unwrap().unwrap();
        let mut request: Value = serde_json::from_str(&line).unwrap();
        if request["method"] == "status" {
            writeln!(&client, "{}", json!({"id": 1_i32, "result": {}})).unwrap();
            let Some(Ok(next)) = lines.next() else {
                continue;
            };
            line = next;
            request = serde_json::from_str(&line).unwrap();
        }
        drop(lines);
        if request["method"] == "run" || request["method"] == "stop" {
            came.push((request, client));
        } else {
            assert!(pass_on(&format!("{line}\n"), client, behind), "the daemon listens");
        }
    }
    came
}

/// Stands in for a daemon that moves to another build: refuses the first request for `method` after
/// 200 ms, to be sent again, and is then away until `comes_back`.
fn moves_on(daemon: &Daemon, method: &'static str) {
    let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
    fs::rename(&sock, &behind).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    drop(thread::spawn(move || {
        while let Ok((client, _)) = listener.accept() {
            let mut line = String::new();
            _ = BufReader::new(&client).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            if request["method"] == method {
                drop(listener);
                thread::sleep(Duration::from_millis(200));
                refuse(&client);
                return;
            }
            if !pass_on(&line, client, &behind) {
                return;
            }
        }
    }));
}

fn comes_back(daemon: &Daemon) {
    fs::rename(daemon.0.join("behind.sock"), daemon.0.join("collie.sock")).unwrap();
}

#[test]
fn what_is_pressed_while_a_stop_is_out_follows_it_in_order_and_once() {
    let daemon = Daemon::new("pane-acts");
    let (pane, port) = pane_with_api_and_port(&daemon);
    let held = HeldBack::new(&daemon, "stop");
    pane.press("s");
    pane.shows("stopping api\u{2026}");
    pane.press("s4");
    pane.shows("4 next dib");
    pane.press("xx1web\r");
    pane.shows("\u{2606} web \u{25be} not running");
    pane.press("r");
    pane.shows(&format!("stopping api, releasing {port}\u{2026}"));
    let asked = || -> Vec<String> {
        let keys = ["stop", "lease.release", "run"];
        let seen = held.seen.lock().unwrap();
        seen.iter().filter(|method| keys.contains(&method.as_str())).cloned().collect()
    };
    let before = asked();
    held.let_through();
    pane.shows("\u{2606} web \u{25be} [running");
    let after = asked();
    held.release();
    let (_, status) = daemon.collie("t:p2", &["status"]);
    drop(daemon);
    assert_eq!(before, ["stop"], "the rest waits for its answer");
    assert_eq!(after, ["stop", "lease.release", "run"], "as pressed, and each once");
    assert_eq!(status["leases"], json!([]), "the port is released: {status}");
    assert_eq!(status["processes"].as_array().unwrap().len(), 1, "api is stopped: {status}");
}

#[test]
fn the_next_action_goes_when_one_has_no_answer_for_30_s_from_a_daemon_that_works() {
    let daemon = Daemon::new("pane-act-30s");
    let (pane, port) = pane_with_api_and_port(&daemon);
    let held = HeldBack::new(&daemon, "stop");
    let since = Instant::now();
    pane.press("s4");
    pane.shows("4 next dib");
    pane.press("x");
    pane.shows(&format!("released {port}"));
    let waited = since.elapsed();
    pane.shows("stopping api\u{2026}");
    pane.press("s");
    held.let_through();
    pane.shows("stopped api");
    let stops = held.seen.lock().unwrap().iter().filter(|method| *method == "stop").count();
    held.release();
    drop(daemon);
    assert!(waited >= Duration::from_secs(30), "the release waited for the stop: {waited:?}");
    assert_eq!(stops, 1, "the stop on its way isn't asked for again");
}

#[test]
fn a_late_stop_does_not_end_a_newer_run() {
    let daemon = Daemon::new("pane-late-stop");
    let (pane, _) = pane_with_api_and_port(&daemon);
    let held = HeldBack::new(&daemon, "stop");
    pane.press("s");
    pane.shows("stopping api\u{2026}");
    let shop = work_repo(&daemon, "shop", None);
    let (ok, newer) = daemon.collie_in(&shop, &["run", "api"]);
    assert!(ok, "{newer}");
    held.let_through();
    pane.shows("stopping api: no process for api-");
    held.release();
    let left = live_apis(&daemon);
    drop(daemon);
    assert_eq!(left, 1, "the newer run goes on");
}

#[test]
fn a_stop_that_an_update_refuses_with_a_run_is_sent_again_after_it() {
    let daemon = Daemon::new("pane-refused-both");
    let (pane, port) = pane_with_api_and_port(&daemon);
    let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
    fs::rename(&sock, &behind).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    pane.press("r4");
    pane.shows("4 next dib");
    pane.press("x");
    let mut asked = vec![];
    until("the release between the run and the stop is answered", || {
        asked.extend(runs_and_stops(&listener, &behind));
        pane.terminal
            .lock()
            .unwrap()
            .screen()
            .contents()
            .contains(&format!("released {port}"))
    });
    pane.press("s");
    until("the run and the stop are sent", || {
        asked.extend(runs_and_stops(&listener, &behind));
        asked.len() == 2
    });
    refuse(&asked[1].1);
    // Time for a stop that doesn't wait for the run to overtake it.
    thread::sleep(Duration::from_secs(1));
    refuse(&asked[0].1);
    let mut again = vec![];
    until("both are sent again", || {
        again.extend(runs_and_stops(&listener, &behind));
        again.len() == 2
    });
    comes_back(&daemon);
    drop(daemon);
    let order = |sent: &[(Value, UnixStream)]| -> Vec<Value> {
        sent.iter().map(|(request, _)| request["method"].clone()).collect()
    };
    assert_eq!(order(&asked), ["run", "stop"], "they are sent in the order pressed");
    assert_eq!(order(&again), ["run", "stop"], "and sent again in that order");
}

#[test]
fn a_run_refused_before_it_was_all_sent_goes_after_the_one_before_it() {
    let daemon = Daemon::new("pane-half-order");
    let pane = pane_with_long_runs(&daemon);
    let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
    fs::rename(&sock, &behind).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    pane.press("r");
    let mut asked = vec![];
    until("api's run is sent", || {
        asked.extend(runs_and_stops(&listener, &behind));
        asked.len() == 1
    });
    pane.press("1web\r");
    pane.shows("\u{2606} web \u{25be} not running");
    pane.press("r");
    refuse_a_half_sent_run(&listener, &behind);
    // Time for web's run, were it not to wait for api's, to overtake it.
    thread::sleep(Duration::from_secs(1));
    refuse(&asked[0].1);
    let mut again = vec![];
    until("both are sent again", || {
        again.extend(runs_and_stops(&listener, &behind));
        again.len() == 2
    });
    comes_back(&daemon);
    drop(daemon);
    let targets: Vec<&Value> =
        again.iter().map(|(request, _)| &request["params"]["target"]).collect();
    assert_eq!(targets, ["api", "web"], "they are sent again in the order pressed");
}

#[test]
fn an_action_that_waited_starts_no_daemon_that_was_stopped_meanwhile() {
    let daemon = Daemon::new("pane-act-stopped");
    let (pane, port) = pane_with_api_and_port(&daemon);
    pane.widen();
    let held = HeldBack::new(&daemon, "stop");
    pane.press("s4");
    pane.shows("4 next dib");
    pane.press("xP");
    pane.shows(&format!("stopping api, releasing {port}, pinning api\u{2026}"));
    assert!(daemon.collie("t:p2", &["daemon", "stop"]).0, "the daemon stops");
    let sock = daemon.0.join("collie.sock");
    until("the daemon is gone", || !sock.exists());
    held.hang_up();
    pane.shows(&format!("releasing {port}: the daemon stopped before this was sent"));
    pane.shows("pinning api: the daemon stopped before this was sent");
    let started = sock.exists();
    drop(daemon);
    assert!(!started, "no daemon was started");
}

#[test]
fn what_is_pressed_while_the_daemon_is_gone_for_an_update_happens_once() {
    let daemon = Daemon::new("pane-gone-update");
    let (pane, port) = pane_with_api_and_port(&daemon);
    pane.press("4");
    pane.shows("4 next dib");
    let held = HeldBack::new(&daemon, "subscribe");
    let (ok, updated) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{updated}");
    pane.shows("daemon gone");
    pane.press("nxsPr");
    let asked = || -> Vec<String> {
        let keys = ["lease.renew", "lease.release", "stop", "pin.set", "run"];
        let seen = held.seen.lock().unwrap();
        seen.iter().filter(|method| keys.contains(&method.as_str())).cloned().collect()
    };
    until("the run is sent", || asked().contains(&"run".to_owned()));
    until("api runs again", || live_apis(&daemon) == 1);
    let gone = pane.terminal.lock().unwrap().screen().contents();
    held.let_through();
    until("the pane reconnects", || {
        !pane.terminal.lock().unwrap().screen().contents().contains("daemon gone")
    });
    let sent = asked();
    held.release();
    let left = leases_left(&daemon);
    drop(daemon);
    assert!(gone.contains("daemon gone"), "the pane hadn't reconnected yet: {gone}");
    assert_eq!(
        sent,
        ["lease.renew", "lease.release", "stop", "pin.set", "run"],
        "as pressed, and each once"
    );
    assert_eq!(left, 0, "{port} is released");
}

#[test]
fn what_is_pressed_once_the_daemon_was_stopped_starts_none_and_says_so() {
    let daemon = Daemon::new("pane-gone-stopped");
    let (mut pane, port) = pane_with_api_and_port(&daemon);
    pane.press("4");
    pane.shows("4 next dib");
    assert!(daemon.collie("t:p2", &["daemon", "stop"]).0, "the daemon stops");
    let sock = daemon.0.join("collie.sock");
    until("the daemon is gone", || !sock.exists());
    pane.shows("daemon gone");
    pane.widen();
    pane.press("r");
    pane.press("nxsP");
    for doing in [
        "starting api",
        &format!("renewing {port}"),
        &format!("releasing {port}"),
        "stopping api",
        "pinning api",
    ] {
        pane.shows(&format!("{doing}: the daemon stopped before this was sent"));
    }
    pane.press("q");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    let started = sock.exists();
    drop(daemon);
    assert!(!started, "no daemon was started");
}

#[test]
fn releasing_a_dib_that_went_while_the_daemon_was_gone_says_so_and_releases_no_other() {
    let daemon = Daemon::new("pane-gone-dib");
    let (pane, port) = pane_with_api_and_port(&daemon);
    pane.press("4");
    pane.shows("4 next dib");
    let held = HeldBack::new(&daemon, "subscribe");
    let (ok, updated) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{updated}");
    pane.shows("daemon gone");
    let lease = daemon.collie("t:p2", &["status"]).1["leases"][0]["id"].to_string();
    let (released, answer) = daemon.collie("t:p2", &["dibs", "release", &lease]);
    assert!(released, "{answer}");
    let (ok_again, other) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
    assert!(ok_again, "{other}");
    pane.press("x");
    pane.shows(&format!("releasing {port}: no dibs {lease}"));
    held.let_through();
    held.release();
    let left = leases_left(&daemon);
    drop(daemon);
    assert_eq!(left, 1, "the other dib is still held");
}

#[test]
fn a_key_pressed_before_the_pane_hears_that_the_daemon_stopped_starts_none() {
    let daemon = Daemon::new("pane-unheard-stop");
    assert!(daemon.collie("t:p2", &["status"]).0, "a daemon runs");
    let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
    fs::rename(&sock, &behind).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    drop(thread::spawn(move || {
        while let Ok((client, _)) = listener.accept() {
            let mut line = String::new();
            _ = BufReader::new(&client).read_line(&mut line).unwrap();
            if !line.contains("\"method\":\"subscribe\"") {
                assert!(pass_on(&line, client, &behind), "the daemon listens");
                continue;
            }
            let server = UnixStream::connect(&behind).unwrap();
            write!(&server, "{line}").unwrap();
            drop(thread::spawn(move || {
                _ = io::copy(&mut &server, &mut &client).unwrap();
                thread::park();
                drop(client);
            }));
        }
    }));
    let (pane, _) = pane_with_api_and_port(&daemon);
    assert!(daemon.collie("t:p2", &["daemon", "stop"]).0, "the daemon stops");
    until("the daemon is gone", || !sock.exists());
    pane.press("r");
    pane.shows("starting api: the daemon stopped before this was sent");
    let connected = !pane.terminal.lock().unwrap().screen().contents().contains("daemon gone");
    let started = sock.exists();
    drop(daemon);
    assert!(connected, "the pane hadn't heard of it");
    assert!(!started, "no daemon was started");
}

/// Releases the only dib, stops the daemon and has `t:p3` acquire a port from a new one: without
/// the saved next number, it gets the same number.
fn reuse_the_dib(daemon: &Daemon) {
    let lease = daemon.collie("t:p2", &["status"]).1["leases"][0]["id"].to_string();
    let (released, answer) = daemon.collie("t:p2", &["dibs", "release", &lease]);
    assert!(released, "{answer}");
    assert!(daemon.collie("t:p2", &["daemon", "stop"]).0, "the daemon stops");
    let lock = fs::File::open(daemon.0.join("daemon.lock")).unwrap();
    until("the daemon ended", || lock.try_lock().is_ok());
    drop(lock);
    fs::remove_file(daemon.0.join("next-dib.json")).unwrap();
    let (ok, other) = daemon.collie("t:p3", &["dibs", "acquire", "port"]);
    assert!(ok, "{other}");
    assert_eq!(other["id"].to_string(), lease, "the number is used again");
}

#[test]
fn releasing_a_dib_once_another_daemon_runs_releases_none_that_has_its_number() {
    let daemon = Daemon::new("pane-reused-dib");
    let (pane, port) = pane_with_api_and_port(&daemon);
    pane.press("4");
    pane.shows("4 next dib");
    let pid = pane.child.id().to_string();
    kill("-STOP", &pid);
    reuse_the_dib(&daemon);
    let held = HeldBack::new(&daemon, "subscribe");
    kill("-CONT", &pid);
    pane.shows("daemon gone");
    pane.press("x");
    pane.shows(&format!("releasing {port}: not sent, since the daemon was restarted"));
    held.let_through();
    held.release();
    let left = leases_left(&daemon);
    drop(daemon);
    assert_eq!(left, 1, "the other dib is still held");
}

#[test]
fn a_release_that_waited_until_another_daemon_runs_releases_none_that_has_its_number() {
    let daemon = Daemon::new("pane-reused-wait");
    let (pane, port) = pane_with_api_and_port(&daemon);
    pane.widen();
    let held = HeldBack::new(&daemon, "stop");
    pane.press("s4");
    pane.shows("4 next dib");
    pane.press("x");
    pane.shows(&format!("stopping api, releasing {port}\u{2026}"));
    reuse_the_dib(&daemon);
    held.hang_up();
    pane.shows(&format!("releasing {port}: not sent, since the daemon was restarted"));
    let left = leases_left(&daemon);
    drop(daemon);
    assert_eq!(left, 1, "the other dib is still held");
}

#[test]
fn an_action_asked_for_right_before_quitting_happens() {
    let daemon = Daemon::new("pane-act-quit");
    let (mut pane, _) = pane_with_api_and_port(&daemon);
    let held = HeldBack::new(&daemon, "stop");
    pane.press("s4");
    pane.shows("4 next dib");
    pane.press("xq");
    until("the pane closed", || !pane.terminal.lock().unwrap().screen().alternate_screen());
    held.let_through();
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    held.release();
    let left = leases_left(&daemon);
    let shown = pane.terminal.lock().unwrap().screen().contents();
    drop(daemon);
    assert_eq!(left, 0, "the port is released");
    assert!(!shown.contains("not sent"), "everything was sent: {shown}");
}

#[test]
fn quitting_says_that_an_action_was_not_sent() {
    let daemon = Daemon::new("pane-act-unsent");
    let (mut pane, _) = pane_with_api_and_port(&daemon);
    let held = HeldBack::new(&daemon, "stop");
    pane.press("s4");
    pane.shows("4 next dib");
    pane.press("xq");
    pane.shows("something you asked for was not sent in time; do it again");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    held.release();
    let left = leases_left(&daemon);
    drop(daemon);
    assert_eq!(left, 1, "the release waited for the stop, and was never sent");
}

#[test]
fn an_action_that_an_update_refuses_happens_after_it() {
    let daemon = Daemon::new("pane-refused");
    let (pane, port) = pane_with_api_and_port(&daemon);
    pane.press("4");
    pane.shows("4 next dib");
    moves_on(&daemon, "lease.renew");
    pane.press("n");
    pane.shows(&format!("renewing {port}\u{2026}"));
    comes_back(&daemon);
    pane.shows(&format!("renewed {port} for 2h"));
    drop(daemon);
}

#[test]
fn an_action_that_an_update_refuses_as_the_pane_quits_is_sent_again() {
    let daemon = Daemon::new("pane-refused-quit");
    let (mut pane, _) = pane_with_api_and_port(&daemon);
    pane.press("4");
    pane.shows("4 next dib");
    moves_on(&daemon, "lease.release");
    pane.press("xq");
    until("the pane closed", || !pane.terminal.lock().unwrap().screen().alternate_screen());
    comes_back(&daemon);
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    let left = leases_left(&daemon);
    let shown = pane.terminal.lock().unwrap().screen().contents();
    drop(daemon);
    assert_eq!(left, 0, "the port is released");
    assert!(!shown.contains("not sent"), "it was sent: {shown}");
}

#[test]
fn quitting_says_that_an_action_an_update_refused_was_not_sent_again() {
    let daemon = Daemon::new("pane-refused-unsent");
    let (mut pane, _) = pane_with_api_and_port(&daemon);
    pane.press("4");
    pane.shows("4 next dib");
    moves_on(&daemon, "lease.release");
    pane.press("xq");
    pane.shows("something you asked for was not sent in time; do it again");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    comes_back(&daemon);
    let left = leases_left(&daemon);
    drop(daemon);
    assert_eq!(left, 1, "the port is still held");
}

#[test]
fn quitting_says_that_a_run_refused_before_it_was_all_sent_was_not_sent() {
    let daemon = Daemon::new("pane-half-quit");
    let mut pane = pane_with_long_runs(&daemon);
    let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
    fs::rename(&sock, &behind).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    pane.press("rq");
    refuse_a_half_sent_run(&listener, &behind);
    drop(listener);
    pane.shows("something you asked for was not sent in time; do it again");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    comes_back(&daemon);
    let live = live_apis(&daemon);
    drop(daemon);
    assert_eq!(live, 0, "api was never started");
}

#[test]
fn quitting_says_that_it_cancels_a_run_an_update_holds() {
    let daemon = Daemon::new("pane-held-quit");
    let hold = ["exec", "--name", "hold", "--", "sleep", "300"];
    assert!(daemon.collie("t:p2", &hold).0, "it runs");
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let mut pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    pane.press("rq");
    pane.shows("dev waits for a collie daemon update, which quitting cancels; run it again");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    kill("-INT", &updating.id().to_string());
    _ = updating.wait().unwrap();
    let (_, status) = daemon.collie("t:p2", &["status"]);
    drop(daemon);
    assert_eq!(status["processes"].as_array().unwrap().len(), 1, "only hold runs: {status}");
}
