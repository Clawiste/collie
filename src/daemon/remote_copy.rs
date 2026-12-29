use super::stop::stop_where;
use super::{At as _, Shared, coded, git, home, now_ms};
use crate::builds;
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::PoisonError;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command as AsyncCommand;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task;

/// One lock per worktree here, held while its copy there is synced or deleted, so the two never
/// overlap.
static COPIES: Mutex<BTreeMap<PathBuf, Arc<AsyncMutex<()>>>> = Mutex::new(BTreeMap::new());

/// The file `sync` puts in each copy it makes: a dir without it is no copy of collie's, never
/// synced over or deleted.
const MARKER: &str = ".collie-copy";

/// rsync's ssh: fails fast on a host that's off, and drops a connection that stalls.
const SSH: &str =
    "ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3";

/// Guards the copy ledger, `remote.json`.
static LEDGER: Mutex<()> = Mutex::new(());

/// Whether `dir` may be synced over or deleted on the remote: absolute and normalised, below the
/// top level, not a home dir, and (given the remote side of `[remote] paths`) strictly inside one
/// of `prefixes`.
pub(super) fn safe_dir(dir: &Path, prefixes: Option<&[PathBuf]>) -> bool {
    use std::path::Component;
    let normal = dir.components().skip(1).all(|part| matches!(part, Component::Normal(_)));
    let a_home = dir
        .parent()
        .is_some_and(|parent| parent == Path::new("/Users") || parent == Path::new("/home"))
        || dir == home();
    let inside =
        prefixes.is_none_or(|ps| ps.iter().any(|prefix| dir.starts_with(prefix) && dir != prefix));
    dir.is_absolute() && normal && dir.components().count() > 2 && !a_home && inside
}

/// The ledger's copies (`remote.json`) to delete on the remote, as (worktree here, copy there):
/// their worktree is `gone` (`NotFound`, never just unreadable) and their copy is still a
/// `safe_dir` inside one of `prefixes`, so a changed mapping or a passing error deletes nothing.
pub(super) fn stale_copies(
    ledger: &Value,
    prefixes: &[PathBuf],
    gone: impl Fn(&Path) -> bool,
) -> Vec<(String, String)> {
    let stale = |(root, entry): (&String, &Value)| {
        let path = entry["path"].as_str()?;
        (gone(Path::new(root)) && safe_dir(Path::new(path), Some(prefixes)))
            .then(|| (root.clone(), path.to_owned()))
    };
    ledger.as_object().into_iter().flatten().filter_map(stale).collect()
}

/// Changes the copy ledger, `remote.json` in the state dir: `{<worktree here>: {"path": <its copy
/// there>, "synced_at": ms}}`; written only when `edit` changed it.
pub(super) fn ledger(dir: &Path, edit: impl FnOnce(&mut Value)) {
    let _g = LEDGER.lock().unwrap_or_else(PoisonError::into_inner);
    let path = dir.join("remote.json");
    let mut state: Value = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({}));
    let before = state.clone();
    edit(&mut state);
    if state != before {
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, state.to_string()).is_ok() {
            drop(fs::rename(&tmp, &path));
        }
    }
}

/// rsync exclude rules for exactly the paths git ignores in worktree `root`, through any of its
/// lists. Paths, not git's patterns: rsync reads those differently, and would leave out tracked
/// files they match. None outside git; code `sync_failed` when git can't list them.
fn exclude_rules(root: &Path) -> Result<Vec<Vec<u8>>> {
    if !root.ancestors().any(|dir| dir.join(".git").exists()) {
        return Ok(vec![]);
    }
    let failed = |why: &str| {
        coded(
            "sync_failed",
            format!("git can't list what it ignores in {}: {why}", root.display()),
        )
    };
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ])
        .output()
        .map_err(|err| failed(&err.to_string()))?;
    ensure!(out.status.success(), failed(String::from_utf8_lossy(&out.stderr).trim()));
    let mut paths = out.stdout.split(|byte| *byte == 0).filter(|path| !path.is_empty()).peekable();
    let mut rules = vec![];
    while let Some(path) = paths.next() {
        // git also lists a dir that only happens to hold nothing but ignored files, then those.
        if path.ends_with(b"/") && paths.peek().is_some_and(|next| next.starts_with(path)) {
            continue;
        }
        // rsync reads `\` as an escape only in a rule with a wildcard.
        let wild = path.iter().any(|byte| b"*?[".contains(byte));
        let mut rule = b"- /".to_vec();
        for byte in path {
            if wild && b"\\*?[".contains(byte) {
                rule.push(b'\\');
            }
            rule.push(*byte);
        }
        rules.push(rule);
    }
    Ok(rules)
}

