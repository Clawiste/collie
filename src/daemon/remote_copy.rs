use super::stop::stop_where;
use super::{At as _, D, coded, git, home, now_ms};
use crate::builds;
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

/// One lock per worktree here, held while its copy there is synced or deleted, so the two never
/// overlap.
static COPIES: Mutex<std::collections::BTreeMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> =
    Mutex::new(std::collections::BTreeMap::new());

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
    let normal = dir.components().skip(1).all(|c| matches!(c, Component::Normal(_)));
    let a_home = dir
        .parent()
        .is_some_and(|p| p == Path::new("/Users") || p == Path::new("/home"))
        || dir == home();
    let inside = prefixes.is_none_or(|ps| ps.iter().any(|p| dir.starts_with(p) && dir != p));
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
    let stale = |(root, e): (&String, &Value)| {
        let path = e["path"].as_str()?;
        (gone(Path::new(root)) && safe_dir(Path::new(path), Some(prefixes)))
            .then(|| (root.clone(), path.to_owned()))
    };
    ledger.as_object().into_iter().flatten().filter_map(stale).collect()
}

/// Changes the copy ledger, `remote.json` in the state dir: `{<worktree here>: {"path": <its copy
/// there>, "synced_at": ms}}`; written only when `f` changed it.
pub(super) fn ledger(dir: &Path, f: impl FnOnce(&mut Value)) {
    let _g = LEDGER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = dir.join("remote.json");
    let mut l: Value = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}));
    let before = l.clone();
    f(&mut l);
    if l != before {
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, l.to_string()).is_ok() {
            drop(std::fs::rename(&tmp, &path));
        }
    }
}

/// rsync protect rules (`P`) for what worktree `root`'s `.gitignore` files ignore. openrsync,
/// macOS's rsync, deletes what a dir-merge filter excludes (rsync spares it), so `--delete` would
/// take the copy's build output (`target/`, generated projects) on every sync. Broader than git
/// where unsure (an unanchored pattern protects at any depth): protecting too much only leaves
/// stale ignored files there.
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
    let mut rules = vec![];
    for f in files.split('\0').filter(|f| *f == ".gitignore" || f.ends_with("/.gitignore")) {
        let dir = f.strip_suffix(".gitignore").unwrap_or_default();
        let text = std::fs::read_to_string(root.join(f)).unwrap_or_default();
        for l in text
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('!'))
        {
            rules.push(
                l.strip_prefix('/').map_or_else(|| l.to_owned(), |rest| format!("/{dir}{rest}")),
            );
        }
    }
    rules.sort();
    rules.dedup();
    rules
}

/// The lock `sync` and the copy's deletion take for worktree `root`.
pub(super) fn copy_lock(root: &Path) -> Arc<tokio::sync::Mutex<()>> {
    Arc::clone(
        COPIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(root.to_path_buf())
            .or_default(),
    )
}

/// Whether `dest` may become (or stay) a copy: not a git checkout, and missing, empty or marked as
/// one (`MARKER`). The same test as `sync`'s shell test on a host.
fn copy_dest_ok(dest: &Path) -> bool {
    let empty = || std::fs::read_dir(dest).is_ok_and(|mut d| d.next().is_none());
    !dest.join(".git").exists() && (!dest.exists() || dest.join(MARKER).exists() || empty())
}

/// Copies worktree `root` to `dest` on `r`'s host (on this machine without one): what git tracks
/// and what it doesn't ignore, never `.git`; files gone here go there too, but what it ignores
/// there (build output) stays. Refuses a `dest` that `copy_dest_ok` refuses, which marks the copies
/// it makes. Recorded in the ledger first, so even a copy cut short is cleaned up. Code
/// `sync_failed` when rsync fails or stalls.
pub(super) async fn sync(dir: &Path, r: &builds::Remote, root: &Path, dest: &Path) -> Result<()> {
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
    ensure!(r.host.is_some() || copy_dest_ok(dest), refused());
    ledger(dir, |l| {
        *l.at_mut(&root.to_string_lossy()) = json!({"path": dest, "synced_at": now_ms()});
    });
    let r2 = root.to_path_buf();
    let protect = tokio::task::spawn_blocking(move || protect_rules(&r2)).await?;
    let mut cmd = tokio::process::Command::new("rsync");
    _ = cmd
        .args([
            "-a",
            "--delete",
            "--timeout=60",
            "--exclude=.git",
            "--filter=:- .gitignore",
        ])
        .arg(format!("--filter=P /{MARKER}"))
        .args(protect.iter().map(|p| format!("--filter=P {p}")))
        .arg(format!("{}/", root.display()));
    if let Some(h) = &r.host {
        // `copy_dest_ok`, then the marker, in the shell `--rsync-path` runs in there; it also makes
        // the dir, as openrsync lacks `--mkpath`.
        let q = format!("'{}'", dest.to_string_lossy().replace('\'', r"'\''"));
        let check = format!(
            "if [ -e {q}/.git ] || {{ [ -e {q} ] && [ ! -e {q}/{MARKER} ] && \
            [ -n \"$(ls -A {q})\" ]; }}; then echo 'collie: no copy of collie there (a git \
            checkout, or a dir that is not empty)' >&2; exit 1; fi"
        );
        _ = cmd
            .args(["-e", SSH])
            .arg(format!("--rsync-path={check}; mkdir -p {q} && touch {q}/{MARKER} && rsync"))
            .arg(format!("{h}:{}/", dest.display()));
    } else {
        std::fs::create_dir_all(dest)?;
        std::fs::write(dest.join(MARKER), "")?;
        _ = cmd.arg(format!("{}/", dest.display()));
    }
    let out = cmd.stdin(Stdio::null()).kill_on_drop(true).output().await.context("rsync")?;
    ensure!(
        out.status.success(),
        coded(
            "sync_failed",
            format!("rsync to {}: {}", dest.display(), String::from_utf8_lossy(&out.stderr).trim())
        )
    );
    Ok(())
}

