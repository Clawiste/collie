use super::exec::{exec, inherit_stdio_only};
use super::output::{Sink, emit};
use super::remote::moved;
use super::update::{REQUEST, prepare_id};
use super::{Shared, St, coded, now_ms, unix_ms};
use crate::eco::{self, Ecosystem, Level, Source};
use crate::logs::{LogFile, Record};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;
use tokio::process::Command as AsyncCommand;
use tokio::sync::Mutex as AsyncMutex;

/// Serialises `[prepare]` runs and `prepared.json`: two builds in one repo mustn't generate its
/// project at once.
// ponytail: one lock for every repo; per repo if prepares in different repos queue behind each
// other noticeably.
pub(super) static PREPARE: AsyncMutex<()> = AsyncMutex::const_new(());

/// A `[prepare]`'s last success, in `prepared.json` in the state dir by the declaring dir.
#[derive(Serialize, Deserialize)]
struct Prepared {
    at: u64,
    matches: BTreeSet<String>,
}

/// The paths `watch` names, those of them that a wildcard matched, as `prepared.json` keeps
/// them, and a warning for each entry that matches nothing.
fn watched(root: &Path, watch: &[String]) -> (Vec<PathBuf>, BTreeSet<String>, Vec<String>) {
    let (mut paths, mut matches, mut warnings) = (vec![], BTreeSet::new(), vec![]);
    for entry in watch {
        let found = eco::watch_matches(root, entry);
        if entry.contains('*') {
            matches.extend(found.iter().map(|path| path.to_string_lossy().into_owned()));
        }
        if found.is_empty() {
            warnings.push(eco::watch_warning(root, entry));
        }
        paths.extend(found);
    }
    (paths, matches, warnings)
}

/// The `[prepare]` covering `dir` when it is due.
pub(super) fn prepare_due(state: &Path, dir: &Path) -> Result<Option<(PathBuf, eco::Prepare)>> {
    Ok(eco::prepare_of(dir)?.filter(|(root, prep)| {
        is_due(state, root, prep, || {
            let (paths, matches, _) = watched(root, &prep.watch);
            (paths, matches)
        })
    }))
}

