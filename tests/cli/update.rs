use crate::harness::{Daemon, until, work_repo};
use serde_json::{Value, json};
use std::fs;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Prints numbered lines, each in two halves, so that nearly every moment falls inside one.
pub(crate) const COUNT: &str =
    "i=0; while :; do i=$((i+1)); printf 'line %s' $i; sleep 0.02; echo ' end'; done";

const LEAVE: &str = "import os, sys, time
if os.fork():
    sys.exit(0)
os.setsid()
open('left', 'w').write(str(os.getpid()))
for beat in range(600):
    print('beat', beat, flush=True)
    open('beat', 'w').write(str(beat))
    time.sleep(0.1)
";

pub(crate) fn app(daemon: &Daemon, scripts: &[(&str, &str)]) -> PathBuf {
    let repo = work_repo(daemon, "app", Some("node-app"));
    let mut all = json!({"dev": "node server.js"});
    for (name, script) in scripts {
        // A file: npm's own quoting of the command stays out of it.
        fs::write(repo.join(format!("{name}.sh")), script).unwrap();
        all[*name] = format!("sh {name}.sh").into();
    }
    let package = json!({"name": "app", "private": true, "scripts": all});
    fs::write(repo.join("package.json"), package.to_string()).unwrap();
    repo
}

pub(crate) fn build(daemon: &Daemon, name: &str, later: u64) -> PathBuf {
    let this = Path::new(env!("CARGO_BIN_EXE_collie"));
    let copy = daemon.0.join(name);
    _ = fs::copy(this, &copy).unwrap();
    let built = fs::metadata(this).unwrap().modified().unwrap();
    let file = File::options().write(true).open(&copy).unwrap();
    file.set_modified(built.checked_add(Duration::from_secs(later)).unwrap())
        .unwrap();
    fs::canonicalize(copy).unwrap()
}