/// rsync protect rules (`P`) for what git ignores in worktree `root`, by its `.gitignore` files,
/// the user's global excludes and `.git/info/exclude`. openrsync, macOS's rsync, deletes what a
/// dir-merge filter excludes (rsync spares it), and what is only in the copy has no
/// `exclude_rules`, so `--delete` would take the copy's build output (`target/`, generated
/// projects) on every sync. Broader than git where unsure (an unanchored pattern protects at any
/// depth): protecting too much only leaves stale files that match there.
fn protect_rules(root: &Path) -> Vec<String> {
    let files = git(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )
    .unwrap_or_default();
    let default = || {
        env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| home().join(".config"), PathBuf::from)
            .join("git/ignore")
    };
    let global =
        git(root, &["config", "--path", "core.excludesFile"]).map_or_else(default, PathBuf::from);
    let own = git(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    )
    .map(PathBuf::from)
    .unwrap_or_default();
    let mut lists = vec![];
    for path in [global, own] {
        let bytes = fs::read(root.join(path)).unwrap_or_default();
        lists.push(("", String::from_utf8_lossy(&bytes).into_owned()));
    }
    lists.extend(
        files
            .split('\0')
            .filter(|file| *file == ".gitignore" || file.ends_with("/.gitignore"))
            .map(|file| {
                let dir = file.strip_suffix(".gitignore").unwrap_or_default();
                (dir, fs::read_to_string(root.join(file)).unwrap_or_default())
            }),
    );
    let mut rules = vec![];
    for (dir, text) in lists {
        for line in text
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with('!'))
        {
            rules.push(
                line.strip_prefix('/')
                    .map_or_else(|| line.to_owned(), |rest| format!("/{dir}{rest}")),
            );
        }
    }
    rules.sort();
    rules.dedup();
    rules
}

/// The lock `sync` and the copy's deletion take for worktree `root`.
pub(super) fn copy_lock(root: &Path) -> Arc<AsyncMutex<()>> {
    Arc::clone(
        COPIES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(root.to_path_buf())
            .or_default(),
    )
}

/// Whether `dest` may become (or stay) a copy: not a git checkout, and missing, empty or marked as
/// one (`MARKER`). The same test as `copy_check`.
fn copy_dest_ok(dest: &Path) -> bool {
    let empty = || fs::read_dir(dest).is_ok_and(|mut entries| entries.next().is_none());
    !dest.join(".git").exists() && (!dest.exists() || dest.join(MARKER).exists() || empty())
}

/// `copy_dest_ok` for the shell on a host, which exits 1 when it refuses `dest`. Without quotes:
/// openrsync (2.6.9 compatible) drops them from `--rsync-path`. So `dest` needs a path `sync` lets
/// through, and `${left:+x}` stands in for file names that `[` could read as operators.
fn copy_check(dest: &str) -> String {
    format!(
        "if [ -e {dest}/.git ] || {{ [ -e {dest} ] && [ ! -e {dest}/{MARKER} ] && \
        ! {{ left=$(ls -Aq {dest}/) && [ -z ${{left:+x}} ]; }}; }}; then \
        echo collie: no copy of collie there, but a git checkout or a dir that is not empty >&2; \
        exit 1; fi"
    )
}

