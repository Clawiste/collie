use super::exec::inherit_stdio_only;
use super::history::{HISTORY, read_history};
use super::{At as _, Shared, common_dir, git, now_ms, repo_of, unix_ms, worktree};
use crate::eco::{self, Level, Source, Target};
use crate::logs::{self, Record};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::UNIX_EPOCH;
use tokio::task;

type Identity = (String, String, String);

/// A problem across branches: its file, kind and message, not its line, which the branch's edits
/// shift.
fn identity(i: &Value) -> Identity {
    let get = |key: &str| i[key].as_str().unwrap_or_default().to_owned();
    (get("path"), get("kind"), get("message"))
}

/// A problem within a run and across targets, whose builds of one version of a file agree on lines:
/// `identity` and where. The same message on two lines (`Force Unwrapping Violation`) is two
/// problems.
fn spot(i: &Value) -> (Identity, Option<u64>, Option<u64>) {
    (identity(i), i["line"].as_u64(), i["col"].as_u64())
}

/// Where `raw`, a path a tool printed, is in worktree `root` (resolved): relative to `root`, and
/// whether it was found. Tried as is or against the run's `dir` (an absolute path either way),
/// against `root`, then as the suffix of one tracked file (tuist prints paths relative to a
/// module). Unfound, it stays as printed. None outside the worktree (`DerivedData`,
/// `SourcePackages`).
fn resolve(
    raw: &str,
    dir: &Path,
    root: &Path,
    tracked: &mut Option<Vec<String>>,
) -> Option<(String, bool)> {
    let path = Path::new(raw);
    for candidate in [dir.join(path), root.join(path)] {
        if let Ok(real) = fs::canonicalize(&candidate) {
            return real
                .strip_prefix(root)
                .ok()
                .map(|rel| (rel.to_string_lossy().into_owned(), true));
        }
    }
    if path.is_absolute() {
        return None;
    }
    let files = tracked.get_or_insert_with(|| {
        git(root, &["ls-files"])
            .map(|text| text.lines().map(String::from).collect())
            .unwrap_or_default()
    });
    let mut hits = files.iter().filter(|file| *file == raw || file.ends_with(&format!("/{raw}")));
    match (hits.next(), hits.next()) {
        (Some(file), None) => Some((file.clone(), true)),
        _ => Some((raw.into(), false)),
    }
}

/// The build problems in a run's records (`eco::diagnostic`), once each (xcodebuild repeats a
/// warning per architecture and in its summary), in worktree `root` (resolved). With `build_only`,
/// the build's records only: an app's or a test run's own output reports no build problems. A
/// `failed` build with no error item gets one without a file (`path` empty, `line` null): its first
/// error record that isn't xcodebuild's `** … FAILED **` banner (a signing error, a crashed
/// compiler), else the banner, so a failed build never reads as clean.
pub(super) fn build_problems(
    recs: impl IntoIterator<Item = (String, Record)>,
    dir: &Path,
    root: &Path,
    build_only: bool,
    failed: bool,
) -> Vec<Value> {
    let (mut tracked, mut seen, mut items) = (None, HashSet::new(), vec![]);
    let mut first: Option<(String, String)> = None;
    for (cursor, record) in recs.into_iter().filter(|(_, record)| {
        record.level >= Level::Warn && (!build_only || record.source == Source::Build)
    }) {
        if record.source == Source::Build
            && record.level == Level::Error
            && first.as_ref().is_none_or(|(_, line)| {
                eco::failed_banner(line) && !eco::failed_banner(&record.line)
            })
        {
            first = Some((cursor.clone(), record.line.clone()));
        }
        let Some(mut i) = eco::diagnostic(&record.line) else {
            continue;
        };
        let Some((path, resolved)) =
            resolve(i.at("path").as_str().unwrap_or_default(), dir, root, &mut tracked)
        else {
            continue;
        };
        *i.at_mut("path") = path.into();
        *i.at_mut("resolved") = resolved.into();
        *i.at_mut("cursor") = cursor.as_str().into();
        if seen.insert(spot(&i)) {
            items.push(i);
        }
    }
    if failed && !items.iter().any(|i| i.at("kind") == "error") {
        let (cursor, message) = first.map_or_else(
            || (Value::Null, "the build failed".to_owned()),
            |(cursor, line)| {
                (cursor.into(), line.lines().next().unwrap_or_default().trim().to_owned())
            },
        );
        items.push(json!({
            "kind": "error", "rule": null, "path": "", "line": null, "col": null,
            "message": message, "resolved": false, "cursor": cursor
        }));
    }
    items
}

