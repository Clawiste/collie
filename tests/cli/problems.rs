use crate::harness::Daemon;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn a_targets_build_warning_is_a_problem_and_an_exec_adds_none() {
    let daemon = Daemon::new("problems-build");
    let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cargo-tests"));
    let run = |args: &[&str]| {
        let out = daemon
            .cmd("t:p1", args)
            .current_dir(dir)
            .env("CARGO_TARGET_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/target/fixtures"))
            .output()
            .unwrap();
        let text = if out.status.success() { out.stdout } else { out.stderr };
        (
            out.status.success(),
            serde_json::from_slice::<Value>(&text).unwrap_or(Value::Null),
        )
    };
    for (start, name) in [
        (vec!["run", "cargo test"], "cargo test"),
        (vec!["exec", "--name", "build", "--", "cargo", "build"], "build"),
    ] {
        let (ok, reply) = run(&start);
        assert!(ok, "{reply}");
        let (waited_ok, waited) = run(&["wait", "--until", "exited", "--timeout", "120000", name]);
        assert!(waited_ok, "{waited}");
    }
    let (ok, reply) = run(&["problems"]);
    assert!(ok, "{reply}");
    let warnings: Vec<&Value> = reply["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "warning")
        .collect();
    assert_eq!(warnings.len(), 1, "{reply}");
    let w = warnings[0];
    assert_eq!(
        (&w["path"], &w["line"]),
        (&"tests/fixtures/cargo-tests/src/lib.rs".into(), &2_i32.into()),
        "{w}"
    );
    let sources: Vec<&Value> = w["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| &source["target"])
        .collect();
    assert_eq!(sources, [&Value::from("cargo test")], "the exec is no source: {w}");
}

#[test]
fn todos_are_scanned_and_those_a_branch_added_are_new() {
    let daemon = Daemon::new("problems-todo");
    let repo = daemon.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    // Apart from the user's and the system's git config, which could sign, hook or rename things.
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs([
                ("GIT_AUTHOR_NAME", "t"),
                ("GIT_AUTHOR_EMAIL", "t@t"),
                ("GIT_COMMITTER_NAME", "t"),
                ("GIT_COMMITTER_EMAIL", "t@t"),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.rs"), "// TODO: old\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["checkout", "-qb", "feat"]);
    fs::write(repo.join("a.rs"), "// TODO: old\n// FIXME: new\nTODOS lowercase todo\n").unwrap();
    git(&["commit", "-qam", "work"]);
    let todos = |args: &[&str]| {
        let (ok, reply) = daemon.collie_in(&repo, args);
        assert!(ok, "{reply}");
        reply["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["tag"].as_str().unwrap().to_owned(), i["new"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        todos(&["problems", "--rescan"]),
        [
            ("TODO".to_owned(), false.into()),
            ("FIXME".to_owned(), true.into())
        ]
    );
    assert_eq!(todos(&["problems", "--new"]), [("FIXME".to_owned(), true.into())]);
    let (_, reply) = daemon.collie_in(&repo, &["problems"]);
    assert_eq!(reply["base"]["ref"], "main", "no origin: the local default branch");
    // A fresh branch, no commits yet, with an uncommitted edit: that edit is new.
    git(&["checkout", "-q", "main"]);
    git(&["checkout", "-qb", "fresh"]);
    fs::write(repo.join("a.rs"), "// TODO: old\n// FIXME: wip\n").unwrap();
    assert_eq!(todos(&["problems", "--rescan", "--new"]), [("FIXME".to_owned(), true.into())]);
    drop(daemon);
}
