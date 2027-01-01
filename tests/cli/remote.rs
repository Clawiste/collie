use crate::harness::{Daemon, lines, until, work_repo};
use crate::update::{alive, build, kill, pid_of, update};
use crate::update_wait::waiting_update;
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

fn status(daemon: &Daemon) -> Value {
    daemon.collie("t:p0", &["status"]).1
}

/// `target`'s newest process in a `status`, or null.
fn proc_of(status: &Value, target: &str) -> Value {
    status["processes"]
        .as_array()
        .and_then(|ps| ps.iter().rfind(|proc| proc["target"] == target))
        .cloned()
        .unwrap_or_default()
}

/// A "laptop" daemon A and a "mini" daemon B on this machine, one build slot each; A's `[remote]`
/// is B, with `<A>/work` here being `<B>/mirror` there. A's git never sees the checkout these dirs
/// lie in, so `<A>/work` is in none. Each looks for tools in its own `bin` first (`stall`). Returns
/// once A has read B's slots.
fn pair(name: &str) -> (Daemon, Daemon) {
    let laptop = Daemon::new(&format!("{name}-a"));
    let mini = Daemon::beside(&format!("{name}-b"));
    fs::write(mini.0.join("config.toml"), "[builds]\nmax = 1\n").unwrap();
    let sock = mini.0.join("collie.sock");
    // A daemon sees real paths; the socket keeps the short link a deep checkout needs.
    let work = fs::canonicalize(&laptop.0).unwrap().join("work");
    let mirror = fs::canonicalize(&mini.0).unwrap().join("mirror");
    let cfg = format!(
        "[builds]\nmax = 1\n\n\
        [remote]\nsocket = {sock:?}\n\n\
        [remote.paths]\n{work:?} = {mirror:?}\n"
    );
    fs::write(laptop.0.join("config.toml"), cfg).unwrap();
    let path = |daemon: &Daemon| {
        format!("{}:{}", daemon.0.join("bin").display(), env::var("PATH").unwrap())
    };
    let there = mini.cmd("t:b", &["status"]).env("PATH", path(&mini)).output().unwrap();
    assert!(there.status.success(), "B starts: {there:?}");
    let started = laptop
        .cmd("t:p0", &["status"])
        .env("PATH", path(&laptop))
        .env("GIT_CEILING_DIRECTORIES", fs::canonicalize(&laptop.0).unwrap())
        .output();
    assert!(started.unwrap().status.success(), "A starts");
    until("A reads B's slots", || {
        let reading = &status(&laptop)["builds"]["remote"];
        reading["error"].is_null() && reading["cap"] == 1_i32
    });
    (laptop, mini)
}