/// `prune.dir`, from another daemon: deletes `path`, its copy of a worktree it no longer has, with
/// this daemon's ended processes there (releasing what they kept, a booted simulator included) and
/// the Xcode `DerivedData` (under `derived`) built from it. Code `held` while a process runs there,
/// `bad_request` for a path `safe_dir` refuses or that is no copy `sync` made (no `MARKER`, or a
/// git checkout).
pub(super) async fn prune_dir(d: &D, path: &Path, derived: &Path) -> Result<Value> {
    let copy = !path.exists() || (path.join(MARKER).exists() && !path.join(".git").exists());
    ensure!(
        safe_dir(path, None) && copy,
        coded("bad_request", format!("{} is no dir collie deletes", path.display()))
    );
    if let Some(p) = d.lock().procs.iter().find(|p| !p.ended() && p.t.dir.starts_with(path)) {
        bail!(coded("held", format!("{} runs in {}", p.target, path.display())));
    }
    drop(stop_where(d, |p| p.ended() && p.t.dir.starts_with(path)).await);
    let (dir, root) = (path.to_path_buf(), derived.to_path_buf());
    let pruned = tokio::task::spawn_blocking(move || {
        if let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            bail!("deleting {}: {e}", dir.display());
        }
        // collie passes no -derivedDataPath, so builds of the copy sit here (GBs each) and outlive
        // it.
        let mut gone = vec![];
        for e in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let out = std::process::Command::new("plutil")
                .args(["-extract", "WorkspacePath", "raw", "-o", "-"])
                .arg(e.path().join("info.plist"))
                .output();
            let ws = out
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
            if ws.is_some_and(|w| Path::new(&w).starts_with(&dir))
                && std::fs::remove_dir_all(e.path()).is_ok()
            {
                gone.push(e.path());
            }
        }
        Ok(gone)
    });
    Ok(json!({"pruned": path, "derived_data": pruned.await??}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon, St};
    use tokio::sync::broadcast;

    #[test]
    fn what_git_ignores_is_protected_in_the_copy() {
        let root = scratch();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap()
                .success()
        );
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join(".gitignore"), "# build\ntarget/\n*.log\n!keep.log\n\n").unwrap();
        std::fs::write(root.join("app/.gitignore"), "/Generated/\n*.xcodeproj\n").unwrap();
        assert_eq!(
            protect_rules(&root),
            ["*.log", "*.xcodeproj", "/app/Generated/", "target/"],
            "anchored ones under their dir; no comments or negations"
        );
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
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let derived = scratch();
        let refused = async |path: &Path| {
            prune_dir(&d, path, &derived)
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
        std::fs::create_dir_all(copy.join("src")).unwrap();
        assert_eq!(refused(&copy).await, "bad_request", "unmarked: no copy collie made");
        std::fs::write(copy.join(MARKER), "").unwrap();
        std::fs::create_dir_all(copy.join(".git")).unwrap();
        assert_eq!(refused(&copy).await, "bad_request", "a git checkout, marked or not");
        std::fs::remove_dir_all(copy.join(".git")).unwrap();
        let built = |name: &str, ws: &Path| {
            std::fs::create_dir_all(derived.join(name)).unwrap();
            let plist = format!(
                concat!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>"#,
                    "<key>WorkspacePath</key><string>{}</string></dict></plist>"
                ),
                ws.display()
            );
            std::fs::write(derived.join(name).join("info.plist"), plist).unwrap();
        };
        built("App-of-the-copy", &copy.join("src/App.xcodeproj"));
        built("App-elsewhere", Path::new("/elsewhere/App.xcodeproj"));
        let mut p = my_app("live-1", vec![], &Lease::default(), false);
        p.t.dir = copy.join("src");
        d.lock().procs.push(p);
        assert_eq!(refused(&copy).await, "held");
        assert!(copy.exists());
        d.lock().procs[0].state = St::Exited;
        drop(prune_dir(&d, &copy, &derived).await.unwrap());
        assert!(!copy.exists() && d.lock().procs.is_empty(), "the copy and its ended process go");
        assert!(
            !derived.join("App-of-the-copy").exists() && derived.join("App-elsewhere").exists(),
            "only what was built from the copy"
        );
    }

    #[tokio::test]
    async fn a_copy_never_lands_on_a_checkout_or_a_dir_of_someone_elses() {
        let (state, root) = (scratch(), scratch());
        std::fs::write(root.join("a.txt"), "a").unwrap();
        let r = builds::Remote {
            host: None,
            socket: String::new(),
            paths: std::collections::BTreeMap::default(),
        };
        let (fresh, checkout, other) = (scratch().join("copy"), scratch(), scratch());
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        std::fs::write(other.join("notes.txt"), "mine").unwrap();
        sync(&state, &r, &root, &fresh).await.unwrap();
        assert!(
            fresh.join("a.txt").exists() && fresh.join(MARKER).exists(),
            "a new copy, marked as collie's"
        );
        sync(&state, &r, &root, &fresh).await.unwrap();
        assert!(fresh.join(MARKER).exists(), "the marker survives --delete");
        for (dest, why) in [
            (&checkout, "a git checkout"),
            (&other, "a dir with someone's files"),
        ] {
            let e = sync(&state, &r, &root, dest).await.unwrap_err();
            assert_eq!(e.downcast_ref::<Coded>().unwrap().0, "sync_failed", "{why}");
        }
        assert!(other.join("notes.txt").exists() && !other.join("a.txt").exists());
    }
}