pub(crate) fn fake(daemon: &Daemon, name: &str, script: &str) -> PathBuf {
    let real = build(daemon, &format!("{name}-real"), 60);
    let path = daemon.0.join(name);
    let head = format!("#!/bin/sh\nREAL='{}'\ncd '{}'\n", real.display(), daemon.0.display());
    fs::write(&path, format!("{head}{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::canonicalize(path).unwrap()
}

pub(crate) fn update(daemon: &Daemon, binary: &Path) -> (bool, Value) {
    collie_of(binary, daemon, &["daemon", "update"])
}

fn collie_of(binary: &Path, daemon: &Daemon, args: &[&str]) -> (bool, Value) {
    let same = daemon.cmd("t:p1", args);
    let mut cmd = Command::new(binary);
    _ = cmd.args(same.get_args()).current_dir(same.get_current_dir().unwrap());
    for (key, value) in same.get_envs() {
        _ = match value {
            Some(set) => cmd.env(key, set),
            None => cmd.env_remove(key),
        };
    }
    let out = cmd.output().unwrap();
    let text = if out.status.success() { out.stdout } else { out.stderr };
    (out.status.success(), serde_json::from_slice(&text).unwrap_or(Value::Null))
}

pub(crate) fn ask(daemon: &Daemon, binary: &Path) -> Vec<Value> {
    let mut stream = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
    let params = json!({"binary": binary, "holder": "t:p1", "cwd": "/"});
    let request = json!({"id": 1_i32, "method": "daemon.update", "params": params});
    writeln!(stream, "{request}").unwrap();
    let mut frames = vec![];
    for line in BufReader::new(stream).lines().map_while(Result::ok) {
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["event"] == "waiting" {
            continue;
        }
        let ends = frame["event"].is_null();
        frames.push(frame);
        if ends {
            break;
        }
    }
    frames
}

pub(crate) fn frame_of(daemon: &Daemon, method: &str) -> Value {
    let mut stream = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    writeln!(stream, "{}", json!({"id": 1_i32, "method": method, "params": {}})).unwrap();
    let mut line = String::new();
    _ = BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

pub(crate) fn built(daemon: &Daemon) -> u64 {
    frame_of(daemon, "status")["built"].as_u64().unwrap()
}

pub(crate) fn daemon_pid(daemon: &Daemon) -> String {
    let status = frame_of(daemon, "status")["result"].take();
    assert!(status["pid"].is_u64(), "{status}");
    status["pid"].to_string()
}

pub(crate) fn row(daemon: &Daemon, target: &str) -> Value {
    let status = frame_of(daemon, "status")["result"].take();
    let mut procs = status["processes"].as_array().unwrap().iter();
    let mut found = procs.rfind(|proc| proc["target"] == target).unwrap().clone();
    let fields = found.as_object_mut().unwrap();
    for moving in ["output_at", "usage", "cpu", "memory"] {
        drop(fields.remove(moving));
    }
    found
}

pub(crate) fn pid_of(daemon: &Daemon, target: &str) -> String {
    until("it has a pid", || row(daemon, target)["pid"].is_u64());
    row(daemon, target)["pid"].to_string()
}

pub(crate) fn start(daemon: &Daemon, repo: &Path, args: &[&str]) -> Value {
    let (ok, run) = daemon.collie_in(repo, args);
    assert!(ok, "{run}");
    run
}

fn ended(daemon: &Daemon, repo: &Path, target: &str) -> Value {
    let args = ["wait", "--until", "exited", "--timeout", "20000", target];
    let (ok, end) = daemon.collie_in(repo, &args);
    assert!(ok, "{end}");
    end
}

/// How many whole numbered lines `count` logged, each exactly once and in order.
fn counted(daemon: &Daemon, repo: &Path) -> usize {
    let out = daemon
        .cmd("t:p1", &["logs", "--all", "count"])
        .current_dir(repo)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let records = text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let mut lines: Vec<String> = records
        .filter_map(|record| record["line"].as_str().map(str::to_owned))
        .filter(|line| line.starts_with("line "))
        .collect();
    // A stop cuts the last one short.
    drop(lines.pop_if(|line| !line.ends_with(" end")));
    for (number, line) in (1_usize..).zip(&lines) {
        assert_eq!(*line, format!("line {number} end"));
    }
    lines.len()
}

pub(crate) fn alive(pid: &str) -> bool {
    let probe = Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status();
    probe.unwrap().success()
}

pub(crate) fn kill(signal: &str, pid: &str) {
    assert!(
        Command::new("kill").args([signal, "--", pid]).status().unwrap().success(),
        "{pid} runs"
    );
}

#[test]
fn servers_keep_running_through_two_updates() {
    let daemon = Daemon::new("update-servers");
    let repo = app(&daemon, &[("count", COUNT)]);
    drop(start(&daemon, &repo, &["run", "count"]));
    drop(start(&daemon, &repo, &["run", "dev"]));
    let port_open = ["wait", "--until", "port-open", "--timeout", "15000", "dev"];
    assert!(daemon.collie_in(&repo, &port_open).0, "dev listens");
    until("count prints", || counted(&daemon, &repo) > 10);
    let dibs = frame_of(&daemon, "status")["result"]["leases"].take();
    assert_eq!(dibs[0]["port"], row(&daemon, "dev")["port"], "dev's port is held: {dibs}");
    let before = (row(&daemon, "count"), row(&daemon, "dev"));
    let mut kept = [before.0["id"].clone(), before.1["id"].clone()];
    kept.sort_by_key(Value::to_string);

    let version = env!("CARGO_PKG_VERSION");
    let own_pid = daemon_pid(&daemon);
    let mut from = built(&daemon);
    for (name, later) in [("second", 60), ("third", 120)] {
        let printed = counted(&daemon, &repo);
        let (ok, mut moved) = update(&daemon, &build(&daemon, name, later));
        assert!(ok, "{moved}");
        let to = built(&daemon);
        moved["kept"].as_array_mut().unwrap().sort_by_key(Value::to_string);
        assert_eq!(
            moved,
            json!({"updated": true, "from": {"version": version, "built": from},
                "to": {"version": version, "built": to}, "kept": kept})
        );
        assert!(to > from, "another build answers");
        assert_eq!(daemon_pid(&daemon), own_pid, "in the same process");
        from = to;
        assert_eq!((row(&daemon, "count"), row(&daemon, "dev")), before, "after {name}");
        assert_eq!(frame_of(&daemon, "status")["result"]["leases"], dibs, "after {name}");
        until("count goes on", || counted(&daemon, &repo) > printed + 20);
    }

    let (_, stopped) = daemon.collie_in(&repo, &["stop", "count", "dev"]);
    assert_eq!(stopped["stopped"].as_array().unwrap().len(), 2, "{stopped}");
    for proc in [&before.0, &before.1] {
        let pid = proc["pid"].to_string();
        until("a carried server is gone after its stop", || !alive(&pid));
    }
    assert!(counted(&daemon, &repo) > 50, "its log is whole");
    drop(daemon);
}

#[test]
fn a_child_started_after_an_update_gets_none_of_the_daemons_descriptors() {
    let python = Command::new("python3").arg("--version").output();
    drop(python.expect("this test needs python3"));
    let daemon = Daemon::new("update-descriptors");
    let repo = app(&daemon, &[("count", COUNT)]);
    drop(start(&daemon, &repo, &["run", "count"]));
    let list = "import os
for fd in range(3, 256):
    try:
        os.fstat(fd)
        print('open', fd)
    except OSError:
        pass
print('listed')";
    let open = |name: &str| {
        drop(start(&daemon, &repo, &["exec", "--name", name, "--", "python3", "-c", list]));
        drop(ended(&daemon, &repo, name));
        let out = daemon.cmd("t:p1", &["logs", name]).current_dir(&repo).output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("listed"), "{text}");
        text.matches("open ").count()
    };
    let before = open("before");
    let (ok, moved) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{moved}");
    let after = open("after");
    drop(daemon);
    assert_eq!(after, before);
}

#[test]
fn ends_before_during_and_after_an_update_are_recorded() {
    let daemon = Daemon::new("update-ends");
    let until_file = |file: &str| format!("while [ ! -e {file} ]; do sleep 0.05; done; exit 7");
    let (during, after) = (until_file("during"), until_file("after"));
    let scripts = [
        ("before", "exit 7"),
        ("during", during.as_str()),
        ("after", after.as_str()),
        ("killed-during", "sleep 60"),
        ("killed-after", "sleep 60"),
    ];
    let repo = app(&daemon, &scripts);
    for (name, _) in scripts {
        drop(start(&daemon, &repo, &["run", name]));
    }
    drop(ended(&daemon, &repo, "before"));
    for name in ["during", "after", "killed-after"] {
        drop(pid_of(&daemon, name));
    }
    fs::write(daemon.0.join("pid"), pid_of(&daemon, "killed-during")).unwrap();
    // The second check runs once the daemon no longer reads or reaps its processes.
    let script = "case \"$*\" in *--check*)
        if [ -e checked ]; then
            touch work/app/during; kill -9 -$(cat pid); sleep 1
        fi
        touch checked
    esac
    exec \"$REAL\" \"$@\"";
    let frames = ask(&daemon, &fake(&daemon, "new", script));
    assert_eq!((frames.len(), &frames[0]["event"]), (1, &json!("swapping")), "{frames:?}");
    assert_eq!(frames[0]["data"]["kept"].as_array().unwrap().len(), 4, "{frames:?}");

    let late = row(&daemon, "killed-after");
    assert_eq!(late["state"], "running", "{late}");
    fs::write(repo.join("after"), "").unwrap();
    kill("-9", &format!("-{}", late["pid"]));
    for name in ["before", "during", "after"] {
        let end = ended(&daemon, &repo, name);
        assert_eq!((&end["state"], &end["code"]), (&json!("crashed"), &json!(7_i32)), "{end}");
    }
    for name in ["killed-during", "killed-after"] {
        let end = ended(&daemon, &repo, name);
        assert_eq!((&end["state"], &end["signal"]), (&json!("crashed"), &json!(9_i32)), "{end}");
    }
    drop(daemon);
}

#[test]
fn a_kill_limit_keeps_its_time_through_an_update() {
    let daemon = Daemon::new("update-limit");
    let repo = app(&daemon, &[("slow", "sleep 60")]);
    drop(start(&daemon, &repo, &["run", "slow", "--timeout", "15000"]));
    let second = build(&daemon, "second", 60);
    let since = row(&daemon, "slow")["since"].as_u64().unwrap();
    let now = || {
        let passed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        u64::try_from(passed.as_millis()).unwrap()
    };
    until("two thirds of the limit passed", || now() >= since + 10_000);
    let asked = now();
    let (ok, moved) = update(&daemon, &second);
    assert!(ok, "{moved}");
    let end = ended(&daemon, &repo, "slow");
    drop(daemon);
    assert_eq!(end["state"], "timed-out", "{end}");
    let at = end["ended_at"].as_u64().unwrap();
    assert!(at >= since + 15_000, "killed early, after {} ms", at - since);
    assert!(at < asked + 15_000, "the limit started anew: {} ms", at - since);
}

#[test]
fn a_build_that_cannot_take_over_changes_nothing() {
    let daemon = Daemon::new("update-refused");
    let repo = app(&daemon, &[("count", COUNT)]);
    drop(start(&daemon, &repo, &["run", "count"]));
    until("count prints", || counted(&daemon, &repo) > 10);
    let before = (built(&daemon), row(&daemon, "count"));
    let corrupt = daemon.0.join("corrupt");
    fs::write(&corrupt, [0xfe_u8, 0xed, 0xfa, 0xcf, 0, 1, 2, 3]).unwrap();
    fs::set_permissions(&corrupt, fs::Permissions::from_mode(0o755)).unwrap();
    let raised = "case \"$*\" in *--check*) for file; do :; done
        sed 's/\"format\":2/\"format\":3/' \"$file\" > raised
        set -- --json daemon --foreground --check raised
    esac
    exec \"$REAL\" \"$@\"";
    let builds = [
        (
            fake(&daemon, "fails", "exit 1"),
            "the new build's check ended with exit status: 1; nothing changed",
        ),
        (
            fake(&daemon, "says", "echo no luck >&2; exit 1"),
            "the new build's check failed: no luck; nothing changed",
        ),
        (
            fake(&daemon, "hangs", "exec sleep 60"),
            "the new build's check took longer than 10 s",
        ),
        (
            fake(&daemon, "killed", "kill -9 $$"),
            "the new build's check ended with signal: 9",
        ),
        (
            fake(&daemon, "formats", raised),
            "it reads handover format 2, the daemon writes 3",
        ),
        (corrupt, "can't run"),
        (daemon.0.join("gone"), "gone: No such file or directory"),
    ];
    for (binary, reason) in builds {
        let name = binary.file_name().unwrap().to_str().unwrap();
        let frames = ask(&daemon, &binary);
        assert_eq!(frames.len(), 1, "refused before anything was frozen: {frames:?}");
        let error = &frames[0]["error"];
        assert_eq!(error["code"], "unavailable", "{error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(reason), "{message}");
        let (restart, again) = (message.contains("daemon stop"), message.contains("run again"));
        assert_eq!((restart, again), (name == "formats", name != "formats"), "{message}");
        let approval = cfg!(target_os = "macos") && matches!(name, "hangs" | "killed");
        assert_eq!(message.contains("macOS may first"), approval, "{message}");
        assert_eq!((built(&daemon), row(&daemon, "count")), before, "{}", binary.display());
    }
    let printed = counted(&daemon, &repo);
    until("count goes on", || counted(&daemon, &repo) > printed + 10);
    assert!(!daemon.0.join("handover.json").exists(), "no handover is left behind");
    drop(daemon);
}

#[test]
fn an_exec_that_fails_after_the_check_loses_nothing() {
    let daemon = Daemon::new("update-exec-fails");
    let repo = app(&daemon, &[("count", COUNT)]);
    drop(start(&daemon, &repo, &["run", "count"]));
    until("count prints", || counted(&daemon, &repo) > 10);
    let before = (built(&daemon), row(&daemon, "count"));
    let script = "if [ -e checked ]; then
        head -c 64 /dev/zero > corrupt; chmod +x corrupt; mv corrupt new
    fi
    touch checked";
    let frames = ask(&daemon, &fake(&daemon, "new", script));
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0]["event"], "swapping", "{frames:?}");
    assert_eq!(frames[1]["error"]["code"], "unavailable", "{frames:?}");
    let message = frames[1]["error"]["message"].as_str().unwrap();
    assert!(message.contains("nothing changed"), "{message}");
    assert!(!message.contains("daemon stop"), "{message}");
    assert_eq!((built(&daemon), row(&daemon, "count")), before);
    let printed = counted(&daemon, &repo);
    until("count goes on", || counted(&daemon, &repo) > printed + 10);

    let (ok, moved) = update(&daemon, &build(&daemon, "second", 120));
    assert!(ok, "the daemon that went on can still be updated: {moved}");
    assert_eq!(row(&daemon, "count"), before.1);
    let again = counted(&daemon, &repo);
    until("count goes on", || counted(&daemon, &repo) > again + 10);
    drop(daemon);
}

#[test]
fn a_failed_update_in_place_leaves_the_old_build_in_charge() {
    let daemon = Daemon::new("update-in-place");
    let own = build(&daemon, "own", 0);
    let (started, daemon_up) = collie_of(&own, &daemon, &["daemon"]);
    assert!(started, "{daemon_up}");
    let repo = app(&daemon, &[("count", COUNT)]);
    drop(start(&daemon, &repo, &["run", "count"]));
    drop(pid_of(&daemon, "count"));
    let before = (built(&daemon), row(&daemon, "count"));
    let fails_later = "if [ -e checked ]; then exit 1; fi; touch checked";
    // Moved over it, as cargo does: writing into a running program's file kills it on macOS.
    fs::rename(fake(&daemon, "next", fails_later), &own).unwrap();
    let frames = ask(&daemon, &own);
    assert_eq!(frames.len(), 2, "it fails only once the daemon has closed: {frames:?}");
    assert_eq!(frames[1]["error"]["code"], "unavailable", "{frames:?}");
    assert_eq!((built(&daemon), row(&daemon, "count")), before, "the old build answers");

    fs::rename(build(&daemon, "good", 120), &own).unwrap();
    let (ok, moved) = update(&daemon, &own);
    assert!(ok, "{moved}");
    assert_eq!(moved["updated"], true, "{moved}");
    assert_eq!(row(&daemon, "count"), before.1);
    drop(daemon);
}

#[test]
fn a_server_whose_log_cannot_be_opened_runs_on_through_an_update() {
    // 8 KB at a time: a pipe nobody reads is full after a few, and the beat stops.
    let print = "big=$(head -c 8000 /dev/zero | tr '\\0' x); i=0
        while :; do i=$((i+1)); echo $big; echo $i > beat; sleep 0.02; done";
    let daemon = Daemon::new("update-no-log");
    let repo = app(&daemon, &[("print", print)]);
    drop(start(&daemon, &repo, &["run", "print"]));
    drop(pid_of(&daemon, "print"));
    let before = row(&daemon, "print");
    let beat = || {
        let text = fs::read_to_string(repo.join("beat")).unwrap_or_default();
        text.trim().parse::<u32>().unwrap_or_default()
    };
    let logs = daemon.0.join("logs");
    let log = logs.join(format!("{}.log", before["id"].as_str().unwrap()));
    assert!(log.exists(), "{} is its log", log.display());

    fs::remove_dir_all(&logs).unwrap();
    let (ok, moved) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{moved}");
    assert_eq!(row(&daemon, "print"), before, "without the logs folder");
    until("its log goes on in a new folder", || {
        fs::metadata(&log).is_ok_and(|meta| meta.len() > 0)
    });

    fs::remove_dir_all(&logs).unwrap();
    fs::write(&logs, "in the way").unwrap();
    let (again, moved_again) = update(&daemon, &build(&daemon, "third", 120));
    assert!(again, "{moved_again}");
    assert_eq!(row(&daemon, "print"), before, "without any log");
    let last = beat();
    until("its output is still read", || beat() > last + 40);
    let said = fs::read_to_string(daemon.0.join("daemon.log")).unwrap();
    let id = before["id"].as_str().unwrap();
    assert!(said.contains(&format!("{id} runs on, but its output is dropped")), "{said}");

    kill("-9", &format!("-{}", before["pid"]));
    let end = ended(&daemon, &repo, "print");
    assert_eq!((&end["state"], &end["signal"]), (&json!("crashed"), &json!(9_i32)), "{end}");
    fs::remove_file(&logs).unwrap();
    let (last_ok, last_moved) = update(&daemon, &build(&daemon, "fourth", 180));
    assert!(last_ok, "nothing of the ended server is in the way: {last_moved}");
    assert_eq!(last_moved["kept"], json!([]), "{last_moved}");
    drop(daemon);
}

#[test]
fn a_daemon_told_to_stop_during_the_swap_stops_as_always() {
    let daemon = Daemon::new("update-stopped");
    let repo = app(&daemon, &[("quiet", "sleep 60")]);
    drop(start(&daemon, &repo, &["run", "quiet"]));
    let pid = pid_of(&daemon, "quiet");
    let own_pid = daemon_pid(&daemon);
    let script = "if [ -e checked ]; then
        touch swapping
        while [ ! -e signalled ]; do sleep 0.05; done
        sleep 1
    fi
    touch checked";
    let binary = fake(&daemon, "new", script);
    let frames = thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&daemon, &binary));
        until("the swap has begun", || daemon.0.join("swapping").exists());
        kill("-TERM", &own_pid);
        fs::write(daemon.0.join("signalled"), "").unwrap();
        asking.join().unwrap()
    });
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(
        frames[1]["error"],
        json!({"code": "stopping", "message": "the daemon is stopping"})
    );
    until("its server is stopped", || !alive(&pid));
    until("nobody listens", || UnixStream::connect(daemon.0.join("collie.sock")).is_err());
    drop(daemon);
}