/// Copies worktree `root` to `dest` on `remote`'s host (on this machine without one): what git
/// tracks and what it doesn't ignore, never `.git`; files gone here go there too, but what it
/// ignores there (build output) stays. Refuses a `dest` that `copy_dest_ok` refuses, which marks
/// the copies it makes, and on a host one whose path its shell could read as anything but itself.
/// Recorded in the ledger first, so even a copy cut short is cleaned up. Code `sync_failed` when
/// refused, or when git can't list what it ignores, or rsync fails or stalls.
pub(super) async fn sync(
    dir: &Path,
    remote: &builds::Remote,
    root: &Path,
    dest: &Path,
) -> Result<()> {
    let lock = copy_lock(root);
    let _g = lock.lock().await;
    let refused = || {
        coded(
            "sync_failed",
            format!(
                "{} is no copy of collie's (a git checkout, or a dir that isn't empty); map \
                [remote] paths to a dir only collie uses",
                dest.display()
            ),
        )
    };
    ensure!(remote.host.is_some() || copy_dest_ok(dest), refused());
    let plain = |ch: char| ch.is_alphanumeric() || "/._-+@%,=:".contains(ch);
    ensure!(
        remote.host.is_none() || dest.to_str().is_some_and(|path| path.chars().all(plain)),
        coded(
            "sync_failed",
            format!(
                "{} can't be a copy on {}: its path may hold only letters, digits and any of \
                / . _ - + @ % , = :",
                dest.display(),
                remote.name()
            )
        )
    );
    ledger(dir, |state| {
        *state.at_mut(&root.to_string_lossy()) = json!({"path": dest, "synced_at": now_ms()});
    });
    let r2 = root.to_path_buf();
    let (protect, exclude) =
        task::spawn_blocking(move || (protect_rules(&r2), exclude_rules(&r2))).await?;
    // Read from stdin, line by line, as thousands may be too long for arguments; so a path with a
    // line break goes in one.
    let (broken, listed): (Vec<_>, Vec<_>) = exclude?
        .into_iter()
        .partition(|rule| rule.contains(&b'\n') || rule.contains(&b'\r'));
    let mut cmd = AsyncCommand::new("rsync");
    _ = cmd
        .args([
            "-a",
            "--delete",
            "--timeout=60",
            "--exclude=.git",
            "--exclude-from=-",
            "--filter=:- .gitignore",
        ])
        .args(broken.iter().map(|rule| {
            let mut arg = OsString::from("--filter=");
            arg.push(OsStr::from_bytes(rule));
            arg
        }))
        .arg(format!("--filter=P /{MARKER}"))
        .args(protect.iter().map(|path| format!("--filter=P {path}")))
        .arg(format!("{}/", root.display()));
    if let Some(host) = &remote.host {
        // `copy_dest_ok`, then the marker, in the shell `--rsync-path` runs in there; it also makes
        // the dir, as openrsync lacks `--mkpath`.
        let there = dest.display();
        let check = copy_check(&there.to_string());
        _ = cmd
            .args(["-e", SSH])
            .arg(format!(
                "--rsync-path={check}; mkdir -p {there} && touch {there}/{MARKER} && rsync"
            ))
            .arg(format!("{host}:{there}/"));
    } else {
        fs::create_dir_all(dest)?;
        fs::write(dest.join(MARKER), "")?;
        _ = cmd.arg(format!("{}/", dest.display()));
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("rsync")?;
    let mut stdin = child.stdin.take().context("rsync")?;
    // openrsync (2.6.9 compatible) skips a last line that doesn't end.
    let sent = stdin.write_all(&[listed.join(&b'\n'), b"\n".to_vec()].concat()).await;
    drop(stdin);
    let out = child.wait_with_output().await.context("rsync")?;
    ensure!(
        out.status.success(),
        coded(
            "sync_failed",
            format!("rsync to {}: {}", dest.display(), String::from_utf8_lossy(&out.stderr).trim())
        )
    );
    sent.context("rsync")
}

/// `prune.dir`, from another daemon: deletes `path`, its copy of a worktree it no longer has, with
/// this daemon's ended processes there (releasing what they kept, a booted simulator included) and
/// the Xcode `DerivedData` (under `derived`) built from it. Code `held` while a process runs there,
/// `bad_request` for a path `safe_dir` refuses or that is no copy `sync` made (no `MARKER`, or a
/// git checkout).
pub(super) async fn prune_dir(daemon: &Shared, path: &Path, derived: &Path) -> Result<Value> {
    let copy = !path.exists() || (path.join(MARKER).exists() && !path.join(".git").exists());
    ensure!(
        safe_dir(path, None) && copy,
        coded("bad_request", format!("{} is no dir collie deletes", path.display()))
    );
    if let Some(proc) = daemon
        .lock()
        .procs
        .iter()
        .find(|proc| !proc.ended() && proc.spec.dir.starts_with(path))
    {
        bail!(coded("held", format!("{} runs in {}", proc.target, path.display())));
    }
    drop(stop_where(daemon, |proc| proc.ended() && proc.spec.dir.starts_with(path)).await);
    let (dir, root) = (path.to_path_buf(), derived.to_path_buf());
    let pruned = task::spawn_blocking(move || {
        if let Err(err) = fs::remove_dir_all(&dir)
            && err.kind() != io::ErrorKind::NotFound
        {
            bail!("deleting {}: {err}", dir.display());
        }
        // collie passes no -derivedDataPath, so builds of the copy sit here (GBs each) and outlive
        // it.
        let mut gone = vec![];
        for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
            let out = Command::new("plutil")
                .args(["-extract", "WorkspacePath", "raw", "-o", "-"])
                .arg(entry.path().join("info.plist"))
                .output();
            let ws = out
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
            if ws.is_some_and(|w| Path::new(&w).starts_with(&dir))
                && fs::remove_dir_all(entry.path()).is_ok()
            {
                gone.push(entry.path());
            }
        }
        Ok(gone)
    });
    Ok(json!({"pruned": path, "derived_data": pruned.await??}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon, St};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tokio::sync::Notify;
    use tokio::sync::broadcast;

    fn git_ok(root: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status();
        assert!(status.unwrap().success(), "git {args:?}");
    }

    /// A git repo whose global excludes file is its own `.git/global`, not this machine's.
    fn repo() -> PathBuf {
        let root = scratch();
        git_ok(&root, &["init", "-q"]);
        let global = root.join(".git/global");
        git_ok(&root, &["config", "core.excludesFile", global.to_str().unwrap()]);
        root
    }

    fn here() -> builds::Remote {
        builds::Remote {
            host: None,
            socket: String::new(),
            paths: BTreeMap::default(),
        }
    }

    #[test]
    fn what_git_ignores_is_protected_in_the_copy() {
        let root = repo();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(root.join(".gitignore"), "# build\ntarget/\n*.log\n!keep.log\n\n").unwrap();
        fs::write(root.join("app/.gitignore"), "/Generated/\n*.xcodeproj\n").unwrap();
        assert_eq!(
            protect_rules(&root),
            ["*.log", "*.xcodeproj", "/app/Generated/", "target/"],
            "anchored ones under their dir; no comments or negations"
        );
    }

    #[tokio::test]
    async fn what_git_ignores_through_any_list_is_neither_copied_nor_deleted_there() {
        let main = repo();
        let lists = [
            (".git/info/exclude", ".env\nout/\n*.gen\n*.keep\nodd*\n!odd1\n"),
            (".gitignore", "!app.keep\n"),
            ("api.gen", ""),
        ];
        for (file, text) in lists {
            fs::write(main.join(file), text).unwrap();
        }
        fs::write(main.join(".git/global"), b"# not UTF-8: \xe9\ngraph/\n").unwrap();
        git_ok(&main, &["add", "-f", ".gitignore", "api.gen"]);
        git_ok(&main, &["commit", "-q", "-m", "all"]);
        let linked = scratch().join("linked");
        git_ok(&main, &["worktree", "add", "-q", linked.to_str().unwrap()]);
        let put = |dir: &Path, files: &[&str], text: &str| {
            for file in files {
                fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
                fs::write(dir.join(file), text).unwrap();
            }
        };
        let copied = ["app.keep", "odd1", "src/main.rs", "api.gen"];
        let ignored = [
            ".env",
            "src/.env",
            "only/.env",
            "out/here",
            "graph/here",
            "a.gen",
            "odd[1]",
            "odd\\*",
            "odd\nline",
            "odd ",
        ];
        for root in [main, linked] {
            put(&root, &copied, "here");
            put(&root, &ignored, "here");
            let copy = scratch().join("copy");
            let theirs = [
                ".env",
                "out/built",
                "graph/built",
                "lib/out/built",
                "lib/graph/built",
            ];
            put(&copy, &theirs, "there");
            put(&copy, &[MARKER, "gone.rs", "only/gone.rs"], "there");
            sync(&scratch(), &here(), &root, &copy).await.unwrap();
            for file in copied {
                assert!(copy.join(file).exists(), "{file:?} is copied");
            }
            for file in ignored.iter().filter(|file| !theirs.contains(file)) {
                assert!(!copy.join(file).exists(), "{file:?} is ignored, so not copied");
            }
            for file in theirs {
                let text = fs::read_to_string(copy.join(file)).unwrap_or_default();
                assert_eq!(text, "there", "{file:?} of the copy stays");
            }
            for file in ["gone.rs", "only/gone.rs"] {
                assert!(!copy.join(file).exists(), "{file:?} is gone here, so there too");
            }
        }
    }

    #[tokio::test]
    async fn a_worktree_git_cant_read_is_not_copied_but_a_dir_outside_git_can_be() {
        let (root, copy) = (scratch(), scratch().join("copy"));
        fs::write(root.join(".git"), "gitdir: /nowhere\n").unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();
        let err = sync(&scratch(), &here(), &root, &copy).await.unwrap_err();
        assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "sync_failed");
        let message = err.to_string();
        assert!(
            message.contains("git can't list what it ignores") && message.contains("fatal:"),
            "says why, in git's words: {message}"
        );
        assert!(!copy.exists(), "nothing is copied unfiltered");
        assert!(exclude_rules(Path::new("/")).unwrap().is_empty(), "outside git");
    }

    #[test]
    fn only_copies_of_worktrees_gone_here_are_cleaned_up() {
        let ledger = json!({
            "/l/gone": {"path": "/m/a/gone", "synced_at": 1_i32},
            "/l/here": {"path": "/m/a/here", "synced_at": 1_i32},
            "/l/remapped": {"path": "/old/x/remapped", "synced_at": 1_i32},
            "/l/top": {"path": "/m/a", "synced_at": 1_i32},
        });
        let stale =
            stale_copies(&ledger, &[PathBuf::from("/m/a")], |root| root != Path::new("/l/here"));
        assert_eq!(
            stale,
            [("/l/gone".to_owned(), "/m/a/gone".to_owned())],
            "not one still here, outside today's prefixes, or a prefix itself"
        );
    }

    #[tokio::test]
    async fn prune_dir_deletes_a_safe_copy_unless_something_runs_there() {
        let prefixes = [PathBuf::from("/m/a")];
        assert!(safe_dir(Path::new("/m/a/x"), Some(&prefixes)));
        for (bad, why) in [
            ("/m/a", "the prefix itself"),
            ("/m/ab/x", "beside it"),
            ("/other/x/y", "outside it"),
        ] {
            assert!(!safe_dir(Path::new(bad), Some(&prefixes)), "{why}");
        }
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let derived = scratch();
        let refused = async |path: &Path| {
            prune_dir(&daemon, path, &derived)
                .await
                .unwrap_err()
                .downcast_ref::<Coded>()
                .unwrap()
                .0
                .clone()
        };
        for bad in [
            "/",
            "/opt",
            "/Users/someone",
            "/home/someone",
            "relative/x/y",
            "/a/../b/c",
        ] {
            assert_eq!(refused(Path::new(bad)).await, "bad_request", "{bad}");
        }
        let copy = scratch().join("copy");
        fs::create_dir_all(copy.join("src")).unwrap();
        assert_eq!(refused(&copy).await, "bad_request", "unmarked: no copy collie made");
        fs::write(copy.join(MARKER), "").unwrap();
        fs::create_dir_all(copy.join(".git")).unwrap();
        assert_eq!(refused(&copy).await, "bad_request", "a git checkout, marked or not");
        fs::remove_dir_all(copy.join(".git")).unwrap();
        let built = |name: &str, ws: &Path| {
            fs::create_dir_all(derived.join(name)).unwrap();
            let plist = format!(
                concat!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>"#,
                    "<key>WorkspacePath</key><string>{}</string></dict></plist>"
                ),
                ws.display()
            );
            fs::write(derived.join(name).join("info.plist"), plist).unwrap();
        };
        built("App-of-the-copy", &copy.join("src/App.xcodeproj"));
        built("App-elsewhere", Path::new("/elsewhere/App.xcodeproj"));
        let mut proc = my_app("live-1", vec![], &Lease::default(), false);
        proc.spec.dir = copy.join("src");
        daemon.lock().procs.push(proc);
        assert_eq!(refused(&copy).await, "held");
        assert!(copy.exists());
        daemon.lock().procs[0].state = St::Exited;
        drop(prune_dir(&daemon, &copy, &derived).await.unwrap());
        assert!(
            !copy.exists() && daemon.lock().procs.is_empty(),
            "the copy and its ended process go"
        );
        assert_eq!(
            (derived.join("App-of-the-copy").exists(), derived.join("App-elsewhere").exists()),
            (cfg!(not(target_os = "macos")), true),
            "only what was built from the copy, and only where there is a plutil to tell"
        );
    }

    #[tokio::test]
    async fn a_copy_never_lands_on_a_checkout_or_a_dir_of_someone_elses() {
        let (state, root, remote) = (scratch(), repo(), here());
        fs::write(root.join("a.txt"), "a").unwrap();
        let (fresh, checkout, other) = (scratch().join("copy"), scratch(), scratch());
        fs::create_dir_all(checkout.join(".git")).unwrap();
        fs::write(other.join("notes.txt"), "mine").unwrap();
        sync(&state, &remote, &root, &fresh).await.unwrap();
        assert!(
            fresh.join("a.txt").exists() && fresh.join(MARKER).exists(),
            "a new copy, marked as collie's"
        );
        sync(&state, &remote, &root, &fresh).await.unwrap();
        assert!(fresh.join(MARKER).exists(), "the marker survives --delete");
        for (dest, why) in [
            (&checkout, "a git checkout"),
            (&other, "a dir with someone's files"),
        ] {
            let err = sync(&state, &remote, &root, dest).await.unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "sync_failed", "{why}");
        }
        assert!(other.join("notes.txt").exists() && !other.join("a.txt").exists());
    }

    #[test]
    fn the_check_on_a_host_agrees_with_the_one_here_with_and_without_its_quotes() {
        let root = scratch();
        for (dir, file) in [
            ("marked", MARKER),
            ("marked", "a.txt"),
            ("one", "a.txt"),
            ("two", "a.txt"),
            ("two", "b.txt"),
            ("operators", "a -o b"),
            ("hidden", ".notes"),
            ("newline", "\n"),
            ("checkout", MARKER),
            ("locked", "a.txt"),
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join(file), "").unwrap();
        }
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::create_dir_all(root.join("checkout/.git")).unwrap();
        symlink("two", root.join("link")).unwrap();
        let locked = root.join("locked");
        fs::set_permissions(&locked, PermissionsExt::from_mode(0o000)).unwrap();
        let as_root = fs::read_dir(&locked).is_ok();
        let mut wrong = vec![];
        for (dest, ok) in [
            ("missing", true),
            ("empty", true),
            ("marked", true),
            ("one", false),
            ("two", false),
            ("operators", false),
            ("hidden", false),
            ("newline", false),
            ("checkout", false),
            ("link", false),
            ("locked", false),
        ] {
            if dest == "locked" && as_root {
                eprintln!("skipped: root reads any dir");
                continue;
            }
            assert_eq!(copy_dest_ok(&root.join(dest)), ok, "{dest}, here");
            let check = copy_check(dest);
            for (script, how) in [
                (check.clone(), "as written"),
                (check.replace(['\'', '"'], ""), "without quotes"),
            ] {
                for shell in ["sh", "zsh"] {
                    let ran = Command::new(shell)
                        .args(["-c", &script])
                        .current_dir(&root)
                        .env("ZDOTDIR", &root)
                        .output();
                    match ran {
                        Ok(out) if out.status.code() == Some(i32::from(!ok)) => {}
                        Ok(out) => wrong.push(format!("{dest}, {how}, {shell}: {out:?}")),
                        Err(err) => wrong.push(format!("this test needs {shell}: {err}")),
                    }
                }
            }
        }
        fs::set_permissions(&locked, PermissionsExt::from_mode(0o755)).unwrap();
        assert!(
            wrong.is_empty(),
            "a missing, empty or marked dir passes, any other is refused:\n{}",
            wrong.join("\n")
        );
    }

    #[tokio::test]
    async fn a_path_the_hosts_shell_could_misread_is_refused_before_anything_runs() {
        let state = scratch();
        let remote = builds::Remote {
            host: Some("host.invalid".to_owned()),
            socket: String::new(),
            paths: BTreeMap::default(),
        };
        for dest in [
            Path::new("/m/a'b'c"),
            Path::new("/m/a b"),
            Path::new("/m/$HOME"),
            Path::new(OsStr::from_bytes(b"/m/\xff")),
        ] {
            let err = sync(&state, &remote, &scratch(), dest).await.unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "sync_failed");
            let message = err.to_string();
            assert!(
                message.contains(&dest.display().to_string())
                    && message.contains("letters, digits"),
                "names the path and what it may hold: {message}"
            );
            assert!(!state.join("remote.json").exists(), "refused before the ledger write");
        }
    }
}
