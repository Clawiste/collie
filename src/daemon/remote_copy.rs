use super::exec::inherit_stdio_only;
use super::remote::{remote_call, remote_sock};
use super::stop::stop_where;
use super::{At as _, Proc, Shared, State, coded, git, home, now_ms};
use crate::builds;
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::PoisonError;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command as AsyncCommand;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task;
use tokio::time;

/// The runs in a worktree's copy on the remote, by process id here.
type Guests = BTreeMap<String, Guest>;

/// A run in a copy, from its sync until the first look at the copy after it ended.
#[derive(Debug)]
pub(super) struct Guest {
    target: String,
    /// Whether what it changed can still be told: no look at the copy failed since it came.
    checked: bool,
}

/// `Proc::not_copied_back`: the project files a run changed in its copy on the remote.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct LostFiles {
    count: usize,
    /// The first 5, sorted, relative to the worktree.
    files: Vec<String>,
    /// The targets of the other runs in the copy meanwhile: any of them may have changed the files.
    with: BTreeSet<String>,
    #[serde(skip)]
    all: BTreeSet<String>,
}

/// One lock per worktree here, held while its copy there is synced, looked at or deleted, so these
/// never overlap; in it, the runs in that copy.
static COPIES: Mutex<BTreeMap<PathBuf, Arc<AsyncMutex<Guests>>>> = Mutex::new(BTreeMap::new());

/// The runs stopped here, by process id, until the remote confirms it stopped them too: they may
/// still write in their copy. Taken after the daemon's lock, never before it.
pub(super) static STOPPING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// How long one look at a copy for changed files may take. A run's end also waits at most this long
/// for its turn to look.
const LOOK_LIMIT: Duration = Duration::from_secs(10);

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

/// What a sync of worktree `root` leaves out, relative to it: exactly the paths git ignores there,
/// through any of its lists, and the `nested_worktrees`. Nothing in another checkout inside `root`,
/// where git doesn't look, unless all of that is ignored. None outside git; code `sync_failed` when
/// git can't list them.
fn left_out(root: &Path) -> Result<Vec<Vec<u8>>> {
    if !root.ancestors().any(|dir| dir.join(".git").exists()) {
        return Ok(vec![]);
    }
    let failed = |why: &str| {
        coded(
            "sync_failed",
            format!("git can't list what it ignores in {}: {why}", root.display()),
        )
    };
    let out = inherit_stdio_only(&mut Command::new("git"))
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
    let mut listed: Vec<Vec<u8>> = nested_worktrees(root)
        .iter()
        .map(|dir| format!("{dir}/").into_bytes())
        .collect();
    while let Some(path) = paths.next() {
        // git also lists a dir that only happens to hold nothing but ignored files, then those.
        if path.ends_with(b"/") && paths.peek().is_some_and(|next| next.starts_with(path)) {
            continue;
        }
        listed.push(path.to_vec());
    }
    Ok(listed)
}