#[test]
fn a_daemon_told_to_stop_while_it_closes_down_answers_and_stops_its_servers() {
    let python = Command::new("python3").arg("--version").output();
    drop(python.expect("this test needs python3"));
    let daemon = Daemon::new("update-stopped-closing");
    let repo = app(&daemon, &[("quiet", "sleep 60"), ("leave", "exec python3 leave.py")]);
    fs::write(repo.join("leave.py"), LEAVE).unwrap();
    drop(start(&daemon, &repo, &["run", "quiet"]));
    let pid = pid_of(&daemon, "quiet");
    let id = row(&daemon, "quiet")["id"].take();
    let own_pid = daemon_pid(&daemon);
    let script = "if [ -e checked ]; then
        while [ ! -e signalled ]; do sleep 0.05; done
        sleep 1
    fi
    touch checked";
    let binary = fake(&daemon, "new", script);
    let mut waiting = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
    waiting.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
    let params = json!({"target": "quiet", "until": "exited", "holder": "t:p1", "cwd": repo});
    writeln!(waiting, "{}", json!({"id": 1_i32, "method": "wait", "params": params})).unwrap();
    drop(start(&daemon, &repo, &["run", "leave"]));
    until("it left a process", || repo.join("left").exists());
    let frames = thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&daemon, &binary));
        let mut frames = BufReader::new(&waiting)
            .lines()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
        let moving = json!({"code": "unavailable",
            "message": "the daemon is moving to another build; run it again"});
        let refused = frames.next().unwrap();
        assert_eq!((&refused["error"], &refused["resend"]), (&moving, &json!({"target": id})));
        let status = json!({"id": 2_i32, "method": "status", "params": {}});
        writeln!(&waiting, "{status}").unwrap();
        let late = frames.next().unwrap();
        assert_eq!((&late["error"], &late["resend"]), (&moving, &json!({})), "a late request");
        kill("-TERM", &own_pid);
        fs::write(daemon.0.join("signalled"), "").unwrap();
        asking.join().unwrap()
    });
    kill("-9", &fs::read_to_string(repo.join("left")).unwrap());
    assert_eq!(
        frames.last().unwrap()["error"],
        json!({"code": "stopping", "message": "the daemon is stopping"}),
        "{frames:?}"
    );
    until("its server is stopped", || !alive(&pid));
    until("nobody listens", || UnixStream::connect(daemon.0.join("collie.sock")).is_err());
    drop(daemon);
}