/// From now on `daemon`'s calls of `tool` whose arguments match the shell pattern `args` wait until
/// its `stall` file is deleted, a minute at most; `stalled` then exists there.
fn stall(daemon: &Daemon, tool: &str, args: &str) {
    let (bin, dir) = (daemon.0.join("bin"), daemon.0.display());
    fs::create_dir_all(&bin).unwrap();
    fs::write(daemon.0.join("stall"), "").unwrap();
    let script = format!(
        "#!/bin/sh\nPATH=${{PATH#*:}}\ncase \"$*\" in {args})\n\
        for _ in $(seq 600); do\n\
        [ -e '{dir}/stall' ] || break; : > '{dir}/stalled'; sleep 0.1\n\
        done\n\
        esac\nexec {tool} \"$@\"\n"
    );
    let shim = bin.join(tool);
    fs::write(&shim, script).unwrap();
    fs::set_permissions(shim, Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_run_without_a_slot_here_runs_on_the_remote_and_reports_back() {
    let (laptop, mini) = pair("offload");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    let (ok, reply) = run(&["exec", "--name", "hold", "--", "sleep", "600"]);
    assert!(ok, "{reply}");
    // The remote's own state dir: the forwarded env drops this machine's.
    let (offloaded_ok, offloaded) = run(&[
        "exec",
        "--name",
        "test-x",
        "--",
        "sh",
        "-c",
        "pwd; echo \"$COLLIE_STATE_DIR\"",
    ]);
    assert!(offloaded_ok, "{offloaded}");
    assert_eq!(offloaded["remote"]["name"], "remote", "{offloaded}");
    let rid = offloaded["remote"]["id"].as_str().expect("a remote process id").to_owned();
    let (ended_ok, ended) = run(&["wait", "--until", "exited", "--timeout", "20000", "test-x"]);
    assert_eq!(
        (ended_ok, &ended["state"], &ended["code"]),
        (true, &"exited".into(), &0_i32.into()),
        "{ended}"
    );
    let there = &mini.collie("t:p0", &["history", "--all", "test-x"]).1["runs"][0];
    let copy = fs::canonicalize(mini.0.join("mirror/proj")).unwrap();
    assert_eq!(
        (&there["id"], &there["dir"]),
        (&rid.as_str().into(), &copy.to_str().unwrap().into()),
        "{there}"
    );
    assert!(
        there["holder"].as_str().unwrap().starts_with("t:p1@"),
        "held by A's holder at A's host: {there}"
    );
    let out = lines(&laptop, ended["id"].as_str().unwrap());
    assert!(
        out.contains(&repo.display().to_string()),
        "B's path mapped back to A's: {out:?}"
    );
    assert!(out.contains(&mini.0.display().to_string()), "it ran on B: {out:?}");
    let (_, history) = run(&["history", "test-x"]);
    assert_eq!(history["runs"][0]["remote"]["id"], rid.as_str(), "{history}");
    let common = repo.join(".git");
    assert_eq!(history["runs"][0]["repo"], common.to_str().unwrap(), "A's repo, not B's copy");

    // Live: A shows B's slot taken; a stop here stops it there.
    let (live_ok, live) = run(&["exec", "--name", "test-z", "--", "sleep", "600"]);
    assert!(live_ok && live["remote"]["id"].is_string(), "{live}");
    until("B runs test-z", || proc_of(&status(&mini), "test-z")["state"] == "running");
    until("A sees B's slot taken", || {
        status(&laptop)["builds"]["remote"]["running"] == 1_i32
    });
    assert!(run(&["stop", "test-z"]).0);
    until("B stopped test-z", || proc_of(&status(&mini), "test-z").is_null());
    until("A sees B's slot free", || {
        status(&laptop)["builds"]["remote"]["running"] == 0_i32
    });

    // --local waits here although B is free; --remote goes there although a slot here is free.
    let (local_ok, local) = run(&["exec", "--local", "--name", "test-l", "--", "true"]);
    assert!(local_ok && local["remote"].is_null(), "{local}");
    until("test-l queues here", || {
        proc_of(&status(&laptop), "test-l")["awaits_slot"] == true
    });
    assert!(run(&["stop", "hold"]).0);
    let (local_ended_ok, local_ended) =
        run(&["wait", "--until", "exited", "--timeout", "15000", "test-l"]);
    assert!(local_ended_ok && local_ended["remote"].is_null(), "{local_ended}");
    let (anything_ok, anything) = run(&["exec", "--remote", "--name", "anything", "--", "true"]);
    assert!(anything_ok && anything["remote"]["id"].is_string(), "{anything}");
}

#[test]
fn an_offloaded_cargo_test_reports_its_tests_here_unless_kept_here() {
    let (laptop, _b) = pair("offload-tests");
    let repo = work_repo(&laptop, "cargo", Some("cargo-tests"));
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "300"]).0);
    let (ok, reply) = run(&["run", "cargo test"]);
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    let (ended_ok, ended) = run(&[
        "wait",
        "--until",
        "exited",
        "--timeout",
        "180000",
        "cargo test",
    ]);
    assert!(ended_ok, "{ended}");
    let totals = &ended["tests"];
    assert_eq!(
        (&totals["passed"], &totals["failed"], &totals["skipped"]),
        (&1_i32.into(), &1_i32.into(), &1_i32.into()),
        "{ended}"
    );
    let (tests_ok, tests) = run(&["tests", "cargo test"]);
    assert!(tests_ok, "{tests}");
    assert_eq!(tests["tests"].as_array().map(Vec::len), Some(3), "{tests}");
    fs::write(repo.join("collie.toml"), "[targets.\"cargo test\"]\noffload = false\n").unwrap();
    let (kept_ok, kept) = run(&["run", "cargo test"]);
    assert!(kept_ok && kept["remote"].is_null(), "{kept}");
    until("it queues here", || {
        proc_of(&status(&laptop), "cargo test")["awaits_slot"] == true
    });
}

#[test]
fn a_queued_process_moves_to_the_remote_once_it_frees_up() {
    let (laptop, mini) = pair("reroute");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    let (ok, reply) = mini.collie_in(&mini.0, &["exec", "--name", "busy", "--", "sleep", "600"]);
    assert!(ok, "{reply}");
    until("A sees B busy", || status(&laptop)["builds"]["remote"]["running"] == 1_i32);
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "600"]).0);
    let (test_y_ok, test_y) = run(&[
        "exec",
        "--name",
        "test-y",
        "--",
        "sh",
        "-c",
        "echo \"$COLLIE_STATE_DIR\"",
    ]);
    assert!(
        test_y_ok && test_y["remote"].is_null(),
        "B is busy too: it queues here: {test_y}"
    );
    until("test-y queues here", || {
        proc_of(&status(&laptop), "test-y")["awaits_slot"] == true
    });
    assert!(mini.collie_in(&mini.0, &["stop", "busy"]).0);
    let (ended_ok, ended) = run(&["wait", "--until", "exited", "--timeout", "20000", "test-y"]);
    assert_eq!((ended_ok, &ended["state"]), (true, &"exited".into()), "{ended}");
    assert!(ended["remote"]["id"].is_string(), "{ended}");
    let out = lines(&laptop, ended["id"].as_str().unwrap());
    let at = out
        .iter()
        .position(|line| line.starts_with("collie: moved to remote"))
        .unwrap_or_else(|| panic!("a moved record: {out:?}"));
    assert!(out[at..].contains(&mini.0.display().to_string()), "it ran on B: {out:?}");
    assert!(!out.contains(&laptop.0.display().to_string()), "and never here: {out:?}");
}