/// Writes ended run `id`'s build problems to `<id>.problems.json` beside its log, and their counts
/// to the process; written when there are none too, since a clean build is what retires a file's
/// warnings (`merge_problems`). Not for exec (targets only), nor a run already gone (stopped:
/// incomplete). Drops the worktree's TODO scan too, so the next `problems` scans again after the
/// build, as the pane does. `failed`: its build (or `[prepare]`) failed.
pub(super) async fn save_problems(
    daemon: &Shared,
    id: &str,
    target: &Target,
    build_only: bool,
    failed: bool,
) {
    if target.kind == "exec" {
        return;
    }
    let (log, dir) = (daemon.log_path(id), target.dir.clone());
    let kept = daemon.lock().procs.iter().any(|proc| proc.id == id);
    let found = task::spawn_blocking(move || {
        let root = worktree(&dir);
        let real_root = fs::canonicalize(&root).unwrap_or(root);
        SCANS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(path, _)| *path != real_root);
        kept.then(|| build_problems(logs::records(&log), &dir, &real_root, build_only, failed))
    });
    let Ok(Some(items)) = found.await else { return };
    let mut counts = json!({"error": 0_i32, "warning": 0_i32, "lint": 0_i32});
    for i in &items {
        let kind = i["kind"].as_str().unwrap_or("warning");
        *counts.at_mut(kind) =
            counts.at(kind).as_u64().unwrap_or_default().saturating_add(1).into();
    }
    {
        let mut st = daemon.lock();
        let Some(proc) = st.procs.iter_mut().find(|proc| proc.id == id) else {
            return;
        };
        proc.problems = Some(counts);
        drop(st);
    }
    if let Err(x) = fs::write(
        daemon.logs.join(format!("{id}.problems.json")),
        json!({"process": id, "items": items}).to_string(),
    ) {
        elog!("collie: couldn't write {id}'s problems: {x}");
    }
}