fn herdr(daemon: &Daemon) -> Arc<Mutex<Vec<UnixStream>>> {
    let listener = UnixListener::bind(daemon.0.join("no-herdr.sock")).unwrap();
    let list = daemon.0.join("panes.json");
    let subscribers = Arc::new(Mutex::new(vec![]));
    let subscribed = Arc::clone(&subscribers);
    drop(thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let mut line = String::new();
            _ = BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap_or_default();
            let result = match request["method"].as_str() {
                Some("events.subscribe") => json!({"type": "subscription_started"}),
                Some("pane.list") => {
                    let panes = fs::read(&list).unwrap();
                    let open: Value = serde_json::from_slice(&panes).unwrap();
                    json!({"type": "pane_list", "panes": open})
                }
                _ => Value::Null,
            };
            drop(writeln!(&stream, "{}", json!({"id": request["id"], "result": result})));
            if request["method"] == "events.subscribe" {
                subscribed.lock().unwrap().push(stream);
            }
        }
    }));
    subscribers
}

#[test]
fn a_pane_closed_during_an_update_is_closed_whichever_build_goes_on() {
    for (name, first_check, second_check, frames) in [
        ("update-panes", ":", "mv after.json panes.json", 1),
        ("update-panes-kept", ":", "mv after.json panes.json; exit 1", 2),
        ("update-panes-early", "sleep 1; mv after.json panes.json", ":", 1),
    ] {
        let daemon = Daemon::new(name);
        let pane = |id: &str, terminal: &str| json!({"pane_id": id, "terminal_id": terminal});
        let list = |file: &str, panes: Value| {
            fs::write(daemon.0.join(file), panes.to_string()).unwrap();
        };
        list("panes.json", json!([pane("t:p1", "a"), pane("t:p4", "d"), pane("t:p2", "b")]));
        list("after.json", json!([pane("t:p1", "a"), pane("u:p1", "d")]));
        let subscribers = herdr(&daemon);
        let silent = "sleep 60";
        let servers = [
            ("open", "t:p1"),
            ("closed", "t:p2"),
            ("unlisted", "t:p3"),
            ("moved", "t:p4"),
        ];
        let repo = app(&daemon, &servers.map(|(server, _)| (server, silent)));
        for (server, holder) in servers {
            let run = daemon.cmd(holder, &["run", server]).current_dir(&repo).output().unwrap();
            assert!(run.status.success(), "{run:?}");
            drop(pid_of(&daemon, server));
        }
        let (held, dib) = daemon.collie("t:p2", &["dibs", "acquire", "port"]);
        assert!(held, "{dib}");
        until("it is subscribed", || !subscribers.lock().unwrap().is_empty());
        let others = || ["open", "unlisted", "moved"].map(|server| row(&daemon, server));
        let (before, closed) = (others(), pid_of(&daemon, "closed"));

        let script = format!(
            "if [ -e checked ]; then
                [ -e after.json ] && {{ {second_check}; }}
            else
                {first_check}
            fi
            touch checked
            exec \"$REAL\" \"$@\""
        );
        let said = ask(&daemon, &fake(&daemon, "new", &script));
        assert_eq!(said.len(), frames, "{said:?}");
        until("the closed pane's server is stopped", || !alive(&closed));
        until("its dib is released", || {
            frame_of(&daemon, "status")["result"]["leases"] == json!([])
        });
        assert_eq!(others(), before, "{name}: the others run on");

        list("panes.json", json!([pane("u:p1", "d")]));
        subscribers.lock().unwrap().clear();
        until("it subscribes again", || !subscribers.lock().unwrap().is_empty());
        let event = json!({"event": "pane_closed", "data": {"pane_id": "t:p4"}});
        writeln!(subscribers.lock().unwrap().last().unwrap(), "{event}").unwrap();
        let moved = before[2]["pid"].to_string();
        until("an event still closes a pane", || !alive(&moved));
        assert_eq!(row(&daemon, "open"), before[0], "{name}: a later list closes nothing");
        drop(daemon);
    }
}

