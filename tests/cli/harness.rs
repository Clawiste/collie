use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::PoisonError;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;
use std::time::Instant;

/// Each test daemon leases from its own port pool, so two of them would hand out the same port at
/// once.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A daemon with its own state dir and no herdr; stopped on drop.
pub(crate) struct Daemon(pub(crate) PathBuf, Option<MutexGuard<'static, ()>>);

impl Daemon {
    pub(crate) fn new(name: &str) -> Self {
        let turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let mut daemon = Self::beside(name);
        daemon.1 = Some(turn);
        daemon
    }

    /// A second daemon within a test that holds `ONE_AT_A_TIME` already (its first one's).
    pub(crate) fn beside(name: &str) -> Self {
        let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let dir = tmp.join(name);
        // A daemon an earlier, crashed run left here would outlive its deleted dir.
        let stop = || {
            Command::new(env!("CARGO_BIN_EXE_collie"))
                .args(["daemon", "stop"])
                .env("COLLIE_STATE_DIR", &dir)
                .env("HERDR_SOCKET_PATH", dir.join("no-herdr.sock"))
                .env_remove("HERDR_PANE_ID")
                .output()
        };
        drop(stop());
        if fs::rename(dir.join("behind.sock"), dir.join("collie.sock")).is_ok() {
            drop(stop());
        }
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        // Above every test's dir, which some tests list: their work repos never see the repo's own
        // tasks, nor its `offload = false`.
        fs::write(tmp.join("collie.toml"), "offload = true\n").unwrap();
        Self(dir, None)
    }

    /// `collie --json <args>` in the node fixture as herdr pane `holder`.
    pub(crate) fn cmd(&self, holder: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_collie"));
        _ = cmd
            .arg("--json")
            .args(args)
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/node-app"))
            .env("COLLIE_STATE_DIR", &self.0)
            .env("HERDR_SOCKET_PATH", self.0.join("no-herdr.sock"))
            .env("HERDR_PANE_ID", holder)
            .env_remove("HC_TERMINAL_ID")
            .env_remove("COLLIE_RUN")
            // Inside a GitHub Actions job, it would stop the client starting a daemon.
            .env_remove("RUNNER_TRACKING_ID");
        cmd
    }

    pub(crate) fn collie(&self, holder: &str, args: &[&str]) -> (bool, Value) {
        let out = self.cmd(holder, args).output().unwrap();
        let text = if out.status.success() { out.stdout } else { out.stderr };
        (out.status.success(), serde_json::from_slice(&text).unwrap_or(Value::Null))
    }

    /// `collie` as holder `t:p1`, in `dir` rather than the node fixture.
    pub(crate) fn collie_in(&self, dir: &Path, args: &[&str]) -> (bool, Value) {
        let out = self.cmd("t:p1", args).current_dir(dir).output().unwrap();
        let text = if out.status.success() { out.stdout } else { out.stderr };
        (out.status.success(), serde_json::from_slice(&text).unwrap_or(Value::Null))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        drop(self.collie("t:p0", &["daemon", "stop"]));
        drop(self.1.take());
    }
}

/// The log lines of `target`'s latest process (`logs --json` prints a record per line, then the
/// cursor).
pub(crate) fn lines(daemon: &Daemon, target: &str) -> Vec<String> {
    let out = daemon.cmd("t:p1", &["logs", target]).output().unwrap();
    let recs = out
        .stdout
        .split(|&byte| byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok());
    recs.filter_map(|record| record["line"].as_str().map(String::from)).collect()
}

/// How long a test waits for what should come: on a busy Mac, one `ps` of the daemon can take half
/// a minute.
pub(crate) const PATIENCE: Duration = Duration::from_mins(2);

pub(crate) fn until(what: &str, mut done: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !done() {
        assert!(t0.elapsed() < PATIENCE, "timed out waiting until {what}");
        thread::sleep(Duration::from_millis(200));
    }
}

/// `git` apart from any repo the test run inherited, as a hook's `GIT_DIR`.
pub(crate) fn own_git() -> Command {
    let vars = Command::new("git").args(["rev-parse", "--local-env-vars"]).output().unwrap();
    assert!(vars.status.success(), "git lists its repo variables");
    let mut git = Command::new("git");
    for var in String::from_utf8(vars.stdout).unwrap().lines() {
        _ = git.env_remove(var);
    }
    git
}

/// `<A>/work/<name>`, a git repo of its own (a worktree is synced from its git root), with
/// `fixture`'s files. Its global excludes file is empty, not this machine's.
pub(crate) fn work_repo(daemon: &Daemon, name: &str, fixture: Option<&str>) -> PathBuf {
    let dir = daemon.0.join("work").join(name);
    fs::create_dir_all(&dir).unwrap();
    if let Some(fixture_name) = fixture {
        let src = format!("{}/tests/fixtures/{fixture_name}/.", env!("CARGO_MANIFEST_DIR"));
        assert!(Command::new("cp").args(["-R", &src]).arg(&dir).status().unwrap().success());
    }
    for args in [
        &["init", "-q"][..],
        &[
            "config",
            "--file",
            ".git/config",
            "core.excludesFile",
            "/dev/null",
        ],
    ] {
        let git = own_git()
            .args(args)
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status();
        assert!(git.unwrap().success());
    }
    fs::canonicalize(dir).unwrap()
}