#[test]
fn an_exec_of_any_name_goes_to_the_remote_and_a_task_only_when_it_says_so() {
    let (laptop, _mini) = pair("by-request");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    let goes = |args: &[&str]| {
        let (ok, reply) = run(args);
        assert!(ok, "{args:?}: {reply}");
        let target = reply["target"].as_str().unwrap();
        if reply["remote"].is_null() {
            drop(run(&["stop", target]));
            return false;
        }
        assert!(run(&["wait", "--until", "exited", "--timeout", "20000", target]).0);
        until("B's slot is free", || status(&laptop)["builds"]["remote"]["running"] == 0_i32);
        true
    };
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "300"]).0);
    assert!(goes(&["exec", "--", "true"]), "an exec without a name");
    assert!(goes(&["exec", "--name", "anything", "--", "true"]), "an exec of any name");
    let config = repo.join("collie.toml");
    fs::write(&config, "[tasks.test]\ncmd = \"true\"\n").unwrap();
    assert!(!goes(&["run", "test"]), "a task named test stays");
    fs::write(&config, "[tasks.test]\ncmd = \"true\"\noffload = true\n").unwrap();
    assert!(goes(&["run", "test"]), "a task with offload = true");

    fs::write(&config, "offload = false\n").unwrap();
    assert!(!goes(&["exec", "--name", "anything", "--", "true"]), "the project's switch");
    assert!(goes(&["exec", "--remote", "--name", "anything", "--", "true"]), "--remote wins");
    fs::write(&config, "offload = \n").unwrap();
    let (ok, reply) = run(&["exec", "--name", "broken", "--", "true"]);
    assert!(ok && reply["remote"].is_null(), "a broken collie.toml fails no exec: {reply}");
    let out = lines(&laptop, reply["id"].as_str().unwrap());
    assert!(out.iter().any(|line| line.starts_with("collie: stays here: ")), "{out:?}");

    let cargo = work_repo(&laptop, "cargo", Some("cargo-tests"));
    let switch = "offload = false\n";
    fs::write(cargo.join("collie.toml"), switch).unwrap();
    let (kept_ok, kept) = laptop.collie_in(&cargo, &["run", "cargo test"]);
    assert!(kept_ok && kept["remote"].is_null(), "the switch covers test targets: {kept}");
    let own = format!("{switch}\n[targets.\"cargo test\"]\noffload = true\n");
    fs::write(cargo.join("collie.toml"), own).unwrap();
    let (sent_ok, sent) = laptop.collie_in(&cargo, &["run", "cargo test"]);
    assert!(sent_ok && sent["remote"]["id"].is_string(), "its own offload wins: {sent}");
}

#[test]
fn a_run_outside_a_git_checkout_never_goes_to_the_remote() {
    let (laptop, mini) = pair("no-checkout");
    let repo = work_repo(&laptop, "proj", None);
    let parent = repo.parent().unwrap();
    let plain = work_repo(&laptop, "plain", Some("cargo-tests"));
    fs::remove_dir_all(plain.join(".git")).unwrap();
    fs::write(plain.join("collie.toml"), "[tasks.check]\ncmd = \"true\"\noffload = true\n")
        .unwrap();
    assert!(laptop.collie_in(&repo, &["exec", "--name", "hold", "--", "sleep", "300"]).0);

    let exec = ["exec", "--name", "anything", "--", "true"];
    let unflagged: [(&Path, &[&str]); 3] = [
        (parent, &exec),
        (&plain, &["run", "check"]),
        (&plain, &["run", "cargo test"]),
    ];
    for (dir, args) in unflagged {
        let (ok, reply) = laptop.collie_in(dir, args);
        assert!(ok && reply["remote"].is_null(), "{args:?} stays: {reply}");
        let out = lines(&laptop, reply["id"].as_str().unwrap());
        assert!(
            out.iter().any(|line| line.starts_with("collie: stays here: ")
                && line.contains("is in no git checkout")),
            "{args:?} says why: {out:?}"
        );
    }
    let forced: [(&Path, &[&str]); 3] = [
        (parent, &["exec", "--remote", "--name", "forced", "--", "true"]),
        (&plain, &["run", "--remote", "check"]),
        (&plain, &["run", "--remote", "cargo test"]),
    ];
    for (dir, args) in forced {
        let (ok, err) = laptop.collie_in(dir, args);
        assert_eq!((ok, &err["error"]["code"]), (false, &"bad_request".into()), "{args:?}: {err}");
        let message = err["error"]["message"].as_str().unwrap();
        assert!(message.contains("is in no git checkout"), "{args:?}: {err}");
    }
    assert!(!mini.0.join("mirror").exists(), "nothing was copied");

    let (ok, reply) = laptop.collie_in(&repo, &exec);
    assert!(ok && reply["remote"]["id"].is_string(), "inside the checkout it goes: {reply}");
    assert!(!mini.0.join("mirror/plain").exists(), "with its checkout alone");
}