#[test]
fn a_handover_left_by_a_killed_daemon_is_removed_at_the_next_start() {
    let daemon = Daemon::new("update-left-over");
    let left = daemon.0.join("handover.json");
    fs::write(&left, "{}").unwrap();
    assert!(daemon.collie("t:p1", &["daemon"]).0, "a daemon starts");
    assert!(!left.exists(), "it holds what processes printed");
    drop(daemon);
}

#[test]
fn servers_of_a_build_that_dies_taking_over_are_stopped_by_the_next_daemon() {
    for (name, on_resume) in [
        ("update-dies", "exit 1"),
        ("update-killed", "echo $$ > resuming; exec sleep 60"),
    ] {
        let daemon = Daemon::new(name);
        // Silent: one that prints ends by itself when no daemon holds its pipe, as npm 10.9 does
        // with the line it prints before the script runs.
        let repo = app(&daemon, &[("quiet", "touch began; sleep 60")]);
        drop(start(&daemon, &repo, &["run", "quiet"]));
        until("npm has printed its line", || repo.join("began").exists());
        let pid = pid_of(&daemon, "quiet");
        let script = format!(
            "case \"$*\" in *--resume*) {on_resume};; esac
            exec \"$REAL\" \"$@\""
        );
        let binary = fake(&daemon, "new", &script);
        // Its connection ends with the exec, whatever comes of it.
        let frames = ask(&daemon, &binary);
        assert_eq!((frames.len(), &frames[0]["event"]), (1, &json!("swapping")), "{frames:?}");
        if name == "update-killed" {
            let resuming = || fs::read_to_string(daemon.0.join("resuming")).unwrap_or_default();
            until("the new build runs", || !resuming().trim().is_empty());
            kill("-TERM", resuming().trim());
        }
        until("nobody listens", || UnixStream::connect(daemon.0.join("collie.sock")).is_err());
        assert!(alive(&pid), "{name}: nobody stopped it yet");
        let (ok, status) = daemon.collie("t:p1", &["status"]);
        assert!(ok, "another daemon starts: {status}");
        assert_eq!(status["processes"], json!([]), "{status}");
        until("the next daemon stopped it", || !alive(&pid));
        drop(daemon);
    }
}

#[test]
fn a_process_left_behind_by_an_ended_run_keeps_its_pipe() {
    let python = Command::new("python3").arg("--version").output();
    drop(python.expect("this test needs python3"));
    let daemon = Daemon::new("update-left");
    let repo = app(&daemon, &[("leave", "exec python3 leave.py")]);
    fs::write(repo.join("leave.py"), LEAVE).unwrap();
    drop(start(&daemon, &repo, &["run", "leave"]));
    drop(ended(&daemon, &repo, "leave"));
    let (ok, moved) = update(&daemon, &build(&daemon, "second", 60));
    assert!(ok, "{moved}");
    assert_eq!(moved["kept"], json!([]), "{moved}");
    let beat = || {
        let text = fs::read_to_string(repo.join("beat")).unwrap_or_default();
        text.parse::<u32>().unwrap_or_default()
    };
    let last = beat();
    until("it still prints", || beat() > last + 10);
    kill("-9", &fs::read_to_string(repo.join("left")).unwrap());
    drop(daemon);
}
