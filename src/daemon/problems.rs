use super::history::{HISTORY, read_history, records};
use super::{At as _, D, git, now_ms, repo_of, unix_ms, worktree};
use crate::eco::{self, Level, Source, Target};
use crate::logs::Record;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

type Identity = (String, String, String);

/// A problem across branches: its file, kind and message, not its line, which the branch's edits
/// shift.
fn identity(i: &Value) -> Identity {
    let s = |k: &str| i[k].as_str().unwrap_or_default().to_owned();
    (s("path"), s("kind"), s("message"))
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
    let p = Path::new(raw);
    for c in [dir.join(p), root.join(p)] {
        if let Ok(c) = std::fs::canonicalize(&c) {
            return c.strip_prefix(root).ok().map(|r| (r.to_string_lossy().into_owned(), true));
        }
    }
    if p.is_absolute() {
        return None;
    }
    let files = tracked.get_or_insert_with(|| {
        git(root, &["ls-files"])
            .map(|s| s.lines().map(String::from).collect())
            .unwrap_or_default()
    });
    let mut hits = files.iter().filter(|f| *f == raw || f.ends_with(&format!("/{raw}")));
    match (hits.next(), hits.next()) {
        (Some(f), None) => Some((f.clone(), true)),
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
    recs: &[(String, Record)],
    dir: &Path,
    root: &Path,
    build_only: bool,
    failed: bool,
) -> Vec<Value> {
    let (mut tracked, mut seen, mut items) = (None, HashSet::new(), vec![]);
    for (cursor, r) in recs
        .iter()
        .filter(|(_, r)| r.level >= Level::Warn && (!build_only || r.source == Source::Build))
    {
        let Some(mut i) = eco::diagnostic(&r.line) else {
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
        let errors: Vec<&(String, Record)> = recs
            .iter()
            .filter(|(_, r)| r.source == Source::Build && r.level == Level::Error)
            .collect();
        let first = errors
            .iter()
            .find(|(_, r)| !eco::failed_banner(&r.line))
            .or_else(|| errors.first());
        let (cursor, message) = first.map_or_else(
            || (Value::Null, "the build failed".to_owned()),
            |(c, r)| {
                (c.as_str().into(), r.line.lines().next().unwrap_or_default().trim().to_owned())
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
pub(super) async fn save_problems(d: &D, id: &str, t: &Target, build_only: bool, failed: bool) {
    if t.kind == "exec" {
        return;
    }
    let (log, pid, dir) = (d.log_path(id), id.to_owned(), t.dir.clone());
    let found = tokio::task::spawn_blocking(move || {
        let root = worktree(&dir);
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        SCANS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(r, _)| *r != root);
        build_problems(&records(&log, &pid), &dir, &root, build_only, failed)
    });
    let Ok(items) = found.await else { return };
    let mut counts = json!({"error": 0_i32, "warning": 0_i32, "lint": 0_i32});
    for i in &items {
        let k = i["kind"].as_str().unwrap_or("warning");
        *counts.at_mut(k) = counts.at(k).as_u64().unwrap_or_default().saturating_add(1).into();
    }
    {
        let mut st = d.lock();
        let Some(p) = st.procs.iter_mut().find(|p| p.id == id) else {
            return;
        };
        p.problems = Some(counts);
        drop(st);
    }
    if let Err(x) = std::fs::write(
        d.logs.join(format!("{id}.problems.json")),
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
    let s = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let target = |r: &Value| (s(&r["target"]), s(&r["dir"]));
    let mut latest: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for (i, (r, f)) in runs.iter().enumerate() {
        for item in f["items"].as_array().into_iter().flatten() {
            let (name, dir) = target(r);
            _ = latest.insert((name, dir, s(item.at("path"))), i);
        }
    }
    let (mut out, mut at): (Vec<Value>, HashMap<_, usize>) = (vec![], HashMap::new());
    for ((name, dir, path), i) in latest {
        let Some((run, file)) = runs.get(i) else {
            continue;
        };
        let later = || runs.iter().skip(i.saturating_add(1));
        if path.is_empty() && later().any(|(r, _)| target(r) == (name.clone(), dir.clone())) {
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
            let rebuilt = |m: u64| {
                later().any(|(r, _)| {
                    target(r) == (name.clone(), dir.clone())
                        && r["stage"] != "unbuilt"
                        && r["since"].as_u64().is_some_and(|since_ms| since_ms > m)
                })
            };
            match mtime(run, &path) {
                None => continue,
                Some(m) if m > since && rebuilt(m) => continue,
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
            if let Some(&k) = at.get(&spot(it)) {
                if let Some(sources) =
                    out.get_mut(k).and_then(|o| o.at_mut("sources").as_array_mut())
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
        sources.sort_by_key(|source| std::cmp::Reverse(source.at("ended_at").as_u64()));
    }
    out.sort_by_key(|i| (s(&i["path"]), i["line"].as_u64()));
    out
}

/// The branch a worktree's work is compared against: origin's default (`origin_head`), else the
/// first of `origin/main`, `origin/master`, `main`, `master` that `exists`.
fn pick_base(origin_head: Option<String>, exists: impl Fn(&str) -> bool) -> Option<String> {
    origin_head.or_else(|| {
        ["origin/main", "origin/master", "main", "master"]
            .into_iter()
            .find(|b| exists(b))
            .map(String::from)
    })
}

/// Whether a worktree is on the base branch itself, where nothing is new: its `branch` is the
/// base's `short` name, or, detached, its HEAD is the base's (`head_is_base`). A fresh branch at
/// the merge base isn't: its uncommitted edits are new.
fn is_base(branch: Option<&str>, short: Option<&str>, head_is_base: impl FnOnce() -> bool) -> bool {
    branch.map_or_else(head_is_base, |b| short == Some(b))
}

/// Line ranges (start, count) by path.
type Added = HashMap<String, Vec<(u64, u64)>>;

/// The lines `git diff -U0` adds, by path: from its `+++ b/<path>` and `@@ … +<start>[,<count>] @@`
/// lines, as (start, count) ranges.
fn added_lines(diff: &str) -> Added {
    let mut out: Added = HashMap::new();
    let mut path: Option<String> = None;
    for l in diff.lines() {
        if let Some(p) = l.strip_prefix("+++ ") {
            path = p.strip_prefix("b/").map(String::from);
        } else if let (Some(p), Some(h)) = (&path, l.strip_prefix("@@ ")) {
            let Some(plus) = h.split(' ').find_map(|w| w.strip_prefix('+')) else {
                continue;
            };
            let (start, count) = plus.split_once(',').unwrap_or((plus, "1"));
            if let (Ok(s), Ok(c)) = (start.parse(), count.parse()) {
                out.entry(p.clone()).or_default().push((s, c));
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
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let whole = |i: usize, tag: &str| {
        !word(text.get(..i).and_then(|s| s.chars().next_back()))
            && !word(text.get(i.saturating_add(tag.len())..).and_then(|s| s.chars().next()))
    };
    let hits = ["TODO", "FIXME", "HACK"]
        .into_iter()
        .flat_map(|tag| text.match_indices(tag).filter(move |(i, _)| whole(*i, tag)));
    let (col, tag) = hits.min_by_key(|(i, _)| *i)?;
    let message = text
        .get(col.saturating_add(tag.len())..)?
        .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
        .trim_end_matches("*/")
        .trim();
    let line: u64 = line.parse().ok()?;
    Some(json!({
        "kind": "todo", "tag": tag, "rule": null, "path": path, "resolved": true, "line": line,
        "col": col.saturating_add(1), "message": message, "sources": "scan"
    }))
}

/// `TODO`/`FIXME`/`HACK` in worktree `root`'s tracked text files: `{"scanned_at", "items",
/// "error"}`.
fn scan_todos(root: &Path) -> Value {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["grep", "-n", "-I", "-w", "-E", "TODO|FIXME|HACK", "--"])
        .output();
    match out {
        // 1: no match.
        Ok(o) if o.status.success() || o.status.code() == Some(1) => {
            let items: Vec<Value> =
                String::from_utf8_lossy(&o.stdout).lines().filter_map(todo_item).collect();
            json!({"scanned_at": now_ms(), "items": items, "error": null})
        }
        Ok(o) => {
            let why = String::from_utf8_lossy(&o.stderr)
                .lines()
                .next()
                .unwrap_or_default()
                .trim_start_matches("fatal: ")
                .to_owned();
            json!({"scanned_at": now_ms(), "items": [], "error": why})
        }
        Err(e) => json!({"scanned_at": now_ms(), "items": [], "error": e.to_string()}),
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
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(r, _)| *r == root)
        .map(|(_, s)| s.clone());
    match cached {
        Some(s) if !rescan => s,
        _ => {
            let s = scan_todos(root);
            let mut scans = SCANS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            scans.retain(|(r, _)| *r != root);
            scans.push((root.to_path_buf(), s.clone()));
            s
        }
    }
}

/// `problems`' `base` (the default branch, the merge base with it, whether HEAD is on it), its
/// short name, and the lines this branch added since that merge base (uncommitted ones too) by
/// path: None on the default branch itself or without a merge base.
fn added_since_base(root: &Path) -> (Value, Option<String>, Option<Added>) {
    let base =
        pick_base(git(root, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]), |b| {
            git(root, &["rev-parse", "--verify", "--quiet", b]).is_some()
        });
    let merge_base = base.as_ref().and_then(|b| git(root, &["merge-base", b, "HEAD"]));
    let short = base.as_deref().map(|b| b.strip_prefix("origin/").unwrap_or(b).to_owned());
    let branch = git(root, &["branch", "--show-current"]);
    let head_is_base = || {
        base.as_ref()
            .is_some_and(|b| git(root, &["rev-parse", "HEAD"]) == git(root, &["rev-parse", b]))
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
        let ranges = added.map(|a| a.get(i.at("path").as_str().unwrap_or_default()));
        let line = i.at("line").as_u64().unwrap_or_default();
        let fileless = i.at("path") == "";
        *i.at_mut("new") = ranges
            .map(|r| {
                fileless
                    || r.is_some_and(|r| {
                        r.iter().any(|(s, c)| (*s..s.saturating_add(*c)).contains(&line))
                    })
            })
            .into();
    }
}

/// `items`' totals by kind.
fn count(items: &mut dyn Iterator<Item = &Value>) -> Value {
    let mut t = json!({"error": 0_i32, "warning": 0_i32, "lint": 0_i32, "todo": 0_i32});
    for i in items {
        let k = i["kind"].as_str().unwrap_or("warning");
        *t.at_mut(k) = t.at(k).as_u64().unwrap_or_default().saturating_add(1).into();
    }
    t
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
                && i["sources"].as_array().is_some_and(|s| s.iter().any(|s| s["target"] == name))
        })
        .map(identity)
        .collect();
    let there: HashSet<_> = there.iter().filter(|i| !linted(i)).map(identity).collect();
    let tally = |ids: Vec<&(String, String, String)>| {
        let mut t = serde_json::Map::new();
        for (_, k, _) in ids {
            let n = t.get(k).and_then(Value::as_u64).unwrap_or_default().saturating_add(1);
            drop(t.insert(k.clone(), n.into()));
        }
        Value::Object(t)
    };
    json!({
        "process": newest["id"],
        "ended_at": newest["ended_at"],
        "added": tally(here.difference(&there).collect()),
        "fixed": tally(there.difference(&here).collect())
    })
}

/// `problems`: the build problems of cwd's worktree's targets (`merge_problems`), its TODOs
/// (`scan_todos`), and which of them this branch added: on lines added since its merge base with
/// the default branch, uncommitted ones too, and a failed build's item without a file.
/// Per target, also what it reports here against the base branch's builds of it in this repo (any
/// worktree), merged the same way and compared without lines, which the branch's edits shift; TODO
/// lints, which the scan stands in for, on neither side.
pub(super) fn problems(d: &D, cwd: &Path, rescan: bool, only_new: bool) -> Value {
    let root = worktree(cwd);
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let history = {
        let _g = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        read_history(&d.dir)
    };
    let file = |id: &Value| -> Option<Value> {
        serde_json::from_slice(
            &std::fs::read(d.logs.join(format!("{}.problems.json", id.as_str()?))).ok()?,
        )
        .ok()
    };
    let inside = |r: &Value| {
        r["dir"]
            .as_str()
            .is_some_and(|dir| std::fs::canonicalize(dir).is_ok_and(|dir| dir.starts_with(&root)))
    };
    let runs: Vec<(Value, Value)> = history
        .iter()
        .filter(|r| r["kind"] != "exec" && inside(r))
        .filter_map(|r| Some((r.clone(), file(&r["id"])?)))
        .collect();
    let mtime = |p: &Path| {
        Some(unix_ms(
            std::fs::metadata(p).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?,
        ))
    };
    let mut items = merge_problems(&runs, |_, path| mtime(&root.join(path)));

    let scan = todo_scan(&root, rescan);
    let todos = scan.at("items").as_array().cloned().unwrap_or_default();
    let at = |i: &Value| (i["path"].clone(), i["line"].clone());
    // SwiftLint's TODO rule, at a TODO the scan has: the scan's item stands.
    let linted = |i: &Value| {
        i["kind"] == "lint"
            && (i["rule"] == "todo"
                || i["message"].as_str().is_some_and(|m| m.starts_with("Todo Violation")))
    };
    items.retain(|i| !(linted(i) && todos.iter().any(|t| at(t) == at(i))));
    items.extend(todos);

    let (mut base, short, added) = added_since_base(&root);
    mark_new(&mut items, added.as_ref());
    let mut builds = serde_json::Map::new();
    let repo = repo_of(&root);
    let mut repos: HashMap<String, String> = HashMap::new();
    let names: BTreeSet<String> = runs
        .iter()
        .filter_map(|(r, _)| r["target"].as_str().map(String::from))
        .collect();
    for name in names {
        let on_base_branch = |r: &&Value| {
            r["target"] == name.as_str()
                && r["kind"] != "exec"
                && short.is_some()
                && r["branch"].as_str() == short.as_deref()
        };
        let mut there_runs = vec![];
        for r in history.iter().filter(on_base_branch) {
            let Some(dir) = r["dir"].as_str() else {
                continue;
            };
            if *repos.entry(dir.into()).or_insert_with(|| repo_of(Path::new(dir))) == repo
                && let Some(f) = file(&r["id"])
            {
                there_runs.push((r.clone(), f));
            }
        }
        let newest = there_runs
            .iter()
            .rev()
            .find(|(r, _)| r["stage"] != "unbuilt")
            .map(|(r, _)| r.clone());
        drop(builds.insert(
            name.clone(),
            newest.map_or(Value::Null, |r| {
                against_base(&r, &there_runs, &items, &name, linted, mtime)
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
        "root": root,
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
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use crate::logs::LogFile;
    use std::sync::Arc;
    use tokio::sync::broadcast;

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
        let at = |m: u64| move |_: &Value, _: &str| Some(m);
        let warned = (run("a-1", "app", 10, true), file(vec![item("A.swift", "warning", 3)]));
        // A later no-op build (Xcode re-emits nothing for files it didn't compile) keeps them.
        let noop = (run("a-2", "app", 20, true), file(vec![]));
        assert_eq!(merge_problems(&[warned.clone(), noop.clone()], at(5)).len(), 1);
        // The file changed (15) and a build started after that (20) without reporting it: fixed.
        assert_eq!(merge_problems(&[warned.clone(), noop], at(15)), Vec::<Value>::new());
        assert_eq!(
            merge_problems(std::slice::from_ref(&warned), at(15)).len(),
            1,
            "changed, not rebuilt yet"
        );
        assert!(
            merge_problems(std::slice::from_ref(&warned), |_, _| None).is_empty(),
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
            .map(|s| s["target"].clone())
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
        let root = std::fs::canonicalize(scratch()).unwrap();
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
        let items = build_problems(&recs, &root, &root, true, false);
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
            build_problems(&recs, &root, &root, false, false).len(),
            3,
            "a task without a build: all its output"
        );
        // Stopped: the process is gone by the time its problems would be saved.
        let logs = scratch();
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: logs.clone(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let t = Target {
            name: "app".into(),
            ecosystem: "xcode".into(),
            dir: root.clone(),
            kind: "app".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
        };
        save_problems(&d, "gone", &t, true, false).await;
        assert!(!logs.join("gone.problems.json").exists());
    }

    #[tokio::test]
    async fn a_build_that_failed_without_a_file_has_one_error_item_until_the_next_run() {
        let root = std::fs::canonicalize(scratch()).unwrap();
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
        let items = build_problems(&signing, &root, &root, true, true);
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
        let banner = build_problems(&signing[2..], &root, &root, true, true);
        assert_eq!(
            (banner.len(), &banner[0]["message"]),
            (1, &json!("** TEST BUILD FAILED **")),
            "the banner when it is all there is"
        );
        assert!(
            build_problems(&signing, &root, &root, true, false)
                .iter()
                .all(|i| i["path"] != ""),
            "a build that succeeded: a stray error line is no item"
        );
        let placed = [
            rec("p@0", Level::Error, "Sources/A.swift:3:5: error: cannot find 'x' in scope"),
            signing[2].clone(),
        ];
        assert_eq!(
            build_problems(&placed, &root, &root, true, true).len(),
            1,
            "a filed error already says why"
        );
        let logs = scratch();
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: logs.clone(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let t = Target {
            name: "app".into(),
            ecosystem: "xcode".into(),
            dir: root.clone(),
            kind: "app".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
        };
        let mut log = LogFile::open(&d.log_path("failed")).unwrap();
        for (_, r) in &signing {
            _ = log.append(r);
        }
        d.lock().procs.push(my_app("failed", vec![], &Lease::default(), false));
        save_problems(&d, "failed", &t, true, true).await;
        let problems = d.lock().procs[0].problems.clone();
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
        assert_eq!(pick_base(None, |b| b == "master" || b == "main").as_deref(), Some("main"));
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