#[test]
fn a_daemon_started_from_a_git_hook_still_reads_each_runs_own_repo() {
    let (laptop, mini) = pair("git-hook");
    let hooked = work_repo(&laptop, "hooked", None);
    let repo = work_repo(&laptop, "proj", None);
    fs::create_dir_all(repo.join(".git/info")).unwrap();
    fs::write(repo.join(".git/info/exclude"), "secret\n").unwrap();
    fs::write(repo.join("secret"), "").unwrap();
    fs::write(repo.join("plain"), "").unwrap();
    let (stopped, reply) = laptop.collie("t:p0", &["daemon", "stop"]);
    assert!(stopped, "{reply}");
    // What git sets for a hook of `hooked`, here for the command that starts the daemon.
    let started = laptop
        .cmd("t:p0", &["status"])
        .env("GIT_DIR", hooked.join(".git"))
        .env("GIT_INDEX_FILE", hooked.join(".git/index"))
        .output();
    assert!(started.unwrap().status.success(), "A starts");
    let (ok, run) = laptop.collie_in(&repo, &["exec", "--remote", "--wait", "--", "true"]);
    assert!(ok, "{run}");
    let copy = mini.0.join("mirror/proj");
    let copied = (copy.join("plain").exists(), copy.join("secret").exists());
    drop((laptop, mini));
    assert_eq!(copied, (true, false), "an ignored file never leaves this machine");
}

#[test]
fn files_a_run_changed_on_the_remote_are_named_in_its_log_and_verdict() {
    let (laptop, mini) = pair("lost-files");
    let repo = work_repo(&laptop, "proj", None);
    fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    fs::write(repo.join("old.txt"), "old").unwrap();
    let run = |name: &str, script: &str| {
        let args = [
            "exec", "--remote", "--wait", "--name", name, "--", "sh", "-c", script,
        ];
        let out = laptop.cmd("t:p1", &args).current_dir(&repo).output().unwrap();
        let ended: Value = serde_json::from_slice(&out.stdout).unwrap();
        let log = lines(&laptop, ended["id"].as_str().unwrap());
        let said = log.into_iter().filter(|line| line.contains("changed")).collect::<Vec<_>>();
        (ended, said)
    };
    let sentence = "changed 2 files on remote, not copied back; rerun with --local: new.txt, \
        old.txt";
    let (writer, writer_said) = run("gen", "echo new > new.txt; rm old.txt; echo done");
    assert_eq!(
        writer["not_copied_back"],
        json!({"count": 2_i32, "files": ["new.txt", "old.txt"], "with": []}),
        "{writer}"
    );
    assert_eq!((&writer["state"], &writer["code"]), (&"exited".into(), &0_i32.into()));
    assert_eq!(writer_said, [format!("collie: {sentence}")]);
    let (failed, failed_said) = run("gen", "echo new > new.txt; rm old.txt; exit 3");
    assert_eq!((&failed["state"], &failed["code"]), (&"crashed".into(), &3_i32.into()));
    assert_eq!(failed_said.len(), 1, "the sync's own changes aren't its: {failed_said:?}");

    for (script, why) in [
        ("cat old.txt", "changes nothing"),
        ("mkdir -p target; echo x > target/out", "writes only ignored files"),
        ("touch old.txt", "touches a file"),
    ] {
        let (quiet, quiet_said) = run("quiet", script);
        assert!(quiet["not_copied_back"].is_null(), "a run that {why}: {quiet}");
        assert_eq!(quiet_said, [""; 0], "a run that {why}");
    }

    let (ok, reply) = laptop.collie_in(
        &repo,
        &[
            "exec",
            "--remote",
            "--name",
            "slow",
            "--",
            "sh",
            "-c",
            "until [ -e target/go ]; do sleep 0.1; done",
        ],
    );
    assert!(ok, "{reply}");
    fs::write(repo.join("old.txt"), "edited here").unwrap();
    fs::create_dir_all(mini.0.join("mirror/proj/target")).unwrap();
    fs::write(mini.0.join("mirror/proj/target/go"), "").unwrap();
    let (slow_ok, slow) =
        laptop.collie_in(&repo, &["wait", "--until", "exited", "--timeout", "20000", "slow"]);
    assert!(slow_ok && slow["not_copied_back"].is_null(), "{slow}");

    let json_cmd = laptop.cmd(
        "t:p1",
        &[
            "exec",
            "--remote",
            "--wait",
            "--name",
            "gen",
            "--",
            "sh",
            "-c",
            "echo x > new.txt",
        ],
    );
    let mut plain = Command::new(json_cmd.get_program());
    _ = plain
        .args(json_cmd.get_args().filter(|arg| *arg != "--json"))
        .current_dir(&repo);
    for (key, value) in json_cmd.get_envs() {
        _ = match value {
            Some(set) => plain.env(key, set),
            None => plain.env_remove(key),
        };
    }
    let out = plain.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let verdict: Vec<&str> = text.lines().collect();
    assert!(verdict[0].starts_with("gen: ok"), "{text}");
    assert_eq!(
        verdict[1],
        "  changed 1 file on remote, not copied back; rerun with --local: new.txt"
    );
}

#[test]
fn a_test_target_that_writes_a_project_file_on_the_remote_says_so() {
    let (laptop, _mini) = pair("lost-tests");
    let repo = work_repo(&laptop, "cargo", Some("cargo-tests"));
    fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    let test = "#[test]\nfn writes() { std::fs::write(\"made.txt\", \"x\").unwrap(); }\n";
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("tests/writes.rs"), test).unwrap();
    let (ok, reply) = laptop.collie_in(&repo, &["run", "--remote", "cargo test"]);
    assert!(ok, "{reply}");
    let (ended_ok, ended) = laptop.collie_in(
        &repo,
        &[
            "wait",
            "--until",
            "exited",
            "--timeout",
            "180000",
            "cargo test",
        ],
    );
    assert!(ended_ok, "{ended}");
    assert_eq!(ended["not_copied_back"]["files"], json!(["made.txt"]), "{ended}");
}

