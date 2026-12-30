use crate::harness::{Daemon, own_git, work_repo};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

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
        let out = own_git()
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

/// Runs the task `check` in `dir`.
fn check(daemon: &Daemon, dir: &Path) {
    let (ok, reply) = daemon.collie_in(dir, &["run", "check", "--wait"]);
    assert!(ok, "{reply}");
}

/// `problems <args>` in `dir`: the whole reply, and each item's path and message.
fn listed(daemon: &Daemon, dir: &Path, args: &[&str]) -> (Value, Vec<(String, String)>) {
    let (ok, reply) = daemon.collie_in(dir, &[&["problems"], args].concat());
    assert!(ok, "{reply}");
    let get = |i: &Value, key: &str| i[key].as_str().unwrap().to_owned();
    let items = reply["items"].as_array().unwrap();
    let found = items.iter().map(|i| (get(i, "path"), get(i, "message"))).collect();
    (reply, found)
}

/// `git <args>` in `dir`, apart from the user's git config and ignore file.
fn git_in(dir: &Path, args: &[&str]) {
    let status = own_git()
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "core.excludesFile=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status();
    assert!(status.unwrap().success(), "git {args:?}");
}

#[test]
fn a_nested_worktrees_problems_are_its_own_and_not_the_repos() {
    let daemon = Daemon::new("problems-nested");
    let repo = work_repo(&daemon, "problems-nested", None);
    let git = |args: &[&str]| git_in(&repo, args);
    let task = |file: &str| {
        format!("[tasks.check]\ncmd = '''echo \"{file}:1:1: warning: in ${{PWD##*/}}\"'''\n")
    };
    for dir in ["src", "sub"] {
        fs::create_dir_all(repo.join(dir)).unwrap();
    }
    fs::write(repo.join("src/lib.rs"), "old\n").unwrap();
    fs::write(repo.join("sub/a.rs"), "old\n").unwrap();
    fs::write(repo.join("collie.toml"), task("src/lib.rs")).unwrap();
    fs::write(repo.join("sub/collie.toml"), task("a.rs")).unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["checkout", "-qb", "feat"]);
    fs::write(repo.join("src/lib.rs"), "new\n").unwrap();
    git(&["commit", "-qam", "work"]);
    git(&["worktree", "add", "-q", ".claude/worktrees/x"]);
    let nested = repo.join(".claude/worktrees/x");
    let problem = |path: &str, message: &str| (path.to_owned(), message.to_owned());

    check(&daemon, &nested);
    let its_own = [problem("src/lib.rs", "in x")];
    for dir in [&nested, &nested.join("src")] {
        let (own, own_found) = listed(&daemon, dir, &["--new"]);
        assert_eq!(own_found, its_own, "asked for in {}: {own}", dir.display());
        assert_eq!(own["totals"]["warning"], 1_i32, "{own}");
    }
    let (reply, found) = listed(&daemon, &repo, &[]);
    assert_eq!(found, [], "the nested worktree's problem isn't the repo's: {reply}");
    assert_eq!(
        (&reply["totals"]["warning"], &reply["new_totals"]["warning"]),
        (&0_i32.into(), &0_i32.into()),
        "nor counted: {reply}"
    );
    assert_eq!(reply["base"]["builds"], json!({}), "nor compared with the base branch");
    assert_eq!(listed(&daemon, &repo, &["--new"]).1, [], "nor new");

    check(&daemon, &repo);
    check(&daemon, &repo.join("sub"));
    assert_eq!(
        listed(&daemon, &repo, &[]).1,
        [
            problem("src/lib.rs", "in problems-nested"),
            problem("sub/a.rs", "in sub")
        ],
        "the repo's own, also a subfolder's"
    );
    assert_eq!(
        listed(&daemon, &nested, &[]).1,
        its_own,
        "and none of the repo's in the worktree"
    );

    // A run that stored no worktree goes by its folder.
    let history = daemon.0.join("history.jsonl");
    let runs: Vec<String> = fs::read_to_string(&history)
        .unwrap()
        .lines()
        .map(|line| {
            let mut run: Value = serde_json::from_str(line).unwrap();
            drop(run.as_object_mut().unwrap().remove("worktree"));
            run.to_string()
        })
        .collect();
    fs::write(&history, runs.join("\n")).unwrap();
    assert_eq!(listed(&daemon, &repo, &[]).1.len(), 3, "the nested one's too");
    drop(daemon);
}

#[test]
fn a_folder_with_a_bare_repo_lists_none_of_its_worktrees_problems() {
    let daemon = Daemon::new("problems-bare");
    let folder = daemon.0.join("bare");
    let main = folder.join("main");
    fs::create_dir_all(&folder).unwrap();
    git_in(&folder, &["init", "-q", "seed", "-b", "main"]);
    let seed = folder.join("seed");
    fs::write(seed.join("a.rs"), "x\n").unwrap();
    let task = "[tasks.check]\ncmd = \"echo 'a.rs:1:1: warning: unused'\"\n";
    fs::write(seed.join("collie.toml"), task).unwrap();
    git_in(&seed, &["add", "."]);
    git_in(&seed, &["commit", "-qm", "base"]);
    git_in(&folder, &["clone", "-q", "--bare", "seed", ".bare"]);
    fs::write(folder.join(".git"), "gitdir: ./.bare\n").unwrap();
    git_in(&folder, &["worktree", "add", "-q", "main", "main"]);

    check(&daemon, &main);
    assert_eq!(listed(&daemon, &main, &[]).1, [("a.rs".to_owned(), "unused".to_owned())]);
    let (reply, found) = listed(&daemon, &folder, &[]);
    assert_eq!(found, [], "the worktree's problem isn't the folder's: {reply}");
    assert_eq!(reply["base"]["builds"], json!({}), "nor compared with the base branch");
    drop(daemon);
}

#[test]
fn outside_git_the_problems_of_the_folders_below_are_listed_by_their_path_from_here() {
    let daemon = Daemon::new("problems-plain");
    let plain = daemon.0.join("plain");
    let sub = plain.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("a.rs"), "x\n").unwrap();
    let task = "[tasks.check]\ncmd = \"echo 'a.rs:1:1: warning: unused'\"\n";
    fs::write(sub.join("collie.toml"), task).unwrap();
    // The daemon, started by the first call, finds no repo above the state dir: without the
    // ceiling it would find collie's own.
    let started = daemon
        .cmd("t:p1", &["run", "check", "--wait"])
        .current_dir(&sub)
        .env("GIT_CEILING_DIRECTORIES", fs::canonicalize(&daemon.0).unwrap())
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    let (from_sub, from_plain) = (listed(&daemon, &sub, &[]).1, listed(&daemon, &plain, &[]).1);
    drop(daemon);
    assert_eq!(from_sub, [("a.rs".to_owned(), "unused".to_owned())]);
    assert_eq!(from_plain, [("sub/a.rs".to_owned(), "unused".to_owned())]);
}