/// Whether `root`'s `prep` never succeeded, has no `watch`, or since it last did, a watched path
/// changed or a wildcard's matches did.
fn is_due(
    state: &Path,
    root: &Path,
    prep: &eco::Prepare,
    now: impl FnOnce() -> (Vec<PathBuf>, BTreeSet<String>),
) -> bool {
    let stamps: HashMap<String, Prepared> = fs::read(state.join("prepared.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let changed = |paths: &[PathBuf], at: u64| {
        let newest = eco::newest_change(root, paths);
        newest.is_some_and(|time| unix_ms(time.duration_since(UNIX_EPOCH).unwrap_or_default()) > at)
    };
    stamps.get(&*root.to_string_lossy()).is_none_or(|last| {
        let (paths, matches) = now();
        prep.watch.is_empty() || last.matches != matches || changed(&paths, last.at)
    })
}

/// Records that `root`'s `[prepare]` succeeded now. Taken at the end, not the start: the command
/// itself may write under a watched dir (`tuist generate` writes each module's `.xcodeproj`).
pub(super) fn prepared(state: &Path, root: &Path, watch: &[String]) {
    let path = state.join("prepared.json");
    let mut stamps: HashMap<String, Prepared> = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let (_, matches, _) = watched(root, watch);
    drop(stamps.insert(root.to_string_lossy().into(), Prepared { at: now_ms(), matches }));
    if let Err(err) = fs::write(&path, json!(stamps).to_string()) {
        elog!("collie: couldn't write {}: {err}", path.display());
    }
}

/// Runs the `[prepare]` covering `dir` when due, logged as build output of process `id`, after a
/// warning for each `watch` entry that matches nothing; Err with its exit (None: it couldn't run)
/// when it fails.
pub(super) async fn prepare(
    daemon: &Shared,
    id: &str,
    log: &Mutex<LogFile>,
    ecosystem: &dyn Ecosystem,
    dir: &Path,
    env: &HashMap<String, String>,
) -> Result<(), Option<ExitStatus>> {
    let _g = PREPARE.lock().await;
    let say = |level, line: String| {
        emit(
            daemon,
            id,
            log,
            Record {
                ts: now_ms(),
                source: Source::Build,
                level,
                line,
            },
        );
    };
    let (root, prep) = match eco::prepare_of(dir) {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(()),
        Err(x) => {
            say(Level::Error, format!("collie: {x:#}"));
            return Err(None);
        }
    };
    let (paths, matches, warnings) = watched(&root, &prep.watch);
    for warning in warnings {
        say(Level::Warn, format!("collie: {warning}"));
    }
    if !is_due(&daemon.dir, &root, &prep, || (paths, matches)) {
        return Ok(());
    }
    say(Level::Info, format!("collie: prepare: {} (in {})", prep.cmd, root.display()));
    let mut cmd = Command::new("sh");
    _ = cmd.args(["-c", &prep.cmd]).current_dir(&root);
    let status = exec(Sink { daemon, id, log, ecosystem }, cmd, env, None, St::Building)
        .await
        .map(|(exit, _)| exit);
    if status.is_none() && moved(daemon, id) {
        return Err(None);
    }
    if !status.is_some_and(|exit| exit.success()) {
        say(Level::Error, "collie: prepare failed; the build didn't start".into());
        return Err(status);
    }
    prepared(&daemon.dir, &root, &prep.watch);
    Ok(())
}

/// Runs the `[prepare]` covering `cwd` when due, outside any process (there is no target to log
/// under yet), with `params`'s env. False when none is due; error `prepare_failed` with its
/// output's tail when it fails.
pub(super) async fn prepare_up_front(daemon: &Shared, cwd: &Path, params: &Value) -> Result<bool> {
    let _g = PREPARE.lock().await;
    let Some((root, prep)) = prepare_due(&daemon.dir, cwd)? else {
        return Ok(false);
    };
    let env: HashMap<String, String> =
        serde_json::from_value(params["env"].clone()).unwrap_or_default();
    let mut cmd = AsyncCommand::new("sh");
    _ = inherit_stdio_only(cmd.as_std_mut());
    let id = REQUEST.try_with(|key| prepare_id(*key)).unwrap_or_default();
    _ = cmd
        .args(["-c", &prep.cmd])
        .current_dir(&root)
        .envs(env)
        .env("COLLIE_RUN", id)
        .stdin(Stdio::null());
    let out = cmd.output().await.with_context(|| format!("prepare: {}", prep.cmd))?;
    if !out.status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        let mut tail: Vec<&str> = text.lines().rev().take(20).collect();
        tail.reverse();
        bail!(coded(
            "prepare_failed",
            format!(
                "prepare `{}` in {} failed ({}):\n{}",
                prep.cmd,
                root.display(),
                out.status,
                tail.join("\n")
            )
        ));
    }
    prepared(&daemon.dir, &root, &prep.watch);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::testkit::scratch;
    use std::fs::File;
    use std::time::{Duration, SystemTime};

    fn project(watch: &str, files: &[&str]) -> (PathBuf, PathBuf) {
        let (state, root) = (scratch(), scratch());
        let toml = format!("[prepare]\ncmd = \"true\"\nwatch = {watch}\n");
        fs::write(root.join("collie.toml"), toml).unwrap();
        for file in files {
            add(&root, file);
        }
        (state, root)
    }

    fn add(root: &Path, file: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    fn touch(path: &Path, time: SystemTime) {
        File::open(path).unwrap().set_modified(time).unwrap();
    }

    fn due(state: &Path, root: &Path) -> bool {
        prepare_due(state, root).unwrap().is_some()
    }

    fn succeed(state: &Path, root: &Path) {
        let (_, prep) = eco::prepare_of(root).unwrap().unwrap();
        prepared(state, root, &prep.watch);
        assert!(!due(state, root), "just prepared, nothing changed");
    }

    #[test]
    fn a_new_or_removed_wildcard_match_makes_prepare_due_whatever_its_time() {
        let watch = r#"["Projects/*/Project.swift", "Projects/*/Resources"]"#;
        let (state, root) = project(watch, &["Projects/Cart/Project.swift"]);
        assert!(due(&state, &root), "never prepared");
        succeed(&state, &root);
        add(&root, "Projects/Shop/Project.swift");
        touch(&root.join("Projects/Shop/Project.swift"), UNIX_EPOCH);
        assert!(due(&state, &root), "a new match with an old modification time");
        succeed(&state, &root);
        fs::remove_file(root.join("Projects/Cart/Project.swift")).unwrap();
        assert!(due(&state, &root), "a removed match");
        succeed(&state, &root);
        fs::create_dir_all(root.join("Projects/Shop/Resources")).unwrap();
        touch(&root.join("Projects/Shop/Resources"), UNIX_EPOCH);
        assert!(due(&state, &root), "a new matched directory with an old modification time");
    }

    #[test]
    fn a_change_under_a_matched_directory_makes_prepare_due_and_a_neighbour_does_not() {
        let watch = r#"["Projects/*/Resources"]"#;
        let (state, root) = project(watch, &["Projects/Cart/Resources/deep/a.png"]);
        succeed(&state, &root);
        let later = SystemTime::now() + Duration::from_mins(1);
        for neighbour in [
            "Projects/notes.txt",
            "Projects/Cart/Cart.swift",
            "Projects/.x/Resources",
        ] {
            add(&root, neighbour);
            touch(&root.join(neighbour), later);
        }
        for parent in ["Projects", "Projects/Cart"] {
            touch(&root.join(parent), later);
        }
        assert!(!due(&state, &root), "nothing that matches changed");
        touch(&root.join("Projects/Cart/Resources/deep/a.png"), later);
        assert!(due(&state, &root), "a file under a matched directory changed");
    }

    #[test]
    fn a_new_or_removed_match_at_any_depth_makes_prepare_due_and_a_deep_neighbour_does_not() {
        let watch = r#"["Projects/**/Project.swift"]"#;
        let (state, root) = project(watch, &["Projects/Cart/Project.swift"]);
        succeed(&state, &root);
        let later = SystemTime::now() + Duration::from_mins(1);
        let neighbour = "Projects/Features/Shop/Sources/Shop.swift";
        add(&root, neighbour);
        for path in Path::new(neighbour).ancestors() {
            touch(&root.join(path), later);
        }
        assert!(!due(&state, &root), "nothing that matches changed");
        let deep = root.join("Projects/Features/Shop/Project.swift");
        add(&root, "Projects/Features/Shop/Project.swift");
        touch(&deep, UNIX_EPOCH);
        assert!(due(&state, &root), "a new deep match with an old modification time");
        succeed(&state, &root);
        touch(&deep, later);
        assert!(due(&state, &root), "a deep match changed");
        touch(&deep, UNIX_EPOCH);
        assert!(!due(&state, &root), "as it was when prepared");
        fs::remove_file(deep).unwrap();
        assert!(due(&state, &root), "a removed deep match");
    }

    #[test]
    fn deleting_an_exact_entry_does_not_make_prepare_due() {
        let (state, root) =
            project(r#"["Package.resolved", "src"]"#, &["Package.resolved", "src/a"]);
        succeed(&state, &root);
        fs::remove_file(root.join("Package.resolved")).unwrap();
        assert!(!due(&state, &root));
        touch(&root.join("src/a"), SystemTime::now() + Duration::from_mins(1));
        assert!(due(&state, &root), "a change to one still does");
    }

    #[test]
    fn a_prepared_json_of_bare_times_makes_prepare_due_once() {
        let (state, root) = project(r#"["src"]"#, &["src/a"]);
        let old = json!({&*root.to_string_lossy(): now_ms()});
        fs::write(state.join("prepared.json"), old.to_string()).unwrap();
        assert!(due(&state, &root));
        succeed(&state, &root);
    }
}