/// The current build problems from targets' runs (`runs`: each with its problems file, oldest
/// first), one item per `spot` with each run reporting it in `sources`, newest first. Per target
/// and file, the newest run that reported the file stands: an incremental Xcode build doesn't
/// re-emit the warnings of files it didn't compile. They go once the file is gone, or changed
/// (`mtime` of a run's file, Unix ms) with a later build of the target started after it. A failed
/// build's item without a file (`build_problems`) stands until the target's next run.
// ponytail: a warning that goes away because another file changed stays until its own file changes;
// a full rebuild or reading xcactivitylog would settle it.
fn merge_problems(
    runs: &[(Value, Value)],
    mtime: impl Fn(&Value, &str) -> Option<u64>,
) -> Vec<Value> {
    let text_of = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let target = |run: &Value| (text_of(&run["target"]), text_of(&run["dir"]));
    let mut latest: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for (i, (run, saved)) in runs.iter().enumerate() {
        for item in saved["items"].as_array().into_iter().flatten() {
            let (name, dir) = target(run);
            _ = latest.insert((name, dir, text_of(item.at("path"))), i);
        }
    }
    let (mut out, mut at): (Vec<Value>, HashMap<_, usize>) = (vec![], HashMap::new());
    for ((name, dir, path), i) in latest {
        let Some((run, file)) = runs.get(i) else {
            continue;
        };
        let later = || runs.iter().skip(i.saturating_add(1));
        if path.is_empty()
            && later().any(|(later_run, _)| target(later_run) == (name.clone(), dir.clone()))
        {
            continue;
        }
        let items: Vec<&Value> = file["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|it| it["path"] == path.as_str())
            .collect();
        if items.iter().any(|it| it["resolved"] == true) {
            let since = run["since"].as_u64().unwrap_or_default();
            let rebuilt = |edited: u64| {
                later().any(|(later_run, _)| {
                    target(later_run) == (name.clone(), dir.clone())
                        && later_run["stage"] != "unbuilt"
                        && later_run["since"].as_u64().is_some_and(|since_ms| since_ms > edited)
                })
            };
            match mtime(run, &path) {
                None => continue,
                Some(edited) if edited > since && rebuilt(edited) => continue,
                _ => {}
            }
        }
        for it in items {
            let src = json!({
                "target": name,
                "process": run["id"],
                "cursor": it["cursor"],
                "ended_at": run["ended_at"]
            });
            if let Some(&index) = at.get(&spot(it)) {
                if let Some(sources) =
                    out.get_mut(index).and_then(|item| item.at_mut("sources").as_array_mut())
                {
                    sources.push(src);
                }
            } else {
                let mut item = it.clone();
                if let Some(problem) = item.as_object_mut() {
                    drop(problem.remove("cursor"));
                }
                *item.at_mut("sources") = json!([src]);
                _ = at.insert(spot(it), out.len());
                out.push(item);
            }
        }
    }
    for sources in out.iter_mut().filter_map(|item| item.at_mut("sources").as_array_mut()) {
        sources.sort_by_key(|source| Reverse(source.at("ended_at").as_u64()));
    }
    out.sort_by_key(|i| (text_of(&i["path"]), i["line"].as_u64()));
    out
}

/// The branch a worktree's work is compared against: origin's default (`origin_head`), else the
/// first of `origin/main`, `origin/master`, `main`, `master` that `exists`.
fn pick_base(origin_head: Option<String>, exists: impl Fn(&str) -> bool) -> Option<String> {
    origin_head.or_else(|| {
        ["origin/main", "origin/master", "main", "master"]
            .into_iter()
            .find(|candidate| exists(candidate))
            .map(String::from)
    })
}

/// Whether a worktree is on the base branch itself, where nothing is new: its `branch` is the
/// base's `short` name, or, detached, its HEAD is the base's (`head_is_base`). A fresh branch at
/// the merge base isn't: its uncommitted edits are new.
fn is_base(branch: Option<&str>, short: Option<&str>, head_is_base: impl FnOnce() -> bool) -> bool {
    branch.map_or_else(head_is_base, |name| short == Some(name))
}

/// Line ranges (start, count) by path.
type Added = HashMap<String, Vec<(u64, u64)>>;

/// The lines `git diff -U0` adds, by path: from its `+++ b/<path>` and `@@ … +<start>[,<count>] @@`
/// lines, as (start, count) ranges.
fn added_lines(diff: &str) -> Added {
    let mut out: Added = HashMap::new();
    let mut path: Option<String> = None;
    for line in diff.lines() {
        if let Some(file) = line.strip_prefix("+++ ") {
            path = file.strip_prefix("b/").map(String::from);
        } else if let (Some(file), Some(hunk)) = (&path, line.strip_prefix("@@ ")) {
            let Some(plus) = hunk.split(' ').find_map(|w| w.strip_prefix('+')) else {
                continue;
            };
            let (start, count) = plus.split_once(',').unwrap_or((plus, "1"));
            if let (Ok(from), Ok(len)) = (start.parse(), count.parse()) {
                out.entry(file.clone()).or_default().push((from, len));
            }
        }
    }
    out
}

/// A `git grep -n` hit (`path:line:text`) as a todo: its first `TODO`, `FIXME` or `HACK` as a whole
/// word, and the text after it without leading `:` and spaces.
fn todo_item(hit: &str) -> Option<Value> {
    let (path, rest) = hit.split_once(':')?;
    let (line, text) = rest.split_once(':')?;
    let word =
        |neighbour: Option<char>| neighbour.is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
    let whole = |i: usize, tag: &str| {
        !word(text.get(..i).and_then(|before| before.chars().next_back()))
            && !word(text.get(i.saturating_add(tag.len())..).and_then(|after| after.chars().next()))
    };
    let hits = ["TODO", "FIXME", "HACK"]
        .into_iter()
        .flat_map(|tag| text.match_indices(tag).filter(move |(i, _)| whole(*i, tag)));
    let (col, tag) = hits.min_by_key(|(i, _)| *i)?;
    let message = text
        .get(col.saturating_add(tag.len())..)?
        .trim_start_matches(|ch: char| ch == ':' || ch.is_whitespace())
        .trim_end_matches("*/")
        .trim();
    let line_no: u64 = line.parse().ok()?;
    Some(json!({
        "kind": "todo", "tag": tag, "rule": null, "path": path, "resolved": true, "line": line_no,
        "col": col.saturating_add(1), "message": message, "sources": "scan"
    }))
}

/// `TODO`/`FIXME`/`HACK` in worktree `root`'s tracked text files: `{"scanned_at", "items",
/// "error"}`.
fn scan_todos(root: &Path) -> Value {
    let out = inherit_stdio_only(&mut Command::new("git"))
        .arg("-C")
        .arg(root)
        .args(["grep", "-n", "-I", "-w", "-E", "TODO|FIXME|HACK", "--"])
        .output();
    match out {
        // 1: no match.
        Ok(output) if output.status.success() || output.status.code() == Some(1) => {
            let items: Vec<Value> =
                String::from_utf8_lossy(&output.stdout).lines().filter_map(todo_item).collect();
            json!({"scanned_at": now_ms(), "items": items, "error": null})
        }
        Ok(output) => {
            let why = String::from_utf8_lossy(&output.stderr)
                .lines()
                .next()
                .unwrap_or_default()
                .trim_start_matches("fatal: ")
                .to_owned();
            json!({"scanned_at": now_ms(), "items": [], "error": why})
        }
        Err(err) => json!({"scanned_at": now_ms(), "items": [], "error": err.to_string()}),
    }
}

/// Each worktree's TODO scan this session, by its root; `problems` scans when there is none or on
/// `rescan`.
// ponytail: a static beside HISTORY rather than a `State` field; move it there if anything else
// needs it under the lock.
static SCANS: Mutex<Vec<(PathBuf, Value)>> = Mutex::new(Vec::new());

/// `root`'s TODO scan this session (`SCANS`), scanned when there is none or on `rescan`.
fn todo_scan(root: &Path, rescan: bool) -> Value {
    let cached = SCANS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(path, _)| *path == root)
        .map(|(_, scan)| scan.clone());
    match cached {
        Some(scan) if !rescan => scan,
        _ => {
            let scan = scan_todos(root);
            let mut scans = SCANS.lock().unwrap_or_else(PoisonError::into_inner);
            scans.retain(|(path, _)| *path != root);
            scans.push((root.to_path_buf(), scan.clone()));
            scan
        }
    }
}