#[test]
fn runs_that_share_a_copy_are_never_blamed_for_each_others_files() {
    let (laptop, mini) = pair("overlap");
    fs::write(mini.0.join("config.toml"), "[builds]\nmax = 2\n").unwrap();
    let repo = work_repo(&laptop, "proj", None);
    fs::write(repo.join(".gitignore"), "go/\n").unwrap();
    let copy = mini.0.join("mirror/proj");
    let start = |name: &str, script: &str| {
        let wait = format!("until [ -e go/{name} ]; do sleep 0.1; done; {script}");
        let args = ["exec", "--remote", "--name", name, "--", "sh", "-c", &wait];
        let (ok, reply) = laptop.collie_in(&repo, &args);
        assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    };
    let end = |name: &str| {
        fs::create_dir_all(copy.join("go")).unwrap();
        fs::write(copy.join("go").join(name), "").unwrap();
        let args = ["wait", "--until", "exited", "--timeout", "20000", name];
        let (ok, ended) = laptop.collie_in(&repo, &args);
        assert!(ok, "{ended}");
        ended["not_copied_back"].clone()
    };
    start("first", "echo x > by-first.txt");
    fs::write(repo.join("synced.txt"), "from here").unwrap();
    start("second", "true");
    let first = end("first");
    assert_eq!(
        first,
        json!({"count": 1_i32, "files": ["by-first.txt"], "with": ["second"]}),
        "it can't be told which one wrote it"
    );
    let second = end("second");
    assert_eq!(second["with"], json!(["first"]), "both say so: {second}");
    assert_eq!(second["files"], json!(["by-first.txt"]), "{second}");

    start("third", "true");
    start("fourth", "echo x > later.txt");
    assert!(end("third").is_null(), "an overlap in which nothing was written");
    assert_eq!(
        end("fourth"),
        json!({"count": 1_i32, "files": ["later.txt"], "with": []}),
        "written once it was alone"
    );

    start("fifth", "echo x > early.txt; until [ -e go/end ]; do sleep 0.1; done");
    fs::write(copy.join("go/fifth"), "").unwrap();
    until("the fifth has written its file", || copy.join("early.txt").exists());
    start("sixth", "true");
    assert!(!copy.join("early.txt").exists(), "the sixth's sync deleted it");
    fs::write(copy.join("go/end"), "").unwrap();
    assert_eq!(
        end("fifth"),
        json!({"count": 1_i32, "files": ["early.txt"], "with": []}),
        "credited before that sync, when it was alone"
    );
    assert!(end("sixth").is_null(), "nor is a sync's own change anyone's");
}

#[test]
fn a_restarted_run_is_never_blamed_alone_for_what_the_old_one_still_wrote() {
    let (laptop, mini) = pair("restarted");
    let repo = work_repo(&laptop, "proj", None);
    fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    let start = |script: &str| {
        let args = [
            "exec", "--remote", "--name", "gen", "--", "sh", "-c", script,
        ];
        let (ok, reply) = laptop.collie_in(&repo, &args);
        assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
        reply["id"].as_str().unwrap().to_owned()
    };
    let old = start(
        "trap 'until [ -e target/go ]; do sleep 0.1; done; echo x > late.txt; exit 0' TERM; \
        echo ready; while :; do sleep 0.1; done",
    );
    until("the old run is ready", || lines(&laptop, &old).contains(&"ready".to_owned()));
    drop(start("true"));
    let copy = mini.0.join("mirror/proj");
    fs::create_dir_all(copy.join("target")).unwrap();
    fs::write(copy.join("target/go"), "").unwrap();
    let args = ["wait", "--until", "exited", "--timeout", "20000", "gen"];
    let (ok, ended) = laptop.collie_in(&repo, &args);
    assert!(ok, "{ended}");
    assert!(
        copy.join("late.txt").exists(),
        "the old run was killed before it wrote late.txt: this machine took over 3 s to restart it"
    );
    let lost = &ended["not_copied_back"];
    assert_eq!(lost["files"], json!(["late.txt"]), "what the old run wrote late: {ended}");
    assert_eq!(lost["with"], json!(["gen"]), "shared with the old run: {ended}");
}

#[test]
fn an_update_waits_until_a_run_stopped_here_has_ended_on_the_remote() {
    let (laptop, mini) = pair("stop-update");
    let repo = work_repo(&laptop, "proj", None);
    let script = "trap 'sleep 1; exit 0' TERM; echo ready; while :; do sleep 0.1; done";
    let args = [
        "exec", "--remote", "--name", "slow-end", "--", "sh", "-c", script,
    ];
    let (ok, reply) = laptop.collie_in(&repo, &args);
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    let id = reply["id"].as_str().unwrap();
    until("the run is ready", || lines(&laptop, id).contains(&"ready".to_owned()));
    let pid = proc_of(&status(&mini), "slow-end")["pid"].to_string();
    assert!(alive(&pid), "it runs on the remote as {pid}");
    let newer = build(&laptop, "second", 60);
    let (stopped, stop) = laptop.collie_in(&repo, &["stop", "slow-end"]);
    assert!(stopped, "{stop}");
    let (updated, swap) = update(&laptop, &newer);
    assert!(updated, "{swap}");
    assert!(
        !alive(&pid),
        "the update went ahead while the stopped run could still write there"
    );
}

