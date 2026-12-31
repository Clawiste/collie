use crate::harness::{Daemon, until};
use crate::update::{alive, app, build, daemon_pid, kill, pid_of, start, update};
use crate::update_reconnect::{ended_with, error_of, open};
use serde_json::json;
use std::fs::File;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

unsafe extern "C" {
    safe fn listen(fd: i32, backlog: i32) -> i32;
}

pub(crate) struct Frozen(String);

impl Frozen {
    pub(crate) fn new(daemon: &Daemon) -> Self {
        let pid = daemon_pid(daemon);
        kill("-STOP", &pid);
        Self(pid)
    }
}

impl Drop for Frozen {
    fn drop(&mut self) {
        drop(Command::new("kill").args(["-CONT", &self.0]).output());
    }
}

#[test]
fn every_command_gives_up_on_a_daemon_that_hangs() {
    let daemon = Daemon::new("hung");
    let repo = app(&daemon, &[("quiet", "sleep 600"), ("other", "sleep 600")]);
    drop(start(&daemon, &repo, &["run", "quiet"]));
    drop(pid_of(&daemon, "quiet"));
    let frozen = Frozen::new(&daemon);
    let since = Instant::now();
    let asked = [
        &["status"][..],
        &["wait", "--until", "exited", "quiet"],
        &["logs", "--follow", "quiet"],
        &["run", "other"],
    ]
    .map(|args| (args, open(&daemon, &repo, args)));
    let stop = open(&daemon, &repo, &["daemon", "stop"]);
    let general = "the daemon has not answered for 30 s and may still do this later; if it stays \
        stuck, `collie daemon stop` says how to end it";
    for (args, client) in asked {
        let error = error_of(&client.wait_with_output().unwrap());
        assert_eq!(error, json!({"code": "unavailable", "message": general}), "{args:?}");
    }
    let lock = daemon.0.join("daemon.lock");
    let how = format!(
        "the daemon does not answer, so it can't stop itself. `kill -9 $(lsof -t '{}')` ends it; \
        the next command starts a new one, which stops every process this one ran",
        lock.display()
    );
    let error = error_of(&stop.wait_with_output().unwrap());
    assert_eq!(error, json!({"code": "unavailable", "message": how}));
    let took = since.elapsed();
    assert!(took > Duration::from_secs(25), "a busy daemon gets its time: {took:?}");
    assert!(took < Duration::from_secs(90), "about 30 s: {took:?}");
    drop(frozen);
    drop(daemon);
}

#[test]
fn what_daemon_stop_prints_ends_only_a_daemon_that_hangs() {
    let daemon = Daemon::new("hung kill's");
    let repo = app(&daemon, &[("quiet", "sleep 600")]);
    drop(start(&daemon, &repo, &["run", "quiet"]));
    let running = pid_of(&daemon, "quiet");
    let (ok, moved) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{moved}");
    let hung = daemon_pid(&daemon);
    let frozen = Frozen::new(&daemon);
    let stop = open(&daemon, &repo, &["daemon", "stop"]);
    let error = error_of(&stop.wait_with_output().unwrap());
    let command = error["message"].as_str().unwrap().split('`').nth(1).unwrap();
    let ran = Command::new("sh").args(["-c", command]).output().unwrap();
    assert!(ran.status.success(), "this test needs lsof: {ran:?}");
    until("the daemon is gone", || !alive(&hung));
    assert!(alive(&running), "it ends nothing else");
    drop(frozen);
    let (answered, status) = daemon.collie_in(&repo, &["status"]);
    assert!(answered, "the next command starts a daemon: {status}");
    until("the new daemon stopped what the old one ran", || !alive(&running));
    drop(daemon);
}

#[test]
fn a_daemon_that_wakes_up_ends_for_a_stop_whose_client_has_gone() {
    let daemon = Daemon::new("hung-stop");
    let repo = app(&daemon, &[("quiet", "sleep 600")]);
    drop(start(&daemon, &repo, &["run", "quiet"]));
    let running = pid_of(&daemon, "quiet");
    let hung = daemon_pid(&daemon);
    let frozen = Frozen::new(&daemon);
    let mut client = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
    writeln!(client, "{}", json!({"id": 1_i32, "method": "daemon.stop", "params": {}})).unwrap();
    drop(client);
    drop(frozen);
    until("the daemon ended", || !alive(&hung));
    assert!(!alive(&running), "it stopped what it ran");
    let (ok, run) = daemon.collie_in(&repo, &["run", "quiet"]);
    assert!(ok, "the next command starts a daemon that takes runs: {run}");
    let (stopped, reply) = daemon.collie_in(&repo, &["daemon", "stop"]);
    assert!(stopped, "{reply}");
    assert_eq!(
        reply["stopped"].as_array().map(Vec::len),
        Some(1),
        "a client that waits gets its answer: {reply}"
    );
    drop(daemon);
}

#[test]
fn a_daemon_that_hangs_with_a_full_queue_does_not_pass_for_none() {
    let daemon = Daemon::new("hung-full");
    let lock = File::create(daemon.0.join("daemon.lock")).unwrap();
    lock.try_lock().unwrap();
    let sock = daemon.0.join("collie.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    assert_eq!(listen(listener.as_raw_fd(), 1), 0_i32, "the queue is made short");
    // One waiting connection fills that queue on macOS 27.0, two on Linux.
    let waiting = [(); 2].map(|()| UnixStream::connect(&sock));
    let since = Instant::now();
    let mut asked =
        [&["status"][..], &["daemon", "stop"]].map(|args| open(&daemon, &daemon.0, args));
    while since.elapsed() < Duration::from_secs(55)
        && !asked.iter_mut().all(|client| client.try_wait().unwrap().is_some())
    {
        thread::sleep(Duration::from_millis(200));
    }
    let took = since.elapsed();
    let ended = asked.map(|mut client| {
        drop(client.kill());
        client.wait_with_output().unwrap()
    });
    drop(waiting);
    drop(listener);
    drop(lock);
    assert!(
        took < Duration::from_secs(55),
        "both give up after 30 s, the wait for a connection included: {took:?}"
    );
    let [status, stop] = ended.map(|out| error_of(&out));
    assert_eq!(status["code"], "unavailable", "{status}");
    let said = status["message"].as_str().unwrap();
    assert!(said.starts_with("the daemon has not answered for 30 s"), "{status}");
    assert_eq!(stop["code"], "unavailable", "{stop}");
    assert!(stop["message"].as_str().unwrap().contains("`kill -9 $(lsof -t '"), "{stop}");
    drop(daemon);
}

#[test]
fn a_wait_goes_on_for_longer_than_a_daemon_may_be_silent() {
    let daemon = Daemon::new("hung-not");
    let repo = app(&daemon, &[("slow", "sleep 40; exit 7")]);
    drop(start(&daemon, &repo, &["run", "slow"]));
    let end = ended_with(open(&daemon, &repo, &["wait", "--until", "exited", "slow"]));
    assert_eq!(end["code"], 7_i32, "{end}");
    drop(daemon);
}