/// `problems`' `base` (the default branch, the merge base with it, whether HEAD is on it), its
/// short name, and the lines this branch added since that merge base (uncommitted ones too) by
/// path: None on the default branch itself or without a merge base.
fn added_since_base(root: &Path) -> (Value, Option<String>, Option<Added>) {
    let base =
        pick_base(git(root, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]), |branch| {
            git(root, &["rev-parse", "--verify", "--quiet", branch]).is_some()
        });
    let merge_base = base.as_ref().and_then(|name| git(root, &["merge-base", name, "HEAD"]));
    let short = base
        .as_deref()
        .map(|name| name.strip_prefix("origin/").unwrap_or(name).to_owned());
    let branch = git(root, &["branch", "--show-current"]);
    let head_is_base = || {
        base.as_ref().is_some_and(|name| {
            git(root, &["rev-parse", "HEAD"]) == git(root, &["rev-parse", name])
        })
    };
    let on_base =
        merge_base.is_some() && is_base(branch.as_deref(), short.as_deref(), head_is_base);
    // ponytail: added lines are matched against a problem's line from its build, which edits since
    // may have shifted; and an untracked file isn't in the diff, so its problems never count as
    // new. The prefixes and unquoted paths `added_lines` reads, whatever the user's diff config.
    let diff = |mb: &str| {
        git(
            root,
            &[
                "-c",
                "core.quotePath=false",
                "diff",
                "-U0",
                "--no-color",
                "--no-ext-diff",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                mb,
                "--",
            ],
        )
    };
    let added = match (&merge_base, on_base) {
        (Some(mb), false) => Some(added_lines(&diff(mb).unwrap_or_default())),
        _ => None,
    };
    (json!({"ref": base, "merge_base": merge_base, "on_base": on_base}), short, added)
}

/// Each item's `new`: on a line `added` has, or without a file; null for all without `added`.
fn mark_new(items: &mut [Value], added: Option<&Added>) {
    for i in items {
        let ranges = added.map(|by_path| by_path.get(i.at("path").as_str().unwrap_or_default()));
        let line = i.at("line").as_u64().unwrap_or_default();
        let fileless = i.at("path") == "";
        *i.at_mut("new") = ranges
            .map(|found| {
                fileless
                    || found.is_some_and(|hunks| {
                        hunks.iter().any(|(start, len)| {
                            (*start..start.saturating_add(*len)).contains(&line)
                        })
                    })
            })
            .into();
    }
}