#[test]
fn an_update_waits_for_a_run_stopped_while_it_moves_to_the_remote() {
    let (laptop, mini) = pair("stop-moving");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    let newer = build(&laptop, "second", 60);
    assert!(run(&["exec", "--local", "--name", "hold", "--", "sleep", "600"]).0);
    assert!(mini.collie_in(&repo, &["exec", "--name", "busy", "--", "sleep", "600"]).0);
    let busy = pid_of(&mini, "busy");
    until("A sees B's slot taken", || {
        status(&laptop)["builds"]["remote"]["running"] == 1_i32
    });
    let (ok, reply) = run(&["exec", "--name", "late", "--", "sleep", "600"]);
    assert!(ok && reply["remote"].is_null(), "it waits here at first: {reply}");
    // B looks up the branch after it took the request, before it answers.
    stall(&mini, "git", "*\"branch --show-current\"");
    kill("-KILL", &busy);
    until("B is starting the run", || mini.0.join("stalled").exists());
    assert!(run(&["stop", "late"]).0 && run(&["stop", "hold"]).0);
    until("A runs nothing", || status(&laptop)["processes"] == json!([]));
    let updating = waiting_update(&laptop, &newer, &[]);
    fs::remove_file(mini.0.join("stall")).unwrap();
    let done = updating.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");
    let there = proc_of(&status(&mini), "late");
    assert!(there.is_null(), "stopped there before the update went ahead: {there}");
    let past = &mini.collie("t:p0", &["history", "--all", "late"]).1["runs"][0];
    assert_eq!(past["state"], "stopped", "it did start there: {past}");
}

#[test]
fn a_remote_that_begins_to_hold_runs_during_the_sync_gets_none() {
    let (laptop, mini) = pair("hold-late");
    let repo = work_repo(&laptop, "proj", None);
    let newer = build(&mini, "second", 60);
    let hold = ["exec", "--local", "--name", "hold", "--", "sleep", "600"];
    assert!(laptop.collie_in(&repo, &hold).0);
    stall(&laptop, "rsync", "*");
    let send = |name: &str, args: &[&str]| {
        let child = laptop
            .cmd("t:p1", args)
            .current_dir(&repo)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        until("it is on its way", || {
            proc_of(&status(&laptop), name)["remote"]["name"] == "remote"
        });
        child
    };
    let mut free = send("free", &["exec", "--name", "free", "--", "true"]);
    let mut bound = send("bound", &["exec", "--remote", "--name", "bound", "--", "true"]);
    assert!(mini.collie_in(&repo, &["exec", "--name", "busy", "--", "sleep", "600"]).0);
    let updating = waiting_update(&mini, &newer, &[]);
    fs::remove_file(laptop.0.join("stall")).unwrap();
    until("both are answered while B still holds runs", || {
        free.try_wait().unwrap().is_some() && bound.try_wait().unwrap().is_some()
    });
    let here = free.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&here.stdout).unwrap();
    assert!(here.status.success() && reply["remote"].is_null(), "it stays here: {reply}");
    let log = lines(&laptop, reply["id"].as_str().unwrap());
    let why = "collie: couldn't run on remote: remote: its daemon holds new runs until a `collie \
        daemon update` is over; runs here";
    assert!(log.contains(&why.to_owned()), "{log:?}");
    let refused = bound.wait_with_output().unwrap();
    let err: Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(
        (refused.status.success(), &err["error"]["code"]),
        (false, &"unavailable".into()),
        "{err}"
    );
    kill("-INT", &updating.id().to_string());
    drop(updating.wait_with_output().unwrap());
}

#[test]
fn a_check_that_fails_changes_neither_the_run_nor_its_exit_code() {
    let (laptop, mini) = pair("unchecked");
    let repo = work_repo(&laptop, "proj", None);
    fs::write(mini.0.join("copies"), "a file where the checks keep their dirs").unwrap();
    let script = "echo x > new.txt; exit 3";
    let args = [
        "exec", "--remote", "--wait", "--name", "gen", "--", "sh", "-c", script,
    ];
    let out = laptop.cmd("t:p1", &args).current_dir(&repo).output().unwrap();
    let ended: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(ended["remote"]["id"].is_string(), "it ran there: {ended}");
    assert_eq!((&ended["state"], &ended["code"]), (&"crashed".into(), &3_i32.into()));
    assert!(ended["not_copied_back"].is_null(), "{ended}");
    let log = lines(&laptop, ended["id"].as_str().unwrap());
    assert!(
        log.contains(&"collie: couldn't check for changed files on remote".to_owned()),
        "{log:?}"
    );
}