/// rsync exclude rules for what is `left_out` of a sync of worktree `root`. Paths, not git's
/// patterns: rsync reads those differently, and would leave out tracked files they match.
fn exclude_rules(root: &Path) -> Result<Vec<Vec<u8>>> {
    let mut rules = vec![];
    for path in left_out(root)? {
        // rsync reads `\` as an escape only in a rule with a wildcard.
        let wild = path.iter().any(|byte| b"*?[".contains(byte));
        let mut rule = b"- /".to_vec();
        for byte in path {
            if wild && b"\\*?[".contains(&byte) {
                rule.push(b'\\');
            }
            rule.push(byte);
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
    let mut lists = vec![("", excludes(root).unwrap_or_default())];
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

/// The other worktrees of `root`'s repo that lie inside it, relative to it; none outside git.
fn nested_worktrees(root: &Path) -> Vec<String> {
    git(root, &["worktree", "list", "--porcelain", "-z"])
        .unwrap_or_default()
        .split('\0')
        .filter_map(|line| Path::new(line.strip_prefix("worktree ")?).strip_prefix(root).ok())
        .filter(|inner| !inner.as_os_str().is_empty() && root.join(inner).join(".git").exists())
        .map(|inner| inner.to_string_lossy().into_owned())
        .collect()
}

/// The lock around worktree `root`'s copy (`COPIES`).
pub(super) fn copy_lock(root: &Path) -> Arc<AsyncMutex<Guests>> {
    Arc::clone(
        COPIES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(root.to_path_buf())
            .or_default(),
    )
}

/// Whether `dir` holds nothing but copies (`MARKER`, and no git checkout) and the folders that lead
/// to them; false when a part of it can't be read.
fn only_copies(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.all(|entry| {
            entry.is_ok_and(|found| {
                let path = found.path();
                found.file_type().is_ok_and(|kind| kind.is_dir())
                    && ((path.join(MARKER).exists() && !path.join(".git").exists())
                        || only_copies(&path))
            })
        })
    })
}

/// Whether `dest` may become (or stay) a copy: not a git checkout, and missing, empty, marked as
/// one (`MARKER`) or holding only copies. The same test as `copy_check`.
fn copy_dest_ok(dest: &Path) -> bool {
    !dest.join(".git").exists()
        && (!dest.exists() || dest.join(MARKER).exists() || only_copies(dest))
}

/// `copy_dest_ok` for the shell on a host, which exits 1 when it refuses `dest`. Without quotes:
/// openrsync (2.6.9 compatible) drops them from `--rsync-path`. So `dest` needs a path `sync` lets
/// through, and `${left:+x}` stands in for file names that `[` could read as operators.
fn copy_check(dest: &str) -> String {
    format!(
        "if [ -e {dest}/.git ] || {{ [ -e {dest} ] && [ ! -e {dest}/{MARKER} ] && \
        ! {{ left=$(find {dest}/ -mindepth 1 -type d -exec test -e {{}}/{MARKER} \\; \
        ! -exec test -e {{}}/.git \\; -prune -o ! -type d -print) && \
        [ -z ${{left:+x}} ]; }}; }}; then \
        echo collie: no copy of collie there, but a git checkout or a dir with other files >&2; \
        exit 1; fi"
    )
}

/// Records in the ledger that `root` is copied to `dest`, unless a checkout inside or around it has
/// a copy that this one would share files with: code `sync_failed` then, and nothing is written.
/// One step, so of two that start together only one gets through. What is `left_out` of the outer
/// sync shares none; a checkout that is gone here counts no more; and `root` with a copy at `dest`
/// already keeps it whatever is around it.
fn record_copy(dir: &Path, root: &Path, dest: &Path) -> Result<()> {
    let mut clash = None;
    ledger(dir, |state| {
        let key = root.to_string_lossy();
        let known = state.at(&*key).at("path").as_str().map(Path::new) == Some(dest);
        clash = state.as_object().into_iter().flatten().find_map(|(other, entry)| {
            let (here, there) = (Path::new(other), Path::new(entry.at("path").as_str()?));
            let (outer, inner) = if there == dest {
                return None;
            } else if there.starts_with(dest) {
                (root, here)
            } else if dest.starts_with(there) && !known {
                (here, root)
            } else {
                return None;
            };
            if !outer.join(".git").exists() || !inner.join(".git").exists() {
                return None;
            }
            let apart = left_out(outer).is_ok_and(|paths| {
                paths.iter().any(|path| inner.starts_with(outer.join(OsStr::from_bytes(path))))
            });
            (!apart).then(|| other.clone())
        });
        if clash.is_none() {
            *state.at_mut(&key) = json!({"path": dest, "synced_at": now_ms()});
        }
    });
    clash.map_or(Ok(()), |other| {
        Err(coded(
            "sync_failed",
            format!(
                "{} isn't copied: {other} was sent there first, one of them is inside the other, \
                and each sync would overwrite the other's files there",
                root.display()
            ),
        ))
    })
}

/// Copies worktree `root` to `dest` on `remote`'s host (on this machine without one): what git
/// tracks and what it doesn't ignore, never `.git`; files gone here go there too, but what it
/// ignores there (build output) stays, and so does a copy of a worktree inside `root`, which gets
/// its own sync. Marks the copies it makes. Refuses a `dest` that `copy_dest_ok` refuses, and on a
/// host one whose path its shell could read as anything but itself. Recorded in the ledger first
/// (`record_copy`, which may refuse too), so even a copy cut short is cleaned up. Code
/// `sync_failed` when refused, or when git can't list what it ignores, or rsync fails or stalls.
/// The caller holds `copy_lock`.
async fn sync(dir: &Path, remote: &builds::Remote, root: &Path, dest: &Path) -> Result<()> {
    let refused = || {
        coded(
            "sync_failed",
            format!(
                "{} is no copy of collie's (a git checkout, or a dir with other files); map \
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
    let (d2, r1, to) = (dir.to_path_buf(), root.to_path_buf(), dest.to_path_buf());
    task::spawn_blocking(move || record_copy(&d2, &r1, &to)).await??;
    let r2 = root.to_path_buf();
    let (protect, exclude) =
        task::spawn_blocking(move || (protect_rules(&r2), exclude_rules(&r2))).await?;
    // Read from stdin, line by line, as thousands may be too long for arguments; so a path with a
    // line break goes in one.
    let (broken, listed): (Vec<_>, Vec<_>) = exclude?
        .into_iter()
        .partition(|rule| rule.contains(&b'\n') || rule.contains(&b'\r'));
    let mut cmd = AsyncCommand::new("rsync");
    _ = inherit_stdio_only(cmd.as_std_mut());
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
        .arg(format!("--filter=P {MARKER}"))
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

/// Whether a run of `kind` is told which files it left on the remote: a framework's `build` isn't.
fn warned(kind: &str) -> bool {
    matches!(kind, "exec" | "task" | "test")
}

/// The ignore rules git applies in worktree `root` that its copy lacks: the user's global excludes,
/// then `.git/info/exclude`. None once `root` is gone.
fn excludes(root: &Path) -> Option<String> {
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
    let [global_text, own_text] = [global, own].map(|path| {
        let bytes = fs::read(root.join(path)).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    });
    root.is_dir().then(|| format!("{global_text}\n{own_text}"))
}

/// The `guests` that can write nothing more: not live here, and none whose stop is on its way.
fn gone(st: &State, guests: &Guests) -> BTreeSet<String> {
    let stopping = STOPPING.lock().unwrap_or_else(PoisonError::into_inner);
    let live = |id: &str| st.procs.iter().any(|proc| proc.id == id && !proc.ended());
    guests
        .keys()
        .filter(|id| !live(id) && !stopping.contains(*id))
        .cloned()
        .collect()
}

/// Credits what changed in the copy at `dest` since the last look at it to the `guests` live here,
/// each naming the others. When the look fails, what any of them changed can't be told any more.
/// Forgets the guests that were `gone` before it.
async fn credit(daemon: &Shared, guests: &mut Guests, sock: &Path, dest: &Path) {
    let (told, dead): (Vec<String>, _) = {
        let st = daemon.lock();
        let find = |id: &str| st.procs.iter().find(|proc| proc.id == id);
        guests.retain(|id, _| find(id).is_none_or(|proc| proc.forward.is_some()));
        let live = |id: &str| find(id).is_some_and(|proc| !proc.ended() && warned(&proc.kind));
        let ids = guests.iter().filter(|(id, guest)| guest.checked && live(id));
        (ids.map(|(id, _)| id.clone()).collect(), gone(&st, guests))
    };
    if !told.is_empty() {
        match look(sock, dest, None).await {
            Ok(changed) if changed.is_empty() => {}
            Ok(changed) => {
                let mut st = daemon.lock();
                for proc in st.procs.iter_mut().filter(|proc| told.contains(&proc.id)) {
                    let others = guests.iter().filter(|(id, _)| **id != proc.id);
                    let lost = proc.not_copied_back.get_or_insert_default();
                    lost.with.extend(others.map(|(_, guest)| guest.target.clone()));
                    lost.all.extend(changed.iter().cloned());
                    lost.count = lost.all.len();
                    lost.files = lost.all.iter().take(5).cloned().collect();
                }
            }
            Err(err) => {
                elog!("collie: couldn't check {} for changed files: {err:#}", dest.display());
                for guest in guests.values_mut() {
                    guest.checked = false;
                }
            }
        }
    }
    guests.retain(|id, _| !dead.contains(id));
}

/// The remote's answer to `copy.changes` for the copy at `dest`. `exclude` goes along only right
/// after a sync: a rule dropped here while a run goes on would make its old ignored files look new.
async fn look(sock: &Path, dest: &Path, exclude: Option<String>) -> Result<Vec<String>> {
    let params = json!({"path": dest, "exclude": exclude});
    let reply = remote_call(sock, "copy.changes", &params, LOOK_LIMIT).await?;
    Ok(serde_json::from_value(reply.at("result").at("changed").clone())?)
}

/// `sync` for process `id`, which starts in the copy next. What the runs already there changed is
/// credited to them first, as the sync overwrites it, and what the sync itself changed to nobody.
pub(super) async fn sync_for(
    daemon: &Shared,
    remote: &builds::Remote,
    root: &Path,
    dest: &Path,
    id: &str,
) -> Result<()> {
    let (lock, sock) = (copy_lock(root), remote_sock(daemon, remote));
    let mut guests = lock.lock().await;
    credit(daemon, &mut guests, &sock, dest).await;
    let synced = sync(&daemon.dir, remote, root, dest).await;
    let (any_warned, dead) = {
        let st = daemon.lock();
        if synced.is_ok()
            && let Some(proc) = st.procs.iter().find(|proc| proc.id == id)
        {
            let target = proc.target.clone();
            drop(guests.insert(id.to_owned(), Guest { target, checked: true }));
        }
        let warn = |proc: &Proc| guests.contains_key(&proc.id) && warned(&proc.kind);
        (st.procs.iter().any(warn), gone(&st, &guests))
    };
    if any_warned {
        let dir = root.to_path_buf();
        let exclude = task::spawn_blocking(move || excludes(&dir)).await.unwrap_or_default();
        if let Err(err) = look(&sock, dest, exclude).await {
            elog!("collie: couldn't check {} for changed files: {err:#}", dest.display());
            for guest in guests.values_mut() {
                guest.checked = false;
            }
        }
    }
    guests.retain(|guest, _| !dead.contains(guest));
    drop(guests);
    synced
}

/// Credits process `id`, which ended in `root`'s copy at `dest`, with what it changed there, and
/// takes it out of the copy; false when that can't be told.
pub(super) async fn leave_copy(
    daemon: &Shared,
    sock: &Path,
    root: &Path,
    dest: &Path,
    id: &str,
) -> bool {
    let lock = copy_lock(root);
    let Ok(mut guests) = time::timeout(LOOK_LIMIT, lock.lock()).await else {
        return false;
    };
    credit(daemon, &mut guests, sock, dest).await;
    guests.remove(id).is_some_and(|guest| guest.checked)
}

/// What `lost`, a process's `not_copied_back`, says for its log and its verdict, in one line:
/// control characters in a name are escaped. None when null.
pub(crate) fn lost_files(lost: &Value, remote: &str) -> Option<String> {
    let count = lost.at("count").as_u64()?;
    let shown = |ch: char| {
        if ch.is_control() {
            ch.escape_default().to_string()
        } else {
            ch.to_string()
        }
    };
    let names = |key: &str| -> Vec<String> {
        lost.at(key)
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|name| name.chars().map(shown).collect())
            .collect()
    };
    let (mut files, with) = (names("files"), names("with"));
    if count > u64::try_from(files.len()).unwrap_or(u64::MAX) {
        files.push("\u{2026}".to_owned());
    }
    let (listed, noun) = (files.join(", "), if count == 1 { "file" } else { "files" });
    if with.is_empty() {
        return Some(format!(
            "changed {count} {noun} on {remote}, not copied back; rerun with --local: {listed}"
        ));
    }
    let (others, they) = (with.join(" and "), if count == 1 { "it is" } else { "they are" });
    Some(format!(
        "{count} {noun} changed on {remote} while this and {others} ran there, not copied back; \
        if {they} this run's, rerun with --local: {listed}"
    ))
}

/// The private git dir, in the state dir `state`, whose index remembers the copy at `path` as
/// `copy_changes` last saw it. Named by the path's FNV-1a hash: a path can be longer than a file
/// name may be, and std's hasher may give another name in the next build.
fn index_dir(state: &Path, path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let hash = bytes.iter().fold(14_695_981_039_346_656_037_u64, |sum, byte| {
        (sum ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    state.join("copies").join(format!("{hash:016x}"))
}

/// `copy.changes`, from another daemon: the files created, changed or deleted in `path`, its copy
/// here, since it last asked; none the first time. Not what the copy's `.gitignore`s and `exclude`
/// (as an `info/exclude`; null keeps the last one) ignore, nor what is in another copy inside this
/// one. Code `bad_request` for a path that is no copy `sync` made.
pub(super) async fn copy_changes(daemon: &Shared, params: &Value) -> Result<Value> {
    let path = Path::new(params["path"].as_str().context("missing path")?);
    let exclude = params["exclude"].as_str().map(String::from);
    let copy = path.join(MARKER).exists() && !path.join(".git").exists();
    ensure!(
        safe_dir(path, None) && copy,
        coded("bad_request", format!("{} is no copy of collie's", path.display()))
    );
    let lock = copy_lock(path);
    let _g = lock.lock().await;
    let (index, dir) = (index_dir(&daemon.dir, path), path.to_path_buf());
    let changed = task::spawn_blocking(move || {
        let changes = changes_since(&index, &dir, exclude.as_deref());
        if changes.is_err() {
            drop(fs::remove_dir_all(&index));
        }
        changes
    });
    Ok(json!({"changed": changed.await??}))
}

/// What changed in `copy` since the index in git dir `index` was written, and writes it again.
/// Of files it stores names, sizes, times and hashes, never their contents; of symlinks the target.
fn changes_since(index: &Path, copy: &Path, exclude: Option<&str>) -> Result<Vec<String>> {
    let run = |args: &[&str], input: &[u8]| -> Result<Vec<u8>> {
        let mut child = inherit_stdio_only(&mut Command::new("git"))
            .args(["-c", "core.excludesFile=/dev/null"])
            .arg(format!("--git-dir={}", index.display()))
            .arg(format!("--work-tree={}", copy.display()))
            .args(args)
            .current_dir(copy)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // A git that fails before it read it all says why on its stderr.
        drop(child.stdin.take().map(|mut stdin| stdin.write_all(input)));
        let out = child.wait_with_output()?;
        ensure!(
            out.status.success(),
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(out.stdout)
    };
    let first = !index.join("index").exists();
    if first {
        fs::create_dir_all(index)?;
        drop(run(&["init", "-q", "--template="], b"")?);
    }
    let own_excludes = index.join("info/exclude");
    if exclude.is_some() || !own_excludes.exists() {
        fs::create_dir_all(index.join("info"))?;
        fs::write(own_excludes, format!("{}\n/{MARKER}\n", exclude.unwrap_or_default()))?;
    }
    let mut list = run(&["ls-files", "-z", "-m"], b"")?;
    list.extend(run(&["ls-files", "-z", "-o", "--exclude-standard"], b"")?);
    let now_ignored = run(&["ls-files", "-z", "-c", "-i", "--exclude-standard"], b"")?;
    let path = |name: &&[u8]| -> PathBuf {
        copy.join(OsStr::from_bytes(name.strip_suffix(b"\0").unwrap_or(name)))
    };
    let below = |name: &&[u8], test: fn(&Path) -> bool| -> bool {
        path(name).ancestors().skip(1).take_while(|dir| *dir != copy).any(test)
    };
    // A git repo made in the copy is listed as `<dir>/`, which no index of names can take.
    let (repos, files): (Vec<&[u8]>, Vec<&[u8]>) = list
        .split_inclusive(|byte| *byte == 0)
        .filter(|name| !below(name, |dir| dir.join(MARKER).exists()))
        .partition(|name| name.ends_with(b"/\0"));
    let (there, gone): (Vec<&[u8]>, Vec<&[u8]>) = files.iter().copied().partition(|name| {
        let kept = path(name).is_symlink() || path(name).is_file();
        kept && !below(name, Path::is_symlink)
    });
    let (links, plain): (Vec<&[u8]>, Vec<&[u8]>) =
        there.into_iter().partition(|name| path(name).is_symlink());
    let update = |how: &[&str], names: &[&[u8]]| -> Result<()> {
        let mut args = vec!["update-index", "-z"];
        args.extend(how);
        args.push("--stdin");
        run(&args, &names.concat()).map(drop)
    };
    // git 2.54's `update-index` fails on a deleted name whose dir became a symlink, and can compare
    // a symlink later only with its target stored, which `--info-only` skips.
    update(&["--force-remove"], &gone)?;
    let add = ["--add", "--remove", "--replace"];
    update(&[add.as_slice(), &["--info-only", "--force-write-index"]].concat(), &plain)?;
    update(&add, &links)?;
    let known_repos = index.join("repos");
    let before = fs::read(&known_repos).unwrap_or_default();
    fs::write(known_repos, repos.concat())?;
    if first {
        return Ok(vec![]);
    }
    let quiet: BTreeSet<&[u8]> = [&before, &now_ignored]
        .into_iter()
        .flat_map(|names| names.split_inclusive(|byte| *byte == 0))
        .collect();
    let names: BTreeSet<String> = files
        .iter()
        .chain(&repos)
        .filter(|name| !quiet.contains(**name))
        .map(|name| String::from_utf8_lossy(name).trim_end_matches('\0').to_owned())
        .collect();
    Ok(names.into_iter().collect())
}

/// `prune.dir`, from another daemon: deletes `path`, its copy of a worktree it no longer has, with
/// this daemon's ended processes there (releasing what they kept, a booted simulator included) and
/// the Xcode `DerivedData` (under `derived`) built from it and what `copy_changes` kept of it. Code
/// `held` while a process runs there, `bad_request` for a path `safe_dir` refuses or that is no
/// copy `sync` made (no `MARKER`, or a git checkout).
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
    let index = index_dir(&daemon.dir, path);
    let pruned = task::spawn_blocking(move || {
        if let Err(err) = fs::remove_dir_all(&dir)
            && err.kind() != io::ErrorKind::NotFound
        {
            bail!("deleting {}: {err}", dir.display());
        }
        drop(fs::remove_dir_all(index));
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
    use crate::daemon::serve::GIT_REPO_VARS;
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon, St};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tokio::sync::Notify;
    use tokio::sync::broadcast;

    fn git_ok(root: &Path, args: &[&str]) {
        let mut git = Command::new("git");
        for var in GIT_REPO_VARS {
            _ = git.env_remove(var);
        }
        let status = git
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
    fn a_look_at_a_copy_lists_what_changed_since_the_last_one() {
        let (index, copy) = (scratch().join("index"), scratch());
        let write = |name: &str, text: &str| {
            let path = copy.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let look = |exclude: Option<&str>| changes_since(&index, &copy, exclude).unwrap();
        write(MARKER, "");
        write(".gitignore", "target/\n");
        write("app/.gitignore", "Generated/\n");
        for name in ["same.txt", "edited.txt", "gone.txt", "app/a.txt", "swap"] {
            write(name, "old");
        }
        assert_eq!(look(Some("*.mine")), [""; 0], "the first look remembers, and lists nothing");
        assert_eq!(look(Some("*.mine")), [""; 0], "nothing changed");

        write("same.txt", "old");
        write("target/debug/x", "built");
        write("app/Generated/y", "built");
        write("notes.mine", "ignored by the excludes sent along");
        write(MARKER, "touched");
        assert_eq!(look(Some("*.mine")), [""; 0], "the same content, and ignored files");

        write("edited.txt", "new");
        write("app/new.txt", "new");
        fs::remove_file(copy.join("gone.txt")).unwrap();
        fs::remove_file(copy.join("swap")).unwrap();
        write("swap/inner", "new");
        assert_eq!(
            look(None),
            [
                "app/new.txt",
                "edited.txt",
                "gone.txt",
                "swap",
                "swap/inner"
            ],
            "created, changed and deleted; no excludes sent keeps the last ones"
        );
        assert_eq!(look(None), [""; 0], "each change is listed once");

        write("notes.other", "x");
        assert_eq!(look(Some("")), ["notes.mine", "notes.other"], "new excludes replace the last");
        write("nested-copy/.collie-copy", "");
        write("nested-copy/file", "another worktree's");
        write("repo/.git/HEAD", "ref: refs/heads/main\n");
        fs::create_dir_all(copy.join("repo/.git/objects")).unwrap();
        fs::create_dir_all(copy.join("repo/.git/refs")).unwrap();
        write("repo/file", "x");
        assert_eq!(look(None), ["repo/"], "a git repo as one, another copy inside not at all");
        assert_eq!(look(None), [""; 0], "the repo once too");
        fs::remove_dir_all(copy.join("nested-copy")).unwrap();
        assert_eq!(look(None), [""; 0], "nor the other copy's end");
    }

    #[test]
    fn a_look_survives_symlinks_swapped_dirs_and_new_ignore_rules() {
        let (index, copy) = (scratch().join("index"), scratch());
        let look = || changes_since(&index, &copy, None).unwrap();
        for dir in ["linked", "filed", "same"] {
            fs::create_dir_all(copy.join(dir)).unwrap();
            fs::write(copy.join(dir).join("x"), "old").unwrap();
        }
        fs::write(copy.join("edited.log"), "old").unwrap();
        fs::write(copy.join("gone.log"), "old").unwrap();
        symlink("same/x", copy.join("before")).unwrap();
        assert_eq!(look(), [""; 0], "the first look remembers");
        assert_eq!(look(), [""; 0], "a link that was there is nobody's");

        symlink("same/x", copy.join("link")).unwrap();
        assert_eq!(look(), ["link"], "a new link");
        assert_eq!(look(), [""; 0], "listed once, though just made");

        fs::remove_dir_all(copy.join("linked")).unwrap();
        symlink("same", copy.join("linked")).unwrap();
        assert_eq!(look(), ["linked"], "a dir became a link to a like one");
        fs::remove_dir_all(copy.join("filed")).unwrap();
        fs::write(copy.join("filed"), "a file").unwrap();
        assert_eq!(look(), ["filed", "filed/x"], "a dir became a file");
        assert_eq!(look(), [""; 0], "each listed once");

        fs::write(copy.join(".gitignore"), "*.log\n").unwrap();
        fs::write(copy.join("edited.log"), "new").unwrap();
        fs::remove_file(copy.join("gone.log")).unwrap();
        assert_eq!(look(), [".gitignore"], "files known from before, but ignored by now");
    }

    #[test]
    fn what_is_remembered_of_a_copy_is_found_in_every_build_and_at_any_length() {
        let name = |path: &str| index_dir(Path::new("/s"), Path::new(path));
        assert_eq!(name("/m/a"), Path::new("/s/copies/cf41579c797f4629"), "FNV-1a of the path");
        assert_eq!(name("/m/b"), Path::new("/s/copies/cf41549c797f4110"));
        let long = name(&"/long-dir-name".repeat(40));
        assert_eq!(long.file_name().unwrap().len(), 16, "a path longer than a file name may be");
    }

    #[test]
    fn a_stopped_run_stays_in_its_copy_until_the_remote_confirms() {
        let mut st = state(Leases::default());
        let proc = |id: &str| my_app(id, vec![], &Lease::default(), false);
        st.procs = vec![proc("guest-live"), proc("guest-ended")];
        st.procs[1].state = St::Exited;
        assert!(STOPPING.lock().unwrap().insert("guest-stopping".to_owned()));
        let ids = [
            "guest-live",
            "guest-ended",
            "guest-stopping",
            "guest-stopped",
        ];
        let guests: Guests = ids
            .iter()
            .map(|id| {
                let target = (*id).to_owned();
                (target.clone(), Guest { target, checked: true })
            })
            .collect();
        let expected = ["guest-ended".to_owned(), "guest-stopped".to_owned()];
        assert_eq!(gone(&st, &guests), BTreeSet::from(expected), "only those surely done");
    }

    #[test]
    fn the_excludes_sent_are_the_worktrees_own() {
        let root = repo();
        fs::write(root.join(".git/global"), b"# \xe9\n*.global").unwrap();
        fs::write(root.join(".git/info/exclude"), "*.own\n").unwrap();
        let sent = excludes(&root).unwrap();
        assert!(sent.ends_with("\n*.global\n*.own\n"), "a stray byte empties no list: {sent:?}");
        assert_eq!(excludes(&root.join("gone")), None, "a worktree that is gone sends none");
    }

    #[test]
    fn lost_files_blame_a_run_only_when_it_was_alone() {
        let lost = |count: usize, files: &[&str], with: &[&str]| {
            lost_files(&json!({"count": count, "files": files, "with": with}), "mini").unwrap()
        };
        assert_eq!(
            lost(1, &["a.rs"], &[]),
            "changed 1 file on mini, not copied back; rerun with --local: a.rs"
        );
        assert_eq!(
            lost(6, &["a", "b", "c", "d", "e"], &[]),
            "changed 6 files on mini, not copied back; rerun with --local: a, b, c, d, e, \u{2026}"
        );
        assert_eq!(
            lost(2, &["a", "b"], &["lint", "test-x"]),
            "2 files changed on mini while this and lint and test-x ran there, not copied back; \
            if they are this run's, rerun with --local: a, b"
        );
        assert_eq!(
            lost(1, &["a\nb\u{1b}"], &[]),
            "changed 1 file on mini, not copied back; rerun with --local: a\\nb\\u{1b}",
            "one line, whatever a file is called"
        );
        assert_eq!(lost_files(&Value::Null, "mini"), None);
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
        let asked = json!({"path": copy});
        let unmarked = copy_changes(&daemon, &asked).await.unwrap_err();
        assert_eq!(unmarked.downcast_ref::<Coded>().unwrap().0, "bad_request", "nor looked at");
        fs::write(copy.join(MARKER), "").unwrap();
        drop(copy_changes(&daemon, &asked).await.unwrap());
        assert!(index_dir(&daemon.dir, &copy).join("index").exists(), "kept in the state dir");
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
        assert!(!index_dir(&daemon.dir, &copy).exists(), "and what was remembered of it");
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
            ("copies/one", MARKER),
            ("copies/one", "a.txt"),
            ("copies/deep/two", MARKER),
            ("neighbour/one", MARKER),
            ("neighbour/mine", "a.txt"),
            ("beside/one", MARKER),
            ("beside", "a.txt"),
            ("nested/one", MARKER),
            ("nested/one", "a.txt"),
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join(file), "").unwrap();
        }
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::create_dir_all(root.join("linked/one")).unwrap();
        symlink("../two", root.join("linked/two")).unwrap();
        fs::create_dir_all(root.join("checkout/.git")).unwrap();
        fs::create_dir_all(root.join("nested/one/.git")).unwrap();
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
            ("copies", true),
            ("neighbour", false),
            ("beside", false),
            ("nested", false),
            ("linked", false),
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
            "a missing, empty or marked dir or one of copies passes, any other is refused:\n{}",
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

    #[tokio::test]
    async fn a_sync_leaves_the_copies_inside_its_own_usable() {
        let (state, root, remote) = (scratch(), fs::canonicalize(repo()).unwrap(), here());
        let copy = scratch().join("copy");
        let synced = async |inner: &str| {
            sync(&state, &remote, &root.join(inner), &copy.join(inner)).await.unwrap();
        };
        synced("").await;
        fs::create_dir_all(root.join("inner")).unwrap();
        fs::write(root.join("inner/a.txt"), "a").unwrap();
        synced("inner").await;
        synced("").await;
        assert!(copy.join("inner").join(MARKER).exists(), "the inner marker survives --delete");
        synced("inner").await;

        for args in [
            &["commit", "-q", "--allow-empty", "-m", "first"][..],
            &["worktree", "add", "-q", "--detach", "linked"],
            &["worktree", "add", "-q", "--detach", "a[1]"],
            &["worktree", "add", "-q", "--detach", r"b\c"],
        ] {
            git_ok(&root, args);
        }
        let mut nested = nested_worktrees(&root);
        nested.sort();
        assert_eq!(nested, ["a[1]", r"b\c", "linked"], "not itself, nor a plain dir");
        for linked in &nested {
            synced(linked).await;
            fs::write(copy.join(linked).join("made.txt"), "by a run there").unwrap();
            fs::write(root.join(linked).join("new.txt"), "not synced yet").unwrap();
        }
        synced("").await;
        for linked in &nested {
            let there = copy.join(linked);
            assert!(there.join("made.txt").exists(), "{linked}'s copy is left alone");
            assert!(!there.join("new.txt").exists(), "{linked}'s own sync brings its files");
        }
        assert!(copy.join("inner/a.txt").exists(), "any other dir still syncs");
    }

    #[tokio::test]
    async fn a_copy_may_grow_around_the_copies_inside_it_but_not_around_other_files() {
        let (state, root, remote) = (scratch(), fs::canonicalize(repo()).unwrap(), here());
        git_ok(&root, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git_ok(&root, &["worktree", "add", "-q", "--detach", "wts/in"]);
        fs::write(root.join("wts/in/a.txt"), "a").unwrap();
        fs::write(root.join("b.txt"), "b").unwrap();
        let (copy, shared) = (scratch().join("copy"), scratch().join("shared"));
        for dest in [&copy, &shared] {
            sync(&state, &remote, &root.join("wts/in"), &dest.join("wts/in")).await.unwrap();
        }
        sync(&state, &remote, &root, &copy).await.unwrap();
        assert!(copy.join("b.txt").exists() && copy.join(MARKER).exists(), "inner, then outer");
        assert!(copy.join("wts/in").join(MARKER).exists(), "the inner one is still a copy");

        fs::write(shared.join("wts/notes.txt"), "mine").unwrap();
        let err = sync(&state, &remote, &root, &shared).await.unwrap_err();
        assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "sync_failed", "a file beside a copy");
        assert!(shared.join("wts/notes.txt").exists() && !shared.join("b.txt").exists());
    }

    #[tokio::test]
    async fn a_checkout_and_a_separate_one_inside_it_never_both_get_a_copy() {
        let (root, remote) = (fs::canonicalize(repo()).unwrap(), here());
        git_ok(&root, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git_ok(&root, &["worktree", "add", "-q", "--detach", "linked"]);
        for clone in ["clone", "clone/own", "ignored"] {
            fs::create_dir_all(root.join(clone)).unwrap();
            git_ok(&root.join(clone), &["init", "-q"]);
            git_ok(&root.join(clone), &["config", "core.excludesFile", "/dev/null"]);
        }
        for (file, text) in [
            (".gitignore", "ignored/\n"),
            (".git/info/exclude", "own/\n"),
            ("b.txt", "b"),
            ("linked/a.txt", "old"),
            ("ignored/a.txt", "old"),
            ("clone/a.txt", "old"),
            ("clone/own/a.txt", "old"),
        ] {
            fs::write(root.join(file), text).unwrap();
        }
        let inner = |name: &str| root.join(name);
        let text = |file: PathBuf| fs::read_to_string(file).unwrap_or_default();
        let clash = |synced: Result<()>| {
            let err = synced.unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "sync_failed");
            assert!(err.to_string().contains("was sent there first"), "says why: {err}");
        };

        let (state, copy) = (scratch(), scratch().join("copy"));
        for name in ["linked", "ignored"] {
            sync(&state, &remote, &inner(name), &copy.join(name)).await.unwrap();
            fs::write(inner(name).join("a.txt"), "new").unwrap();
        }
        sync(&state, &remote, &root, &copy).await.unwrap();
        for name in ["linked", "ignored"] {
            assert_eq!(text(copy.join(name).join("a.txt")), "old", "{name} is left alone");
        }
        assert_eq!(text(copy.join("clone/own/a.txt")), "old", "git doesn't look in a clone");
        fs::remove_dir_all(copy.join("clone")).unwrap();
        for name in ["clone", "clone/own"] {
            clash(sync(&state, &remote, &inner(name), &copy.join(name)).await);
        }
        assert!(!copy.join("clone").exists(), "refused before it is made there");

        let (first, held) = (scratch(), scratch().join("copy"));
        sync(&first, &remote, &inner("clone"), &held.join("clone")).await.unwrap();
        fs::write(inner("clone").join("a.txt"), "new").unwrap();
        fs::write(held.join("clone/made.txt"), "by a run there").unwrap();
        let before = text(first.join("remote.json"));
        clash(sync(&first, &remote, &root, &held).await);
        assert_eq!(text(held.join("clone/a.txt")), "old", "the inner copy is untouched");
        assert!(held.join("clone/made.txt").exists() && !held.join("b.txt").exists());
        assert_eq!(text(first.join("remote.json")), before, "nor is the ledger written");
        ledger(&first, |entries| {
            *entries.at_mut(&root.to_string_lossy()) = json!({"path": held, "synced_at": 1_i32});
        });
        sync(&first, &remote, &inner("clone"), &held.join("clone")).await.unwrap();

        let (both, race) = (scratch(), scratch().join("copy"));
        let (nested, target) = (inner("clone"), race.join("clone"));
        let (outer_ran, inner_ran) = tokio::join!(
            sync(&both, &remote, &root, &race),
            sync(&both, &remote, &nested, &target)
        );
        assert!(outer_ran.is_ok() != inner_ran.is_ok(), "one of two that start together");

        fs::remove_dir_all(inner("clone")).unwrap();
        sync(&first, &remote, &root, &held).await.unwrap();
        assert!(held.join("b.txt").exists(), "a clone that is gone here blocks nothing");
    }

    #[tokio::test]
    async fn what_a_private_list_ignores_is_never_a_lost_file() {
        let (root, copy, index) = (repo(), scratch().join("copy"), scratch().join("index"));
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        git_ok(&sub, &["init", "-q"]);
        for (file, text) in [
            (".git/global", "*.global\n"),
            (".git/info/exclude", ".env\nout/\n"),
            (".env", "here"),
            ("a.txt", "here"),
            ("sub/.gitignore", "*.log\n"),
            ("sub/.git/info/exclude", "own.txt\n"),
            ("sub/own.txt", "here"),
            ("sub/a.log", "here"),
            ("sub/a.global", "here"),
        ] {
            fs::write(root.join(file), text).unwrap();
        }
        fs::create_dir_all(copy.join("out")).unwrap();
        for file in [MARKER, ".env", "out/old"] {
            fs::write(copy.join(file), "from an earlier version").unwrap();
        }
        let look =
            |exclude: Option<String>| changes_since(&index, &copy, exclude.as_deref()).unwrap();
        sync(&scratch(), &here(), &root, &copy).await.unwrap();
        assert_eq!(look(excludes(&root)), [""; 0], "the first look remembers");

        fs::write(copy.join(".env"), "changed by a run").unwrap();
        fs::remove_file(copy.join("out/old")).unwrap();
        for file in ["out/new", "b.global", "sub/a.log", "sub/a.global"] {
            fs::write(copy.join(file), "made by a run").unwrap();
        }
        assert_eq!(look(None), [""; 0], "ignored here, so changed, deleted or created is no loss");
        fs::write(copy.join("sub/own.txt"), "changed by a run").unwrap();
        assert_eq!(look(None), ["sub/own.txt"], "a submodule's own private list isn't known there");

        fs::write(root.join(".git/info/exclude"), "a.txt\nout/\n").unwrap();
        sync(&scratch(), &here(), &root, &copy).await.unwrap();
        drop(look(excludes(&root)));
        fs::write(copy.join("a.txt"), "changed by a run").unwrap();
        assert_eq!(look(None), [""; 0], "copied before it was ignored");
    }
}