/// `items`' totals by kind.
fn count(items: &mut dyn Iterator<Item = &Value>) -> Value {
    let mut totals = json!({"error": 0_i32, "warning": 0_i32, "lint": 0_i32, "todo": 0_i32});
    for i in items {
        let kind = i["kind"].as_str().unwrap_or("warning");
        *totals.at_mut(kind) =
            totals.at(kind).as_u64().unwrap_or_default().saturating_add(1).into();
    }
    totals
}

/// Target `name`'s problems here (`items`) against `newest`, its base branch's newest build, and
/// `there_runs`, those builds' problems files: the kinds added and fixed.
fn against_base(
    newest: &Value,
    there_runs: &[(Value, Value)],
    items: &[Value],
    name: &str,
    linted: impl Fn(&Value) -> bool,
    mtime: impl Fn(&Path) -> Option<u64>,
) -> Value {
    // Each base run's files are in its own worktree.
    let dirs: HashSet<&str> =
        there_runs.iter().filter_map(|(base_run, _)| base_run["dir"].as_str()).collect();
    let roots: HashMap<&str, PathBuf> = dirs
        .into_iter()
        .map(|base_dir| (base_dir, worktree(Path::new(base_dir))))
        .collect();
    let there = merge_problems(there_runs, |base_run, path| {
        mtime(&roots.get(base_run["dir"].as_str()?)?.join(path))
    });
    let here: HashSet<_> = items
        .iter()
        .filter(|i| {
            !linted(i)
                && i["sources"]
                    .as_array()
                    .is_some_and(|sources| sources.iter().any(|source| source["target"] == name))
        })
        .map(identity)
        .collect();
    let unlinted: HashSet<_> = there.iter().filter(|i| !linted(i)).map(identity).collect();
    let tally = |ids: Vec<&(String, String, String)>| {
        let mut counts = serde_json::Map::new();
        for (_, kind, _) in ids {
            let n = counts.get(kind).and_then(Value::as_u64).unwrap_or_default().saturating_add(1);
            drop(counts.insert(kind.clone(), n.into()));
        }
        Value::Object(counts)
    };
    json!({
        "process": newest["id"],
        "ended_at": newest["ended_at"],
        "added": tally(here.difference(&unlinted).collect()),
        "fixed": tally(unlinted.difference(&here).collect())
    })
}

/// Where the worktree of `run` is below `root` (resolved), which its problems' paths are relative
/// to; None when `run` isn't `root`'s own. In git only a run of worktree `root` itself is, so one
/// of a worktree inside its folder isn't; outside git, or when `run` stored no worktree, any whose
/// dir is inside `root`.
fn own(run: &Value, root: &Path, in_git: bool) -> Option<PathBuf> {
    let real = |key: &str| fs::canonicalize(run[key].as_str()?).ok();
    let dir = real("dir").filter(|dir| dir.starts_with(root))?;
    let of_run = match (run["worktree"].is_null(), in_git) {
        (false, _) => real("worktree")?,
        (true, true) => root.to_path_buf(),
        (true, false) => dir,
    };
    let below = of_run.strip_prefix(root).ok()?;
    (!in_git || of_run == root).then(|| below.to_path_buf())
}

