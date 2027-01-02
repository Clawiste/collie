use crate::harness::{Daemon, PATIENCE, until, work_repo};
use crate::hung::Frozen;
use crate::update::{ask, build, fake, kill, update};
use crate::update_wait::waiting_update;
use pty_process::Size;
use pty_process::blocking::{Command, Pty, open};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::net::Shutdown;
use std::num::NonZero;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) struct Pane {
    pub(crate) child: Child,
    pty: Arc<Pty>,
    pub(crate) terminal: Arc<Mutex<vt100::Parser>>,
}

impl Pane {
    pub(crate) fn open(daemon: &Daemon) -> Self {
        Self::open_with(daemon, &[])
    }

    pub(crate) fn open_with(daemon: &Daemon, env: &[(&str, &str)]) -> Self {
        let (rows, cols) = (NonZero::new(34).unwrap(), NonZero::new(120).unwrap());
        let (pty, pts) = open().unwrap();
        pty.resize(Size::new(rows.get(), cols.get())).unwrap();
        let mut cmd = daemon.cmd("t:p1", &["tui"]);
        _ = cmd
            .current_dir(work_repo(daemon, "shop", Some("node-app")))
            .env("TERM", "xterm-256color")
            .envs(env.iter().copied());
        let child = Command::from(cmd).spawn(pts).unwrap();
        let pane = Self {
            child,
            pty: Arc::new(pty),
            terminal: Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0))),
        };
        let (output, screen) = (Arc::clone(&pane.pty), Arc::clone(&pane.terminal));
        // Once the pane is gone, a read is an error on Linux and empty on macOS.
        drop(thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(len @ 1..) = output.as_ref().read(&mut buf) {
                screen.lock().unwrap().process(&buf[..len]);
            }
        }));
        pane
    }

    /// Makes room for several messages on the bottom line, which is cut at the right edge.
    pub(crate) fn widen(&self) {
        let (rows, cols) = (NonZero::new(34).unwrap(), NonZero::new(400).unwrap());
        self.terminal.lock().unwrap().screen_mut().set_size(rows, cols);
        self.pty.resize(Size::new(rows.get(), cols.get())).unwrap();
        // A key read together with a resize is lost until the next key comes (crossterm 0.29).
        until("the pane is drawn at its new width", || {
            let terminal = self.terminal.lock().unwrap();
            terminal.screen().rows(120, 280).any(|row| row.ends_with("? keys"))
        });
    }

    pub(crate) fn press(&self, keys: &str) {
        self.pty.as_ref().write_all(keys.as_bytes()).unwrap();
    }

    pub(crate) fn shows(&self, text: &str) {
        let t0 = Instant::now();
        loop {
            let shown = self.terminal.lock().unwrap().screen().contents();
            if shown.contains(text) {
                return;
            }
            assert!(t0.elapsed() < PATIENCE, "no {text:?} in the pane:\n{shown}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Clicks where `text` first shows.
    fn click(&self, text: &str) {
        self.shows(text);
        let rows: Vec<String> = self.terminal.lock().unwrap().screen().rows(0, 120).collect();
        let (row, column) = (1_u16..)
            .zip(&rows)
            .find_map(|(row, line)| Some((row, line.split_once(text)?.0.chars().count())))
            .unwrap();
        self.press(&format!("\u{1b}[<0;{};{row}M", column.checked_add(1).unwrap()));
    }
}

/// Stands between the pane and its daemon, and holds each request for one method back.
pub(crate) struct HeldBack {
    sock: PathBuf,
    behind: PathBuf,
    requests: Arc<Mutex<Vec<(String, UnixStream)>>>,
    /// The method of every request so far.
    pub(crate) seen: Arc<Mutex<Vec<String>>>,
    holds: Arc<AtomicBool>,
}

impl HeldBack {
    pub(crate) fn new(daemon: &Daemon, method: &'static str) -> Self {
        let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
        fs::rename(&sock, &behind).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let (held, real) = (Arc::clone(&requests), behind.clone());
        let (seen, holds) = (Arc::new(Mutex::new(vec![])), Arc::new(AtomicBool::new(true)));
        let (asked, holding) = (Arc::clone(&seen), Arc::clone(&holds));
        drop(thread::spawn(move || {
            while let Ok((client, _)) = listener.accept() {
                let mut line = String::new();
                _ = BufReader::new(&client).read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                asked.lock().unwrap().push(request["method"].as_str().unwrap().to_owned());
                if request["method"] == method && holding.load(Ordering::SeqCst) {
                    held.lock().unwrap().push((line, client));
                } else if !pass_on(&line, client, &real) {
                    return;
                }
            }
        }));
        Self { sock, behind, requests, seen, holds }
    }

    /// Passes on what was held back, and every request from now on.
    pub(crate) fn let_through(&self) {
        self.holds.store(false, Ordering::SeqCst);
        for (line, client) in self.requests.lock().unwrap().drain(..) {
            assert!(pass_on(&line, client, &self.behind), "the daemon listens");
        }
    }

    /// Closes the connections held back, as a daemon that ends does.
    pub(crate) fn hang_up(&self) {
        self.requests.lock().unwrap().clear();
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Lets the daemon answer what was held back and take new requests itself.
    pub(crate) fn release(self) {
        fs::rename(&self.behind, &self.sock).unwrap();
        for (line, client) in self.requests.lock().unwrap().drain(..) {
            assert!(pass_on(&line, client, &self.sock), "the daemon listens");
        }
    }
}

pub(crate) fn pass_on(line: &str, client: UnixStream, daemon: &Path) -> bool {
    let Ok(server) = UnixStream::connect(daemon) else {
        return false;
    };
    write!(&server, "{line}").unwrap();
    let (asks, answers) = (client.try_clone().unwrap(), server.try_clone().unwrap());
    drop(thread::spawn(move || {
        drop(io::copy(&mut &answers, &mut &client));
        client.shutdown(Shutdown::Both)
    }));
    drop(thread::spawn(move || {
        drop(io::copy(&mut &asks, &mut &server));
        server.shutdown(Shutdown::Write)
    }));
    true
}

/// A pane with `lint` ended in the open recent runs, and `dev` running and on show.
fn pane_with_lint_and_dev(daemon: &Daemon) -> Pane {
    let pane = Pane::open(daemon);
    pane.shows("\u{25be} not running");
    pane.press("1lint\r");
    pane.shows("\u{2606} lint \u{25be} not running");
    pane.press("r");
    pane.shows("\u{25b8} recent  lint \u{2713} ");
    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    pane.press("r");
    pane.shows("listening on ");
    pane.press("3");
    pane.shows("\u{25be} recent");
    pane
}

/// `api`, which `t:p2` holds, is asked for in the pane, and `leave` picks another run before the
/// daemon answers: `answer`, a yes to the pane's question, must take over `api` and nothing else.
fn takes_over_only_api(name: &str, leave: impl FnOnce(&Pane), answer: impl FnOnce(&Pane)) {
    let daemon = Daemon::new(name);
    let shop = work_repo(&daemon, "shop", Some("node-app"));
    let tasks = "[tasks.api]\ncmd = \"sleep 300\"\n\n[tasks.web]\ncmd = \"sleep 300\"\n";
    fs::write(shop.join("collie.toml"), tasks).unwrap();
    let command = ["exec", "--name", "hold", "--", "sleep", "300"];
    for args in [&["run", "api"][..], &["run", "web"], &command] {
        assert!(daemon.cmd("t:p2", args).current_dir(&shop).output().unwrap().status.success());
    }
    let holders = || -> Vec<(String, String)> {
        let (_, status) = daemon.collie("t:p2", &["status"]);
        let live = status["processes"].as_array().unwrap().iter();
        let mut held: Vec<_> = live
            .filter(|proc| proc["ended_at"].is_null())
            .map(|proc| (proc["target"].to_string(), proc["holder"].to_string()))
            .collect();
        held.sort();
        held
    };
    // The update holds the answer to `r` back until it is cancelled.
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let pane = Pane::open(&daemon);
    pane.shows("hold");
    pane.press("1api\r");
    pane.shows("\u{2606} api \u{25be} [");
    pane.press("r");
    pane.shows("api waits for a collie daemon update");
    leave(&pane);
    kill("-INT", &updating.id().to_string());
    _ = updating.wait().unwrap();
    pane.shows("api is held by t:p2. Take it over?");
    answer(&pane);
    let mine = |held: &[(String, String)]| held.iter().any(|(_, by)| by == "\"t:p1\"");
    until("the pane took a run over", || mine(&holders()));
    let held = holders();
    until("the question is closed", || {
        !pane.terminal.lock().unwrap().screen().contents().contains("Take it over?")
    });
    drop(pane);
    drop(daemon);
    let expected = [("api", "t:p1"), ("hold", "t:p2"), ("web", "t:p2")]
        .map(|(target, by)| (format!("\"{target}\""), format!("\"{by}\"")));
    assert_eq!(held, expected, "only api is taken over");
}

impl Drop for Pane {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

#[test]
fn the_pane_runs_a_target_in_a_real_terminal() {
    let daemon = Daemon::new("pane");
    let mut pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("?");
    pane.shows("these keys; ? or esc closes");
    pane.press("\u{1b}");
    pane.shows("? keys");

    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    pane.press("r");
    pane.shows("listening on ");
    pane.shows("dev \u{25be} [running :");
    let (_, status) = daemon.collie("t:p2", &["status"]);
    assert_eq!(status["processes"][0]["target"], "dev", "the scratch daemon runs it: {status}");
    assert_eq!(status["processes"][0]["holder"], "t:p1", "for the pane's holder: {status}");

    pane.press("s");
    pane.shows("dev \u{25be} not running");

    pane.press("q");
    until("the terminal is restored", || {
        !pane.terminal.lock().unwrap().screen().alternate_screen()
    });
    let mut exit = None;
    until("the pane quit", || {
        exit = pane.child.try_wait().unwrap();
        exit.is_some()
    });
    assert!(exit.unwrap().success(), "q ends the pane cleanly: {exit:?}");

    let (_, stopped) = daemon.collie("t:p2", &["status"]);
    drop(daemon);
    assert_eq!(stopped["processes"], json!([]), "s stopped the server: {stopped}");
}

#[test]
fn a_failed_test_run_opens_its_results_by_itself() {
    let daemon = Daemon::new("pane-tests");
    let pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1test\u{1b}[B\r");
    pane.shows("\u{2606} test \u{25be} not running");
    pane.press("r");
    pane.shows("\u{2717} 1 failed  \u{2713} 1");
    pane.shows("all tests");
    pane.press("t");
    pane.shows("enter expand");
    pane.press("2");
    pane.shows("all tests");
    drop(daemon);
}

#[test]
fn a_failed_test_run_leaves_the_logs_that_the_person_chose() {
    let daemon = Daemon::new("pane-logs");
    let pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1test\u{1b}[B\r");
    pane.shows("\u{2606} test \u{25be} not running");
    pane.press("r");
    pane.shows("all tests");
    pane.press("t");
    pane.shows("enter expand");
    pane.press("r3");
    let shown = || pane.terminal.lock().unwrap().screen().contents();
    let recent = || -> Vec<String> {
        shown()
            .lines()
            .skip_while(|line| !line.contains("\u{25be} recent"))
            .map(|line| line.chars().take(36).collect::<String>())
            .filter(|line| line.contains("test ") && line.contains(" \u{2717} 1 failed "))
            .collect()
    };
    until("recent lists both failed runs", || recent().len() == 2);
    let ended = shown();
    for (keys, picked) in [("kj", 1), ("k", 0)] {
        pane.press(keys);
        until("recent marks the picked run", || {
            recent().get(picked).is_some_and(|line| line.contains("\u{203a}test"))
        });
    }
    let chosen = shown();
    drop(pane);
    drop(daemon);
    assert!(!ended.contains("all tests"), "the logs stay on show:\n{ended}");
    assert!(!chosen.contains("all tests"), "a recent run picked too:\n{chosen}");
}

#[test]
fn a_daemon_stopped_while_the_pane_is_open_stays_stopped() {
    let daemon = Daemon::new("pane-stop");
    let pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1test\u{1b}[B\r");
    pane.shows("\u{2606} test \u{25be} not running");
    let listed = || {
        let screen = pane.terminal.lock().unwrap().screen().contents();
        let rows = screen.lines().map(|line| line.chars().take(36).collect::<String>());
        rows.filter(|row| row.contains("test ") && row.contains(" \u{2717} 1 failed "))
            .count()
    };
    pane.press("r");
    pane.shows("all tests");
    pane.press("r3");
    until("recent lists both failed runs", || listed() == 2);
    // The pane falls back to the first run, whose results it hasn't got, when the second goes.
    assert!(daemon.collie("t:p2", &["daemon", "stop"]).0, "it stops");
    pane.shows("daemon gone");
    let (_, again) = daemon.collie("t:p2", &["daemon", "stop"]);
    assert_eq!(again["running"], false, "the pane started no daemon: {again}");

    assert!(daemon.collie("t:p2", &["status"]).0, "a command starts one");
    until("the pane reconnects", || {
        !pane.terminal.lock().unwrap().screen().contents().contains("daemon gone")
    });
    pane.press("2");
    pane.shows("all tests");
    drop(daemon);
}

#[test]
fn keys_work_while_the_daemon_hangs_and_the_pane_recovers_after() {
    let daemon = Daemon::new("pane-hung");
    let pane = pane_with_lint_and_dev(&daemon);
    let frozen = Frozen::new(&daemon);
    pane.press("P?");
    pane.shows("? or esc closes");
    pane.press("?j");
    pane.shows("loading\u{2026}");
    pane.shows("daemon gone");
    drop(frozen);
    until("the pane reconnects", || {
        !pane.terminal.lock().unwrap().screen().contents().contains("daemon gone")
    });
    pane.shows("lint ok");
    pane.shows("\u{2606} lint \u{25be}");
    pane.shows("\u{25be} recent");
    pane.press("1dev\r");
    pane.shows("listening on ");
    drop(pane);
    drop(daemon);
}

#[test]
fn moving_through_runs_goes_on_while_a_log_loads() {
    let daemon = Daemon::new("pane-silent-logs");
    let pane = pane_with_lint_and_dev(&daemon);
    let held = HeldBack::new(&daemon, "logs");
    pane.press("j");
    pane.shows("\u{2606} lint \u{25be}");
    pane.shows("loading\u{2026}");
    pane.press("?");
    pane.shows("? or esc closes");
    pane.press("?");
    pane.press(&"kj".repeat(20));
    pane.press("k");
    pane.shows("\u{2606} dev \u{25be}");
    pane.shows("loading\u{2026}");
    assert_eq!(held.count(), 1, "one log request is out, however many runs were passed");
    held.release();
    pane.shows("listening on ");
    let shown = pane.terminal.lock().unwrap().screen().contents();
    assert!(!shown.contains("lint ok"), "the late log of lint is not shown: {shown}");
    drop(daemon);
}

#[test]
fn quitting_waits_for_no_log() {
    let daemon = Daemon::new("pane-quit-loading");
    let mut pane = pane_with_lint_and_dev(&daemon);
    let held = HeldBack::new(&daemon, "logs");
    pane.press("j");
    pane.shows("loading\u{2026}");
    pane.press("q");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    assert_eq!(held.count(), 1, "its log was still on its way");
    held.release();
    drop(daemon);
}

#[test]
fn a_stopped_run_stays_on_show_while_the_history_loads() {
    let daemon = Daemon::new("pane-history");
    let pane = pane_with_lint_and_dev(&daemon);
    pane.press("j");
    pane.shows("\u{2606} lint \u{25be}");
    pane.shows("lint ok");
    let held = HeldBack::new(&daemon, "history");
    let (stopped, reply) = daemon.collie_in(&daemon.0.join("work/shop"), &["stop", "lint"]);
    assert!(stopped, "{reply}");
    until("the pane asks for the ended runs", || held.count() > 0);
    let (ok, lease) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
    assert!(ok, "{lease}");
    pane.press("?");
    pane.shows("? or esc closes");
    pane.press("?");
    let still_shown = || {
        pane.shows("lint ok");
        let shown = pane.terminal.lock().unwrap().screen().contents();
        assert!(shown.contains("\u{2606} lint \u{25be}"), "lint stays picked: {shown}");
    };
    still_shown();
    assert_eq!(held.count(), 1, "a further status asks for no second history");
    held.release();
    pane.shows(&format!("port {}", lease["port"]));
    still_shown();
    drop(daemon);
}

#[test]
fn a_daemon_that_ends_before_it_lists_the_targets_leaves_them_on_show() {
    let daemon = Daemon::new("pane-keeps-targets");
    assert!(daemon.collie("t:p1", &["status"]).0, "a daemon runs");
    let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
    fs::rename(&sock, &behind).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    let (lists, subscribed) = (Arc::new(AtomicU32::new(1)), Arc::new(Mutex::new(None)));
    let (asked, stream, real) = (Arc::clone(&lists), Arc::clone(&subscribed), behind.clone());
    drop(thread::spawn(move || {
        while let Ok((client, _)) = listener.accept() {
            let mut line = String::new();
            _ = BufReader::new(&client).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let whole = request["method"] == "targets" && request["params"]["sims"].is_null();
            if whole && asked.fetch_add(1, Ordering::SeqCst) == 0 {
                continue;
            }
            let Ok(server) = UnixStream::connect(&real) else {
                return;
            };
            if request["method"] == "subscribe" {
                *stream.lock().unwrap() = Some(server.try_clone().unwrap());
            }
            write!(&server, "{line}").unwrap();
            drop(thread::spawn(move || io::copy(&mut &server, &mut &client)));
        }
    }));
    let pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    let contents = || pane.terminal.lock().unwrap().screen().contents();
    let asked_again = || {
        let shown = contents();
        assert!(shown.contains("\u{2606} dev \u{25be}"), "the targets stay: {shown}");
        lists.load(Ordering::SeqCst) >= 2
    };
    lists.store(0, Ordering::SeqCst);
    let tasks = "[tasks.fresh]\ncmd = \"sleep 300\"\n";
    fs::write(daemon.0.join("work/shop/collie.toml"), tasks).unwrap();
    until("the pane asks again for changed targets", asked_again);
    lists.store(0, Ordering::SeqCst);
    let events: UnixStream = subscribed.lock().unwrap().take().unwrap();
    events.shutdown(Shutdown::Both).unwrap();
    until("the pane asks again after a reconnect", asked_again);
    until("the pane is back", || !contents().contains("daemon gone"));
    pane.press("1fresh\r");
    pane.shows("\u{2606} fresh \u{25be} not running");
    fs::rename(&behind, &sock).unwrap();
    drop(pane);
    drop(daemon);
}

#[test]
fn opening_a_failure_goes_to_the_logs_at_once_and_shows_it_when_the_daemon_answers() {
    let daemon = Daemon::new("pane-failure");
    let pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1test\u{1b}[B\r");
    pane.shows("\u{2606} test \u{25be} not running");
    pane.press("r");
    pane.shows("all tests");
    let frozen = Frozen::new(&daemon);
    pane.press("2\r");
    pane.shows("loading\u{2026}");
    drop(frozen);
    pane.shows("sum.test.js");
    drop(pane);
    drop(daemon);
}

#[test]
fn quitting_says_that_a_run_was_not_sent() {
    let daemon = Daemon::new("pane-not-sent");
    let mut pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
    fs::rename(&sock, &behind).unwrap();
    drop(UnixListener::bind(&sock).unwrap());
    pane.press("rq");
    pane.shows("something you asked for was not sent in time; do it again");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    fs::rename(&behind, &sock).unwrap();
    let (_, status) = daemon.collie("t:p2", &["status"]);
    drop(daemon);
    assert_eq!(status["processes"], json!([]), "nothing started: {status}");
}

#[test]
fn quitting_says_that_sending_a_run_failed() {
    let daemon = Daemon::new("pane-send-fails");
    let mut pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    let (files, kept) = (["collie.sock", "daemon.lock", "daemon.log"], daemon.0.join("kept"));
    fs::create_dir_all(&kept).unwrap();
    for file in files {
        fs::rename(daemon.0.join(file), kept.join(file)).unwrap();
    }
    drop(UnixListener::bind(daemon.0.join("collie.sock")).unwrap());
    let held = File::create(daemon.0.join("daemon.lock")).unwrap();
    held.try_lock().unwrap();
    let no_log = daemon.0.join("daemon.log");
    fs::create_dir_all(&no_log).unwrap();
    pane.press("rq");
    until("the pane closed", || {
        !pane.terminal.lock().unwrap().screen().contents().contains("\u{2606} dev")
    });
    drop(held);
    pane.shows("something you asked for was not sent; do it again");
    let shown = pane.terminal.lock().unwrap().screen().contents();
    assert!(!shown.contains("in time"), "sending failed, it didn't wait: {shown}");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());
    fs::remove_dir(no_log).unwrap();
    for file in files {
        fs::rename(kept.join(file), daemon.0.join(file)).unwrap();
    }
    drop(daemon);
}

#[test]
fn recent_shows_a_run_as_it_ends_and_stays_open_in_the_next_pane() {
    let daemon = Daemon::new("pane-recent");
    let mut pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1lint\r");
    pane.shows("\u{2606} lint \u{25be} not running");
    pane.press("r");
    pane.shows("\u{25b8} recent  lint \u{2713} ");
    pane.press("3");
    pane.shows("\u{25be} recent");
    pane.press("q");
    until("the pane quit", || pane.child.try_wait().unwrap().is_some());

    let next = Pane::open(&daemon);
    next.shows("\u{25be} recent");
    next.press("3");
    next.shows("\u{25b8} recent  lint \u{2713} ");
    drop(daemon);
}

#[test]
fn the_pane_goes_on_while_its_run_waits_for_an_update() {
    let daemon = Daemon::new("pane-update");
    let hold = ["exec", "--name", "hold", "--", "sleep", "600"];
    assert!(daemon.collie("t:p2", &hold).0, "it runs");
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let pane = Pane::open(&daemon);
    pane.shows("hold");
    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    pane.press("r");
    pane.shows("dev waits for a collie daemon update");
    pane.press("?");
    pane.shows("these keys; ? or esc closes");
    pane.press("\u{1b}");
    pane.shows("? keys");
    pane.shows("dev waits for a collie daemon update");
    kill("-INT", &updating.id().to_string());
    _ = updating.wait().unwrap();
    pane.shows("listening on ");
    drop(daemon);
}

#[test]
fn y_takes_over_the_target_in_the_question_not_the_selected_one() {
    let select_web = |pane: &Pane| {
        pane.press("1web\r");
        pane.shows("\u{2606} web \u{25be} [");
    };
    takes_over_only_api("pane-take", select_web, |pane| pane.press("y"));
}

#[test]
fn a_click_takes_over_the_target_in_the_question_while_a_command_is_on_show() {
    let show_hold = |pane: &Pane| {
        pane.click("hold");
        pane.press("r");
        pane.shows("hold is a `collie exec` command");
    };
    takes_over_only_api("pane-take-exec", show_hold, |pane| pane.click("y take over"));
}

#[test]
fn a_run_an_update_held_starts_once_after_it() {
    let daemon = Daemon::new("pane-held");
    let shop = work_repo(&daemon, "shop", Some("node-app"));
    let tasks = "[tasks.api]\ncmd = \"echo ran >> ran; sleep 300\"\n";
    fs::write(shop.join("collie.toml"), tasks).unwrap();
    let by_other = |args: &[&str]| {
        let out = daemon.cmd("t:p2", args).current_dir(&shop).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    by_other(&["exec", "--name", "hold", "--", "sleep", "300"]);
    let mut updating = waiting_update(&daemon, &build(&daemon, "second", 60), &[]);
    let pane = Pane::open(&daemon);
    pane.shows("hold");
    pane.press("1api\r");
    pane.shows("\u{2606} api \u{25be} not running");
    pane.press("r");
    pane.shows("api waits for a collie daemon update");
    assert!(!shop.join("ran").exists(), "it is held");
    by_other(&["stop", "hold"]);
    assert!(updating.wait().unwrap().success(), "the update went through");
    until("the held run has written", || {
        fs::read(shop.join("ran")).is_ok_and(|text| !text.is_empty())
    });
    pane.shows("\u{2606} api \u{25be} [");
    assert_eq!(fs::read_to_string(shop.join("ran")).unwrap(), "ran\n", "once");
    drop(pane);
    drop(daemon);
}

#[test]
fn a_run_asked_for_right_before_quitting_starts() {
    let daemon = Daemon::new("pane-run-quit");
    let pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    pane.press("rq");
    until("dev runs", || {
        daemon.collie("t:p2", &["status"]).1["processes"][0]["target"] == "dev"
    });
    drop(daemon);
}

#[test]
fn a_selected_dib_is_renewed_and_released_and_the_others_stay() {
    let daemon = Daemon::new("pane-dibs");
    let ports = [(), ()].map(|()| {
        let (ok, lease) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
        assert!(ok, "{lease}");
        lease["port"].clone()
    });
    let leases = || daemon.collie("t:p2", &["status"]).1["leases"].clone();
    let before = leases();
    let pane = Pane::open(&daemon);
    pane.shows("held without a run");
    let [released, kept] = ports;
    pane.press("4");
    pane.shows("4 next dib");
    pane.press("n");
    pane.shows(&format!("renewed port {released} for 2h"));
    let renewed = leases();
    pane.press("x");
    pane.shows(&format!("released port {released}"));
    until("one lease is left", || leases().as_array().is_some_and(|left| left.len() == 1));
    let after = leases();
    drop(daemon);
    assert!(
        renewed[0]["expires_at"].as_u64() > before[0]["expires_at"].as_u64(),
        "n renews: {before} {renewed}"
    );
    assert_eq!(renewed[1], before[1], "n leaves the other dib alone");
    assert_eq!(after[0]["port"], kept, "x leaves the other dib alone: {after}");
}

fn tests_end_while_refused(daemon: &Daemon, param: &'static str) -> Pane {
    let pane = Pane::open(daemon);
    pane.shows("\u{25be} not running");
    pane.press("1test\u{1b}[B\r");
    pane.shows("\u{2606} test \u{25be} not running");
    let (sock, behind) = (daemon.0.join("collie.sock"), daemon.0.join("behind.sock"));
    fs::rename(&sock, &behind).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    drop(thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut line = String::new();
            _ = BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let answer = if request["method"] == "tests" && !request["params"][param].is_null() {
                let error = json!({"code": "unavailable", "message": "moving to another build"});
                format!("{}\n", json!({"id": 1_i32, "error": error, "resend": {}}))
            } else {
                let mut passed_on = UnixStream::connect(&behind).unwrap();
                passed_on.write_all(line.as_bytes()).unwrap();
                let mut answered = String::new();
                _ = BufReader::new(passed_on).read_line(&mut answered).unwrap();
                answered
            };
            drop(stream.write_all(answer.as_bytes()));
        }
    }));
    pane.press("r");
    pane.shows("\u{2717} 1 failed");
    pane.press("2");
    pane
}

#[test]
fn a_run_whose_results_an_update_refused_shows_them_after_it() {
    let daemon = Daemon::new("pane-refused-run");
    let pane = tests_end_while_refused(&daemon, "process");
    pane.shows("from another run \u{b7} results not loaded: ");
    fs::rename(daemon.0.join("behind.sock"), daemon.0.join("collie.sock")).unwrap();
    let (ok, moved) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{moved}");
    until("the run's own results show", || {
        let shown = pane.terminal.lock().unwrap().screen().contents();
        shown.contains("all tests")
            && !shown.contains("from another run")
            && !shown.contains("daemon gone")
    });
    drop(daemon);
}

#[test]
fn a_target_whose_results_a_failed_update_refused_shows_them_after_it() {
    let daemon = Daemon::new("pane-refused-target");
    let pane = tests_end_while_refused(&daemon, "target");
    pane.shows("all tests");
    let (ok, stopped) = daemon.collie_in(&daemon.0.join("work/shop"), &["stop", "test"]);
    assert!(ok, "{stopped}");
    pane.shows("results not loaded: ");
    fs::rename(daemon.0.join("behind.sock"), daemon.0.join("collie.sock")).unwrap();
    let fails_later = "if [ -e checked ]; then exit 1; fi; touch checked";
    let frames = ask(&daemon, &fake(&daemon, "second", fails_later));
    assert_eq!(frames.len(), 2, "it fails only once the daemon has closed: {frames:?}");
    assert_eq!(frames[1]["error"]["code"], "unavailable", "{frames:?}");
    pane.shows("all tests");
    drop(daemon);
}

#[test]
fn releasing_the_port_of_a_run_says_that_it_stops_the_run_and_stops_it() {
    let daemon = Daemon::new("pane-dib-run");
    let pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1dev\r");
    pane.shows("\u{2606} dev \u{25be} not running");
    pane.press("r");
    pane.shows("listening on ");
    pane.press("4");
    pane.shows("x release, stops dev  n renew 2h");
    pane.press("x");
    pane.shows(", stopped dev");
    pane.shows("dev \u{25be} not running");
    drop(daemon);
}

#[test]
fn the_target_list_finds_a_target_and_starts_nothing() {
    let daemon = Daemon::new("pane-targets");
    let pane = Pane::open(&daemon);
    pane.shows("\u{25be} not running");
    pane.press("1");
    pane.shows("type to filter");
    pane.press("lint");
    pane.shows("lint\u{258f} 1 of ");
    pane.press("\r");
    pane.shows("\u{2606} lint \u{25be} not running");
    let (_, status) = daemon.collie("t:p2", &["status"]);
    assert_eq!(status["processes"], json!([]), "choosing starts nothing: {status}");

    let (ok, reply) = daemon.collie_in(&daemon.0.join("work/shop"), &["pin", "lint"]);
    assert!(ok, "{reply}");
    pane.shows("\u{2605} lint \u{25be} not running");
    pane.press("P");
    pane.shows("\u{2606} lint \u{25be} not running");
    drop(daemon);
}