#[test]
fn a_build_held_for_a_busy_machine_goes_to_the_remote() {
    let (laptop, _mini) = pair("held-away");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    let config = laptop.0.join("config.toml");
    let cfg = fs::read_to_string(&config).unwrap();
    // Any load at all is over 0%.
    fs::write(&config, cfg.replace("max = 1", "max = 2\nmachine_cpu = 0")).unwrap();
    // A raised `max` lifts the cap only after 30 s of calm, a new daemon starts at it.
    assert!(run(&["daemon", "stop"]).0);
    until("A counts as short of CPU", || {
        let builds = &status(&laptop)["builds"];
        builds["cap"] == 2_i32
            && builds["short_of"].as_str().is_some_and(|what| what.starts_with("CPU"))
    });
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "600"]).0);
    until("hold runs here", || {
        status(&laptop)["builds"]["running"].as_array().map_or(0, Vec::len) == 1
    });
    let (ok, away) = run(&["exec", "--name", "test-h", "--", "true"]);
    assert!(ok && away["remote"]["id"].is_string(), "1 of 2 slots here taken: {away}");
    let out = lines(&laptop, away["id"].as_str().unwrap());
    assert!(
        out.iter()
            .any(|line| line.starts_with("collie: runs on remote (this machine is short of CPU")),
        "{out:?}"
    );
}

#[test]
fn without_the_remote_runs_stay_here_and_say_why() {
    let (laptop, mini) = pair("fallback");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    assert!(mini.collie("t:p0", &["daemon", "stop"]).0);
    until("A notices B is gone", || {
        status(&laptop)["builds"]["remote"]["error"]
            .as_str()
            .is_some_and(|err| err.starts_with("unreachable"))
    });
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "600"]).0);
    let (ok, reply) = run(&["exec", "--name", "test-f", "--", "true"]);
    assert!(ok && reply["remote"].is_null(), "{reply}");
    until("test-f queues here", || {
        proc_of(&status(&laptop), "test-f")["awaits_slot"] == true
    });
    let id = reply["id"].as_str().unwrap();
    assert!(
        lines(&laptop, id)
            .iter()
            .any(|line| line.contains("takes no work now (unreachable")),
        "{:?}",
        lines(&laptop, id)
    );
    let (err_ok, err) = run(&["exec", "--remote", "--name", "test-g", "--", "true"]);
    assert_eq!((err_ok, &err["error"]["code"]), (false, &"unavailable".into()), "{err}");
}

#[test]
fn a_run_the_remote_refuses_runs_here_with_the_reason() {
    let (laptop, mini) = pair("refused");
    let repo = work_repo(&laptop, "proj", None);
    let run = |args: &[&str]| laptop.collie_in(&repo, args);
    // Someone's own files where the copy would go: no copy of collie's, so it never syncs over
    // them.
    let theirs = mini.0.join("mirror/proj");
    fs::create_dir_all(&theirs).unwrap();
    fs::write(theirs.join("notes.txt"), "mine").unwrap();
    assert!(run(&["exec", "--name", "hold", "--", "sleep", "600"]).0);
    let (ok, reply) = run(&["exec", "--name", "test-r", "--", "true"]);
    assert!(ok && reply["remote"].is_null(), "{reply}");
    let out = lines(&laptop, reply["id"].as_str().unwrap());
    assert!(
        out.iter().any(|line| line.starts_with("collie: couldn't run on remote")
            && line.contains("no copy of collie's")
            && line.ends_with("runs here")),
        "{out:?}"
    );
    // It stays here, although B is idle: it doesn't try again every sample.
    until("test-r queues here", || {
        proc_of(&status(&laptop), "test-r")["awaits_slot"] == true
    });
    thread::sleep(Duration::from_secs(6));
    assert!(proc_of(&status(&laptop), "test-r")["remote"].is_null());
    assert!(run(&["stop", "hold"]).0);
    let (ended_ok, ended) = run(&["wait", "--until", "exited", "--timeout", "15000", "test-r"]);
    assert!(ended_ok && ended["code"] == 0_i32 && ended["remote"].is_null(), "{ended}");
    assert_eq!(fs::read_dir(&theirs).unwrap().count(), 1, "their dir is as it was");
}

#[test]
fn stopping_the_daemon_here_stops_its_runs_on_the_remote() {
    let (laptop, mini) = pair("stop-daemon");
    let repo = work_repo(&laptop, "proj", None);
    let (ok, reply) = laptop.collie_in(
        &repo,
        &[
            "exec",
            "--remote",
            "--name",
            "test-long",
            "--",
            "sleep",
            "300",
        ],
    );
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    until("B runs test-long", || {
        proc_of(&status(&mini), "test-long")["state"] == "running"
    });
    assert!(laptop.collie("t:p0", &["daemon", "stop"]).0);
    until("B stopped test-long", || proc_of(&status(&mini), "test-long").is_null());
    let there = &mini.collie("t:p0", &["history", "--all", "test-long"]).1["runs"][0];
    assert_eq!(there["state"], "stopped", "stopped, not ended on its own: {there}");
}

#[test]
fn a_run_stopped_on_the_remote_ends_stopped_here_without_problems() {
    let (laptop, mini) = pair("stopped-there");
    let repo = work_repo(&laptop, "proj", None);
    fs::write(repo.join("collie.toml"), "[tasks.test-long]\ncmd = \"sleep 300\"\n").unwrap();
    let (ok, reply) = laptop.collie_in(&repo, &["run", "--remote", "test-long"]);
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    until("B runs test-long", || {
        proc_of(&status(&mini), "test-long")["state"] == "running"
    });
    assert!(mini.collie_in(&mini.0.join("mirror/proj"), &["stop", "test-long"]).0);
    let (ended_ok, ended) = laptop.collie_in(
        &repo,
        &[
            "wait",
            "--until",
            "exited",
            "--timeout",
            "20000",
            "test-long",
        ],
    );
    assert_eq!(
        (ended_ok, &ended["state"], &ended["problems"]),
        (true, &"stopped".into(), &Value::Null),
        "{ended}"
    );
}