/// `problems`: the build problems of cwd's worktree's targets (`merge_problems`), its TODOs
/// (`scan_todos`), and which of them this branch added: on lines added since its merge base with
/// the default branch, uncommitted ones too, and a failed build's item without a file.
/// Per target, also what it reports here against the base branch's builds of it in this repo (any
/// worktree), merged the same way and compared without lines, which the branch's edits shift; TODO
/// lints, which the scan stands in for, on neither side.
pub(super) fn problems(daemon: &Shared, cwd: &Path, rescan: bool, only_new: bool) -> Value {
    // Not by its toplevel: a folder with a bare repo and its worktrees has none.
    let in_git = common_dir(cwd).is_some();
    let root = worktree(cwd);
    let real_root = fs::canonicalize(&root).unwrap_or(root);
    let history = {
        let _g = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
        read_history(&daemon.dir)
    };
    let file = |id: &Value| -> Option<Value> {
        serde_json::from_slice(
            &fs::read(daemon.logs.join(format!("{}.problems.json", id.as_str()?))).ok()?,
        )
        .ok()
    };
    let runs: Vec<(Value, Value)> = history
        .iter()
        .filter(|run| run["kind"] != "exec")
        .filter_map(|run| {
            let below = own(run, &real_root, in_git)?;
            let mut saved = file(&run["id"])?;
            for i in saved.at_mut("items").as_array_mut().into_iter().flatten() {
                if i.at("resolved") == true {
                    let path = below.join(i.at("path").as_str().unwrap_or_default());
                    *i.at_mut("path") = path.to_string_lossy().into();
                }
            }
            Some((run.clone(), saved))
        })
        .collect();
    let mtime = |path: &Path| {
        Some(unix_ms(
            fs::metadata(path).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?,
        ))
    };
    let mut items = merge_problems(&runs, |_, path| mtime(&real_root.join(path)));

    let scan = todo_scan(&real_root, rescan);
    let todos = scan.at("items").as_array().cloned().unwrap_or_default();
    let at = |i: &Value| (i["path"].clone(), i["line"].clone());
    // SwiftLint's TODO rule, at a TODO the scan has: the scan's item stands.
    let linted = |i: &Value| {
        i["kind"] == "lint"
            && (i["rule"] == "todo"
                || i["message"].as_str().is_some_and(|msg| msg.starts_with("Todo Violation")))
    };
    items.retain(|i| !(linted(i) && todos.iter().any(|todo| at(todo) == at(i))));
    items.extend(todos);

    let (mut base, short, added) = added_since_base(&real_root);
    mark_new(&mut items, added.as_ref());
    let mut builds = serde_json::Map::new();
    let repo = repo_of(&real_root);
    let mut repos: HashMap<String, String> = HashMap::new();
    let names: BTreeSet<String> = runs
        .iter()
        .filter_map(|(run, _)| run["target"].as_str().map(String::from))
        .collect();
    for name in names {
        let on_base_branch = |run: &&Value| {
            run["target"] == name.as_str()
                && run["kind"] != "exec"
                && short.is_some()
                && run["branch"].as_str() == short.as_deref()
        };
        let mut there_runs = vec![];
        for run in history.iter().filter(on_base_branch) {
            let Some(dir) = run["dir"].as_str() else {
                continue;
            };
            if *repos.entry(dir.into()).or_insert_with(|| repo_of(Path::new(dir))) == repo
                && let Some(saved) = file(&run["id"])
            {
                there_runs.push((run.clone(), saved));
            }
        }
        let newest = there_runs
            .iter()
            .rev()
            .find(|(run, _)| run["stage"] != "unbuilt")
            .map(|(run, _)| run.clone());
        drop(builds.insert(
            name.clone(),
            newest.map_or(Value::Null, |run| {
                against_base(&run, &there_runs, &items, &name, linted, mtime)
            }),
        ));
    }
    // After the comparison, which needs every item.
    if only_new {
        items.retain(|i| i["new"] == true);
    }
    let totals = count(&mut items.iter());
    let new_totals = added.is_some().then(|| count(&mut items.iter().filter(|i| i["new"] == true)));
    *base.at_mut("builds") = builds.into();
    json!({
        "root": real_root,
        "items": items,
        "totals": totals,
        "new_totals": new_totals,
        "base": base,
        "scan": {"scanned_at": scan.at("scanned_at"), "error": scan.at("error")},
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use crate::logs::LogFile;
    use std::fs::File;
    use std::slice;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio::sync::broadcast;
    use tokio::time;

    #[test]
    fn problems_stand_until_their_file_is_rebuilt_and_merge_across_targets() {
        let run = |id: &str, target: &str, since: u64, built: bool| {
            json!({
                "id": id, "target": target, "dir": "/w", "since": since, "ended_at": since + 1,
                "stage": if built { "built" } else { "unbuilt" }
            })
        };
        let item = |path: &str, kind: &str, line: u64| {
            json!({
                "kind": kind, "path": path, "resolved": true, "line": line, "col": 1_i32,
                "message": "m", "cursor": "x@0"
            })
        };
        let file = |items: Vec<Value>| json!({"items": items});
        let at = |mtime: u64| move |_: &Value, _: &str| Some(mtime);
        let warned = (run("a-1", "app", 10, true), file(vec![item("A.swift", "warning", 3)]));
        // A later no-op build (Xcode re-emits nothing for files it didn't compile) keeps them.
        let noop = (run("a-2", "app", 20, true), file(vec![]));
        assert_eq!(merge_problems(&[warned.clone(), noop.clone()], at(5)).len(), 1);
        // The file changed (15) and a build started after that (20) without reporting it: fixed.
        assert_eq!(merge_problems(&[warned.clone(), noop], at(15)), Vec::<Value>::new());
        assert_eq!(
            merge_problems(slice::from_ref(&warned), at(15)).len(),
            1,
            "changed, not rebuilt yet"
        );
        assert!(
            merge_problems(slice::from_ref(&warned), |_, _| None).is_empty(),
            "the file is gone"
        );
        // A failed build's errors show.
        let failed = (run("a-3", "app", 30, false), file(vec![item("B.swift", "error", 1)]));
        let kinds: Vec<_> = merge_problems(&[warned.clone(), failed], at(5))
            .iter()
            .map(|i| i["kind"].clone())
            .collect();
        assert_eq!(kinds, ["warning", "error"]);
        // The same problem from three targets is one item, its sources newest first.
        let tests = (run("t-1", "tests", 30, true), file(vec![item("A.swift", "warning", 3)]));
        let ui = (run("u-1", "ui", 20, true), file(vec![item("A.swift", "warning", 3)]));
        let merged = merge_problems(&[warned.clone(), tests, ui], at(5));
        assert_eq!(merged.len(), 1);
        let sources: Vec<_> = merged[0]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|source| source["target"].clone())
            .collect();
        assert_eq!(sources, [json!("tests"), json!("ui"), json!("app")]);
        // The same message on another line is another problem.
        let twice = (
            run("a-4", "app", 40, true),
            file(vec![item("A.swift", "warning", 2), item("A.swift", "warning", 3)]),
        );
        assert_eq!(merge_problems(&[warned, twice], at(5)).len(), 2);
    }

    #[tokio::test]
    async fn a_runs_problems_are_its_builds_once_each_and_a_stopped_run_writes_none() {
        let root = fs::canonicalize(scratch()).unwrap();
        let rec = |source, line: &str| {
            (
                "p@0".to_owned(),
                Record {
                    ts: 0,
                    source,
                    level: Level::Warn,
                    line: line.into(),
                },
            )
        };
        let recs = [
            rec(Source::Build, "Sources/A.swift:3:5: warning: unused"),
            rec(Source::Build, "Sources/A.swift:3:5: warning: unused"),
            rec(Source::Build, "Sources/A.swift:9:5: warning: unused"),
            rec(Source::Build, "/elsewhere/DerivedData/B.swift:1:1: warning: theirs"),
            rec(Source::Stdout, "Sources/C.swift:1:1: warning: the app's own output"),
        ];
        let items = build_problems(recs.clone(), &root, &root, true, false);
        let found = items
            .iter()
            .map(|i| (i["path"].clone(), i["resolved"].clone(), i["line"].clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [
                (json!("Sources/A.swift"), json!(false), json!(3_i32)),
                (json!("Sources/A.swift"), json!(false), json!(9_i32))
            ],
            "a repeat is one; the same message on another line isn't"
        );
        assert_eq!(
            build_problems(recs, &root, &root, false, false).len(),
            3,
            "a task without a build: all its output"
        );
        // Stopped: the process is gone by the time its problems would be saved.
        let logs = scratch();
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: logs.clone(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let target = Target {
            name: "app".into(),
            ecosystem: "xcode".into(),
            dir: root.clone(),
            kind: "app".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        // Opening a pipe to read it never ends here, so this shows that nothing does.
        let made = Command::new("mkfifo").arg(daemon.log_path("gone")).status();
        assert!(made.expect("this test needs mkfifo").success());
        let saving = save_problems(&daemon, "gone", &target, true, false);
        let saved = time::timeout(Duration::from_secs(20), saving).await;
        if saved.is_err() {
            drop(File::options().read(true).write(true).open(daemon.log_path("gone")).unwrap());
        }
        assert!(saved.is_ok(), "the log of a run that is gone isn't read");
        assert!(!logs.join("gone.problems.json").exists());
    }

    #[tokio::test]
    async fn a_build_that_failed_without_a_file_has_one_error_item_until_the_next_run() {
        let root = fs::canonicalize(scratch()).unwrap();
        let rec = |at: &str, level, line: &str| {
            (
                at.to_owned(),
                Record {
                    ts: 0,
                    source: Source::Build,
                    level,
                    line: line.into(),
                },
            )
        };
        let signing = [
            rec("p@0", Level::Warn, "Sources/A.swift:3:5: warning: unused"),
            rec(
                "p@1",
                Level::Error,
                "error: Signing for \"Demo\" requires a development team. Select a development \
                team in the Signing & Capabilities editor.",
            ),
            rec("p@2", Level::Error, "** TEST BUILD FAILED **"),
        ];
        let items = build_problems(signing.clone(), &root, &root, true, true);
        let fileless: Vec<_> = items
            .iter()
            .filter(|i| i["path"] == "")
            .map(|i| (i["kind"].clone(), i["line"].clone(), i["cursor"].clone()))
            .collect();
        assert_eq!(
            fileless,
            [(json!("error"), Value::Null, json!("p@1"))],
            "the first error line, not the banner: {items:#?}"
        );
        let banner = build_problems([signing[2].clone()], &root, &root, true, true);
        assert_eq!(
            (banner.len(), &banner[0]["message"]),
            (1, &json!("** TEST BUILD FAILED **")),
            "the banner when it is all there is"
        );
        let after = [signing[2].clone(), signing[1].clone()];
        assert_eq!(
            build_problems(after, &root, &root, true, true)[0]["cursor"],
            "p@1",
            "an error after the banner still says why"
        );
        assert!(
            build_problems(signing.clone(), &root, &root, true, false)
                .iter()
                .all(|i| i["path"] != ""),
            "a build that succeeded: a stray error line is no item"
        );
        let placed = [
            rec("p@0", Level::Error, "Sources/A.swift:3:5: error: cannot find 'x' in scope"),
            signing[2].clone(),
        ];
        assert_eq!(
            build_problems(placed, &root, &root, true, true).len(),
            1,
            "a filed error already says why"
        );
        let logs = scratch();
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: logs.clone(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let target = Target {
            name: "app".into(),
            ecosystem: "xcode".into(),
            dir: root.clone(),
            kind: "app".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        let mut log = LogFile::open(&daemon.log_path("failed")).unwrap();
        for (_, record) in &signing {
            _ = log.append(record);
        }
        daemon.lock().procs.push(my_app("failed", vec![], &Lease::default(), false));
        save_problems(&daemon, "failed", &target, true, true).await;
        let problems = daemon.lock().procs[0].problems.clone();
        assert_eq!(problems, Some(json!({"error": 1_i32, "warning": 1_i32, "lint": 0_i32})));
    }

    #[test]
    fn a_fileless_error_item_goes_with_the_targets_next_run() {
        let run = |id: &str, since: u64| {
            json!({
                "id": id, "target": "Demo", "dir": "/w", "since": since, "stage": "unbuilt"
            })
        };
        let failed = json!({"items": [{
            "kind": "error", "path": "", "line": null, "col": null, "message": "x",
            "resolved": false, "cursor": "a@1"
        }]});
        assert_eq!(
            merge_problems(&[(run("a", 1), failed.clone())], |_, _| None).len(),
            1,
            "it stands"
        );
        assert!(
            merge_problems(
                &[(run("a", 1), failed), (run("b", 2), json!({"items": []}))],
                |_, _| None
            )
            .is_empty(),
            "the target's next run retires it"
        );
    }

    #[test]
    fn a_branch_is_compared_with_the_default_and_its_added_lines() {
        assert_eq!(
            pick_base(Some("origin/develop".into()), |_| true).as_deref(),
            Some("origin/develop")
        );
        assert_eq!(
            pick_base(None, |branch| branch == "master" || branch == "main").as_deref(),
            Some("main")
        );
        assert_eq!(pick_base(None, |_| false), None);
        assert!(is_base(Some("develop"), Some("develop"), || false));
        assert!(
            !is_base(Some("feat/x"), Some("develop"), || true),
            "a fresh branch at the merge base: its edits are new"
        );
        assert!(
            is_base(None, Some("develop"), || true) && !is_base(None, Some("develop"), || false),
            "detached: at the base's HEAD only"
        );
        let diff = include_str!("../../tests/fixtures/added-lines.diff");
        let added = added_lines(diff);
        assert_eq!(added["a.rs"], [(2, 2), (11, 1), (21, 0)]);
        assert!(!added.contains_key("gone.rs"));
        let hit = todo_item("a.rs:3:    // TODO(jan): fix: this */").unwrap();
        assert_eq!(
            (&hit["tag"], &hit["col"], &hit["message"]),
            (&json!("TODO"), &json!(8_i32), &json!("(jan): fix: this"))
        );
        assert!(todo_item("a.rs:1:TODOS and todo").is_none(), "whole words, case-sensitive");
    }
}
