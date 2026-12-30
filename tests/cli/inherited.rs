use crate::harness::{Daemon, until, work_repo};
use crate::update::{alive, daemon_pid, kill, pid_of};
use std::env;
use std::fs;
use std::fs::{File, Permissions};
use std::io;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Starts `daemon` with `extra` open as a descriptor that children inherit, as one of its own is
/// for a moment while macOS opens it. It looks for tools in its own `bin` first.
fn start_with(daemon: &Daemon, extra: Stdio) {
    let mut cmd = Command::new("sh");
    _ = cmd
        .args([
            "-c",
            "exec 9<&0 </dev/null; exec \"$0\" daemon",
            env!("CARGO_BIN_EXE_collie"),
        ])
        .stdin(extra);
    for (key, value) in daemon.cmd("t:p1", &[]).get_envs() {
        _ = match value {
            Some(set) => cmd.env(key, set),
            None => cmd.env_remove(key),
        };
    }
    let path = format!("{}:{}", daemon.0.join("bin").display(), env::var("PATH").unwrap());
    let up = cmd.env("PATH", path).output().unwrap();
    assert!(up.status.success(), "{up:?}");
}

/// Puts `tool` in `daemon`'s `bin`: it notes in `seen` whether it got the extra descriptor, then
/// does `then`.
fn noting(daemon: &Daemon, tool: &str, then: &str) -> PathBuf {
    let (bin, seen) = (daemon.0.join("bin"), daemon.0.join("seen"));
    fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\nPATH=${{PATH#{}:}}\ngot=nothing\n( : <&9 ) 2>/dev/null && got=it\n\
        echo \"$got: {tool} $*\" >>'{}'\n{then}\n",
        bin.display(),
        seen.display()
    );
    let path = bin.join(tool);
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn a_connection_of_a_killed_daemon_ends_though_its_runs_go_on() {
    let daemon = Daemon::new("inherited-killed");
    let (mut near, far) = io::pipe().unwrap();
    start_with(&daemon, far.into());
    let (ok, run) =
        daemon.collie("t:p1", &["exec", "--local", "--name", "on", "--", "sleep", "60"]);
    assert!(ok, "{run}");
    let pid = pid_of(&daemon, "on");
    let (ended, end) = mpsc::channel();
    let reading = thread::spawn(move || {
        _ = near.read_to_end(&mut vec![]).unwrap();
        ended.send(()).unwrap();
    });
    kill("-KILL", &daemon_pid(&daemon));
    let heard = end.recv_timeout(Duration::from_secs(20));
    let runs = alive(&pid);
    kill("-KILL", &pid);
    reading.join().unwrap();
    drop(daemon);
    assert!(runs, "the run outlives a killed daemon");
    assert!(heard.is_ok(), "the run kept the daemon's end open");
}

#[test]
fn what_the_daemon_starts_inherits_none_of_its_descriptors() {
    let daemon = Daemon::new("inherited");
    let mini = Daemon::beside("inherited-b");
    assert!(mini.collie("t:b", &["status"]).0, "the remote starts");
    let forward = format!(
        "ln -sf '{}' '{}'\nexec sleep 60",
        mini.0.join("collie.sock").display(),
        daemon.0.join("remote.sock").display()
    );
    drop(noting(&daemon, "ssh", &forward));
    drop(noting(&daemon, "rsync", "exit 1"));
    drop(noting(&daemon, "docker", "exit 1"));
    drop(noting(&daemon, "git", "exec git \"$@\""));
    let own = noting(&daemon, "own", "");
    let repo = work_repo(&daemon, "proj", None);
    let mirror = mini.0.join("mirror");
    let config = format!(
        "[remote]\nhost = \"mini\"\nsocket = \"/there\"\n\n[remote.paths]\n{:?} = {mirror:?}\n",
        repo.parent().unwrap()
    );
    fs::write(daemon.0.join("config.toml"), config).unwrap();
    start_with(&daemon, File::open("/dev/null").unwrap().into());

    let own_with = |arg: &str| format!("{} {arg}", own.display());
    let prepare = |cmd: &str| {
        fs::write(repo.join("collie.toml"), format!("[prepare]\ncmd = {cmd:?}\nwatch = [\"w\"]\n"))
            .unwrap();
        fs::write(repo.join("w"), cmd).unwrap();
    };
    let run = |args: &[&str]| daemon.collie_in(&repo, args);
    let own_run = [
        "exec",
        "--local",
        "--wait",
        "--",
        own.to_str().unwrap(),
        "run",
    ];
    assert!(run(&own_run).0, "a run");
    prepare(&own_with("before-detecting"));
    drop(run(&["run", "nothing"]));
    prepare(&own_with("in-a-run"));
    fs::write(repo.join("package.json"), "{\"scripts\": {\"hi\": \"true\"}}").unwrap();
    assert!(run(&["run", "hi", "--local", "--wait"]).0, "a run that prepares");
    assert!(run(&["problems", "--rescan"]).0, "a scan");
    assert!(!run(&["dibs", "acquire", "redis"]).0, "docker doesn't run");
    until("the remote answers", || {
        run(&["status"]).1["builds"]["remote"]["error"].is_null()
    });
    drop(run(&["exec", "--remote", "--name", "away", "--", "true"]));
    let seen = fs::read_to_string(daemon.0.join("seen")).unwrap();
    drop(daemon);
    drop(mini);
    let (sweep, others): (Vec<_>, Vec<_>) = seen
        .lines()
        .filter_map(|line| line.split_once(": "))
        .partition(|(_, tool)| tool.starts_with("docker ps "));
    // Ends in 10 s at most, so it may inherit: it shows that there was something to inherit.
    assert!(sweep.iter().any(|(got, _)| *got == "it"), "nothing to inherit: {seen}");
    for (got, tool) in &others {
        assert_eq!(*got, "nothing", "{tool}");
    }
    for want in [
        "own run",
        "own before-detecting",
        "own in-a-run",
        "ssh -N ",
        "rsync ",
        "docker info ",
        "git -C ",
    ] {
        assert!(others.iter().any(|(_, tool)| tool.starts_with(want)), "no {want}: {seen}");
    }
    for want in [" rev-parse ", " grep ", " ls-files -z --others --ignored "] {
        assert!(others.iter().any(|(_, tool)| tool.contains(want)), "no git {want}: {seen}");
    }
}