#[test]
fn an_offloaded_run_prepares_on_the_remote_when_a_wildcards_matches_change() {
    use std::fs::File;
    use std::time::UNIX_EPOCH;

    let (laptop, mini) = pair("prepare-away");
    let repo = work_repo(&laptop, "proj", None);
    let add = |module: &str| {
        let dir = repo.join("Projects").join(module);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Project.swift"), "").unwrap();
    };
    add("Cart");
    // It logs the state dir of the daemon that runs it: the forwarded env drops this machine's.
    fs::write(
        repo.join("collie.toml"),
        "[prepare]\ncmd = 'echo \"$COLLIE_STATE_DIR\"'\n\
        watch = [\"Projects/*/Project.swift\", \"Gone.swift\"]\n\
        [tasks.hi]\ncmd = \"true\"\n",
    )
    .unwrap();
    let warning = format!(
        "[prepare] in {}: watch entry \"Gone.swift\" matches nothing",
        repo.join("collie.toml").display()
    );
    let prepares_there = || {
        let args = ["run", "--remote", "hi", "--wait"];
        let out = laptop.cmd("t:p1", &args).current_dir(&repo).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let ended: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(ended["remote"]["id"].is_string(), "it ran on B: {ended}");
        let err: Value = serde_json::from_slice(&out.stderr).expect("one warning on stderr");
        assert_eq!(err["warning"], *warning, "warned here, with A's path");
        let log = lines(&laptop, ended["id"].as_str().unwrap());
        let count = |text: &str| log.iter().filter(|line| *line == text).count();
        assert_eq!(count(&format!("collie: {warning}")), 1, "warned in the log here: {log:?}");
        let there = count(&mini.0.display().to_string());
        let begun = log.iter().filter(|line| line.starts_with("collie: prepare: ")).count();
        assert_eq!(begun, there, "each prepare ran on B: {log:?}");
        there
    };
    assert_eq!(prepares_there(), 1, "never prepared there");
    assert_eq!(prepares_there(), 0, "nothing changed");
    add("Shop");
    let shop = "Projects/Shop/Project.swift";
    File::open(repo.join(shop)).unwrap().set_modified(UNIX_EPOCH).unwrap();
    assert_eq!(prepares_there(), 1, "a new match with an old modification time");
    let copy = mini.0.join("mirror/proj");
    let copied = fs::metadata(copy.join(shop)).unwrap().modified().unwrap();
    assert_eq!(copied, UNIX_EPOCH, "B's copy of the new match is as old as A's");
    assert_eq!(prepares_there(), 0, "nothing changed since the new match");
    fs::remove_dir_all(repo.join("Projects/Cart")).unwrap();
    assert_eq!(prepares_there(), 1, "a removed match");
    assert!(!copy.join("Projects/Cart/Project.swift").exists(), "removed from B's copy too");
    assert!(!laptop.0.join("prepared.json").exists(), "A never prepared");
}

#[test]
fn a_worktree_removed_here_is_deleted_on_the_remote_unless_something_runs_there() {
    let (laptop, mini) = pair("cleanup");
    let (gone, busy) = (work_repo(&laptop, "gone", None), work_repo(&laptop, "busy", None));
    let (ok, reply) =
        laptop.collie_in(&gone, &["exec", "--remote", "--name", "test-a", "--", "true"]);
    assert!(ok && reply["remote"]["id"].is_string(), "{reply}");
    let (waited_ok, waited) =
        laptop.collie_in(&gone, &["wait", "--until", "exited", "--timeout", "20000", "test-a"]);
    assert!(waited_ok, "{waited}");
    let (test_b_ok, test_b) =
        laptop.collie_in(&busy, &["exec", "--remote", "--name", "test-b", "--", "sleep", "600"]);
    assert!(test_b_ok && test_b["remote"]["id"].is_string(), "{test_b}");
    let ledger = || fs::read_to_string(laptop.0.join("remote.json")).unwrap_or_default();
    assert!(
        ledger().contains(gone.to_str().unwrap()) && ledger().contains(busy.to_str().unwrap()),
        "{}",
        ledger()
    );
    assert!(mini.0.join("mirror/gone").is_dir() && mini.0.join("mirror/busy").is_dir());
    fs::remove_dir_all(&gone).unwrap();
    fs::remove_dir_all(&busy).unwrap();
    until("B's copy is deleted", || !mini.0.join("mirror/gone").exists());
    until("the ledger forgets it", || !ledger().contains(gone.to_str().unwrap()));
    // Two samples more: test-b still runs in its copy.
    thread::sleep(Duration::from_secs(11));
    assert!(
        mini.0.join("mirror/busy").is_dir() && ledger().contains(busy.to_str().unwrap()),
        "{}",
        ledger()
    );
}
