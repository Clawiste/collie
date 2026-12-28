use crate::harness::{Daemon, work_repo};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;

/// The names `targets` in `dir` reports as pinned.
fn pinned(daemon: &Daemon, dir: &Path) -> Vec<String> {
    let (ok, reply) = daemon.collie_in(dir, &["targets"]);
    assert!(ok, "{reply}");
    reply["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|target| target["pinned"] == true)
        .map(|target| target["name"].as_str().unwrap().to_owned())
        .collect()
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status();
    assert!(status.unwrap().success(), "git {args:?}");
}

fn stored(daemon: &Daemon) -> Value {
    serde_json::from_slice(&fs::read(daemon.0.join("pins.json")).unwrap()).unwrap()
}

#[test]
fn a_pin_is_shared_by_worktrees_and_survives_a_daemon_restart() {
    let daemon = Daemon::new("pins-worktrees");
    let repo = work_repo(&daemon, "pins-worktrees", Some("node-app"));
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["worktree", "add", "-q", "../other"]);
    let other = repo.parent().unwrap().join("other");
    let (ok, reply) = daemon.collie_in(&repo, &["pin", "dev"]);
    assert_eq!((ok, reply), (true, json!({"target": "dev", "pinned": true})));
    let (again_ok, again) = daemon.collie_in(&repo, &["pin", "dev"]);
    assert_eq!((again_ok, again), (true, json!({"target": "dev", "pinned": true})));
    assert_eq!(pinned(&daemon, &other), ["dev"]);
    let (stopped, _) = daemon.collie_in(&repo, &["daemon", "stop"]);
    assert!(stopped);
    assert_eq!(pinned(&daemon, &other), ["dev"], "after a restart");
    let (rm_ok, removed) = daemon.collie_in(&other, &["pin", "dev", "--rm"]);
    assert_eq!((rm_ok, removed), (true, json!({"target": "dev", "pinned": false})));
    let (left, file) = (pinned(&daemon, &repo), stored(&daemon));
    drop(daemon);
    assert_eq!(left, Vec::<String>::new());
    assert_eq!(file, json!({}), "an unpin leaves no empty entries");
}

#[test]
fn targets_of_the_same_name_in_two_folders_are_pinned_apart() {
    let daemon = Daemon::new("pins-folders");
    let repo = work_repo(&daemon, "pins-folders", Some("node-app"));
    let admin = repo.join("packages/admin");
    fs::create_dir_all(&admin).unwrap();
    _ = fs::copy(repo.join("package.json"), admin.join("package.json")).unwrap();
    let (ok, reply) = daemon.collie_in(&admin, &["pin", "dev"]);
    assert!(ok, "{reply}");
    assert_eq!(pinned(&daemon, &admin), ["dev"]);
    let (at_root, file) = (pinned(&daemon, &repo), stored(&daemon));
    drop(daemon);
    assert_eq!(at_root, Vec::<String>::new(), "the root's `dev` is another target");
    let common = repo.join(".git").to_string_lossy().into_owned();
    assert_eq!(file, json!({common: {"packages/admin": ["dev"]}}));
}

#[test]
fn outside_git_a_pin_is_stored_under_the_folder() {
    let daemon = Daemon::new("pins-no-git");
    fs::create_dir_all(daemon.0.join("plain")).unwrap();
    let dir = fs::canonicalize(daemon.0.join("plain")).unwrap();
    fs::write(dir.join("package.json"), r#"{"scripts": {"dev": "true"}}"#).unwrap();
    // The daemon, started by this first call, finds no repo above the state dir: without the
    // ceiling it would find collie's own.
    let out = daemon
        .cmd("t:p1", &["pin", "dev"])
        .current_dir(&dir)
        .env("GIT_CEILING_DIRECTORIES", fs::canonicalize(&daemon.0).unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (listed, file) = (pinned(&daemon, &dir), stored(&daemon));
    drop(daemon);
    assert_eq!(listed, ["dev"]);
    let key = dir.to_string_lossy().into_owned();
    assert_eq!(file, json!({key: {"": ["dev"]}}));
}

#[test]
fn a_damaged_pins_file_fails_a_pin_and_is_left_alone() {
    let daemon = Daemon::new("pins-damaged");
    let repo = work_repo(&daemon, "pins-damaged", Some("node-app"));
    let file = daemon.0.join("pins.json");
    fs::write(&file, "{ not json").unwrap();
    let (ok, reply) = daemon.collie_in(&repo, &["pin", "dev"]);
    let listed = pinned(&daemon, &repo);
    let left = fs::read_to_string(&file).unwrap();
    drop(daemon);
    assert!(!ok, "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("pins.json"), "the error names the file: {message}");
    assert_eq!(listed, Vec::<String>::new(), "`targets` still answers, with no pins");
    assert_eq!(left, "{ not json");
}

#[test]
fn pin_set_refuses_an_unknown_target_and_a_missing_pinned() {
    let daemon = Daemon::new("pins-refused");
    let repo = work_repo(&daemon, "pins-refused", Some("node-app"));
    let (ok, unknown) = daemon.collie_in(&repo, &["pin", "nope"]);
    assert_eq!((ok, &unknown["error"]["code"]), (false, &"not_found".into()), "{unknown}");
    assert_eq!(unknown["error"]["message"], format!("no target nope in {}", repo.display()));
    let call = |method: &str, params: Value| {
        let mut socket = UnixStream::connect(daemon.0.join("collie.sock")).unwrap();
        writeln!(socket, "{}", json!({"id": 1_i32, "method": method, "params": params})).unwrap();
        let mut line = String::new();
        _ = BufReader::new(socket).read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    for params in [
        json!({"cwd": repo, "target": "dev"}),
        json!({"cwd": repo, "target": "dev", "pinned": "yes"}),
    ] {
        let reply = call("pin.set", params);
        assert_eq!(reply["error"]["code"], "bad_request", "{reply}");
    }
    let nameless = call("pin.set", json!({"cwd": repo, "pinned": true}));
    assert_eq!(nameless["error"]["message"], "missing target", "{nameless}");
    let listed = call("targets", json!({"cwd": repo, "sims": false}));
    drop(daemon);
    let targets = listed["result"]["targets"].as_array().unwrap();
    assert!(
        !targets.is_empty() && targets.iter().all(|target| target["pinned"] == false),
        "every target says whether it is pinned, also without sims: {listed}"
    );
}
