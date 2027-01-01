use super::fmt::text;
use super::sidebar::{about, remote_slots, worktree_folder};
use super::state::inside;
use super::{Act, App, Focus, Item, Recent, RunRow, SECTIONS};
use crate::daemon::At as _;
use ratatui_core::text::Span;
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `it`'s section given its latest process `current`: unless it is this worktree's `own`, it is
/// `elsewhere`; else an agent's (herdr names its agent, or a Claude Code session holds it) is
/// `agents`, except that a local target returns to `yours` once the agent's run ends.
fn section(own: bool, it: &Item, current: Option<&Value>) -> &'static str {
    let agent = current.is_some_and(|proc| {
        proc["agent"].is_string() || text(&proc["holder"]).starts_with("claude:")
    });
    let live = current
        .is_some_and(|proc| matches!(text(&proc["state"]), "running" | "building" | "queued"));
    if !it.local && !own {
        "elsewhere"
    } else if agent && (live || !it.local) {
        "agents"
    } else {
        "yours"
    }
}

impl App {
    /// Every live process (`ended_at` null: an ended `collie exec` command stays in `status`),
    /// commands included, from anywhere, grouped by `SECTIONS`, under headers unless all are
    /// yours, each with what it holds; then what no run holds; then "recent": the ended `runs` of
    /// this repository, from any of its worktrees.
    pub(super) fn rebuild_running(&mut self) {
        let live = self
            .status
            .at("processes")
            .as_array()
            .into_iter()
            .flatten()
            .filter(|proc| proc["ended_at"].is_null());
        let mut running: Vec<(&'static str, Value)> = live
            .map(|proc| {
                let it = Item {
                    name: String::new(),
                    dir: text(&proc["dir"]).into(),
                    local: false,
                };
                (self.place(proc, section(self.own(proc), &it, Some(proc))), proc.clone())
            })
            .collect();
        running.sort_by_key(|(section, _)| SECTIONS.iter().position(|x| x == section));
        let headed = running.iter().any(|(section, _)| *section != "yours");
        let mut rows: Vec<RunRow> = vec![];
        let mut last = "";
        for (section, proc) in running {
            if headed && section != last {
                if !rows.is_empty() {
                    rows.push(RunRow::Gap);
                }
                rows.push(RunRow::Section(section));
            }
            last = section;
            rows.extend(self.run_rows(section, proc));
        }
        let held = self.held_rows();
        if !held.is_empty() {
            if !rows.is_empty() {
                rows.push(RunRow::Gap);
            }
            rows.push(RunRow::HeldAlone);
            rows.extend(held);
        }
        let recent: Vec<&Value> = self
            .runs
            .iter()
            .filter(|run| {
                let dir = Path::new(text(&run["dir"]));
                inside(&self.root, dir) || self.place(run, "elsewhere") == "other worktrees"
            })
            .collect();
        let label = |run: &Value| {
            let name = text(&run["target"]);
            if self.own(run) {
                return name.to_owned();
            }
            let folder = worktree_folder(run);
            format!("{name} {}", run["branch"].as_str().unwrap_or(&folder))
        };
        // Runs that ended since don't push the picked one out of the group.
        let kept = self
            .run
            .as_ref()
            .and_then(|id| recent.iter().position(|run| text(&run["id"]) == id))
            .map_or(0, |at| at.saturating_add(1));
        let state = match self.recent {
            Recent::Folded => Recent::Folded,
            Recent::Open(count) => Recent::Open(count.max(kept)),
        };
        if !rows.is_empty() && !recent.is_empty() {
            rows.push(RunRow::Gap);
        }
        match (state, recent.first()) {
            (_, None) => {}
            (Recent::Folded, Some(newest)) => {
                rows.push(RunRow::Folded((*newest).clone(), label(newest)));
            }
            (Recent::Open(count), Some(_)) => {
                rows.push(RunRow::Unfolded { older: recent.len() > count });
                rows.extend(
                    recent
                        .iter()
                        .take(count)
                        .map(|run| RunRow::RecentRun((*run).clone(), label(run))),
                );
            }
        }
        (self.recent, self.running) = (state, rows);
        if self.focus == Focus::Running
            && !self.can_select()
            && self.status.at("processes").is_array()
        {
            self.focus_on(Focus::Logs);
        }
    }

    /// A live run's row, and under it what the run is about and what it holds: a build slot, then
    /// its dibs, by the run's own list of lease ids.
    fn run_rows(&self, section: &'static str, proc: Value) -> Vec<RunRow> {
        let id = text(proc.at("id")).to_owned();
        let about = about(section, &proc, true);
        let builds = self.status.at("builds");
        let slot = builds
            .at("running")
            .as_array()
            .and_then(|running| running.iter().position(|held| held.as_str() == Some(&id)))
            .map(|at| format!("build slot {} of {}", at.saturating_add(1), builds.at("cap")));
        let dibs: Vec<RunRow> = proc
            .at("leases")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|held| self.lease(held.as_u64()?))
            .map(|lease| RunRow::Dib(Some(id.clone()), lease.clone()))
            .collect();
        let mut rows = vec![RunRow::Run(section, proc)];
        rows.extend(about.into_iter().map(RunRow::About));
        rows.extend(slot.map(|label| RunRow::Slot(id, label)));
        rows.extend(dibs);
        rows
    }

    /// What belongs to no live run: leases, waiters, and the remote Mac's slots.
    fn held_rows(&self) -> Vec<RunRow> {
        let held: HashSet<u64> = self
            .status
            .at("processes")
            .as_array()
            .into_iter()
            .flatten()
            .filter(|proc| proc["ended_at"].is_null())
            .filter_map(|proc| proc["leases"].as_array())
            .flatten()
            .filter_map(Value::as_u64)
            .collect();
        let leases = self.status.at("leases").as_array().into_iter().flatten();
        let queue = self.status.at("queue").as_array().into_iter().flatten();
        leases
            .filter(|lease| lease["id"].as_u64().is_some_and(|id| !held.contains(&id)))
            .map(|lease| RunRow::Dib(None, lease.clone()))
            .chain(queue.filter(|waiter| waiter["process"].is_null()).map(|waiter| {
                let whose = waiter["agent"].as_str().unwrap_or_else(|| text(&waiter["holder"]));
                let want =
                    match (waiter["device"].at("name").as_str(), waiter["preferred"].as_u64()) {
                        _ if waiter["resource"] == "build" => {
                            let of = waiter["name"].as_str().map(|name| format!(" ({name})"));
                            format!("a build slot{}", of.unwrap_or_default())
                        }
                        (Some(name), _) => name.to_owned(),
                        (None, Some(port)) => format!("port {port}"),
                        (None, None) => "any port".into(),
                    };
                RunRow::Alone(format!("\u{2026} {whose} waits for {want}"))
            }))
            .chain(
                remote_slots(self.status.at("builds").at("remote"))
                    .map(|slots| RunRow::Alone(format!("\u{21c4} {slots}"))),
            )
            .collect()
    }

    pub(super) fn lease(&self, id: u64) -> Option<&Value> {
        self.last_status()
            .at("leases")
            .as_array()?
            .iter()
            .find(|lease| lease["id"].as_u64() == Some(id))
    }

    pub(super) fn dib_keys(&self, id: u64, lease: &Value) -> [(Span<'static>, Act); 2] {
        let release = format!("x release{}", self.release_also(lease, "stops", "deletes"));
        [
            (release.into(), Act::Release(id)),
            ("n renew 2h".into(), Act::Renew(id)),
        ]
    }

    pub(super) fn release_also(&self, lease: &Value, stops: &str, deletes: &str) -> String {
        let holds = |proc: &&Value| {
            proc["ended_at"].is_null()
                && proc["leases"].as_array().is_some_and(|held| held.contains(&lease["id"]))
        };
        let run = self.last_status().at("processes").as_array().into_iter().flatten().find(holds);
        let stopped = run.map(|proc| format!(", {stops} {}", text(&proc["target"])));
        let gone = if lease["service"].is_object() {
            format!(", {deletes} the database")
        } else if lease["simulator"].is_object() {
            format!(", {deletes} the simulator")
        } else {
            String::new()
        };
        format!("{}{gone}", stopped.unwrap_or_default())
    }

    /// Every ended run, this session's (still in `status`) or recorded (`history`), from anywhere;
    /// the last to end first.
    pub(super) fn rebuild_runs(&mut self) {
        let ended: Vec<Value> = self
            .status
            .at("processes")
            .as_array()
            .into_iter()
            .flatten()
            .filter(|proc| !proc["ended_at"].is_null())
            .cloned()
            .collect();
        let ids: HashSet<String> = ended.iter().map(|proc| text(&proc["id"]).to_owned()).collect();
        let mut runs: Vec<Value> = ended
            .into_iter()
            .chain(self.history.iter().filter(|run| !ids.contains(text(&run["id"]))).cloned())
            .collect();
        // `apply_alone` doesn't know when a run ended, only that it just left the status.
        runs.sort_by_key(|run| Reverse(run["ended_at"].as_u64().unwrap_or(u64::MAX)));
        self.runs = runs;
    }

    /// Whether `run` belongs to this worktree, by the worktree stored with it: one inside this
    /// one's folder is another. By its dir when none is stored, or when the pane is outside git.
    pub(super) fn own(&self, run: &Value) -> bool {
        match run["worktree"].as_str() {
            Some(worktree) if self.repo(&self.root).is_some() => Path::new(worktree) == self.root,
            _ => inside(&self.root, Path::new(text(&run["dir"]))),
        }
    }

    /// `section` as `section()` gives it, with `elsewhere` split into the repo's other worktrees
    /// and other projects. `run`'s repo is the one stored when it started, else its dir's.
    fn place(&self, run: &Value, section: &'static str) -> &'static str {
        let repo = || {
            let stored = run["repo"].as_str().map(PathBuf::from);
            stored.or_else(|| self.repo(Path::new(text(&run["dir"]))))
        };
        match section {
            "elsewhere" if repo().is_some_and(|its| self.repo(&self.root) == Some(its)) => {
                "other worktrees"
            }
            "elsewhere" => "other projects",
            other => other,
        }
    }

    /// The git dir that `dir`'s repo shares across its worktrees; None outside git (or gone). Asked
    /// once per dir.
    fn repo(&self, dir: &Path) -> Option<PathBuf> {
        let mut repos = self.repos.borrow_mut();
        let found = repos.entry(dir.to_path_buf()).or_insert_with(|| {
            let out = Command::new("git")
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                .current_dir(dir)
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
        });
        found.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::Target;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;

    #[test]
    fn rows_split_into_yours_agents_and_elsewhere() {
        let root = Path::new("/w/repo");
        let it = |dir: &str, local: bool| Item { name: "x".into(), dir: dir.into(), local };
        let make_proc = |holder: &str, agent: Option<&str>, state: &str| {
            json!({
                "holder": holder, "agent": agent, "state": state
            })
        };
        let section_of =
            |item: &Item, run: Option<Value>| section(inside(root, &item.dir), item, run.as_ref());
        // A target: idle or the human's run is yours, an agent's live run is the agents', and it
        // returns once ended.
        assert_eq!(section_of(&it("/w/repo", true), None), "yours");
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("w1:p1", None, "running"))),
            "yours",
            "a pane without an agent"
        );
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("host:42", None, "running"))),
            "yours",
            "a shell outside herdr"
        );
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("w1:p2", Some("claude"), "building"))),
            "agents"
        );
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("claude:s1", None, "running"))),
            "agents"
        );
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("claude:s1", None, "exited"))),
            "yours"
        );
        // Processes that aren't targets: by holder inside the worktree (any subdir), else
        // elsewhere.
        assert_eq!(
            section_of(
                &it("/w/repo/crates/a", false),
                Some(make_proc("claude:s1", None, "exited"))
            ),
            "agents"
        );
        assert_eq!(
            section_of(&it("/w/repo", false), Some(make_proc("w1:p1", None, "running"))),
            "yours"
        );
        assert_eq!(
            section_of(&it("/w/repo-2", false), Some(make_proc("claude:s1", None, "running"))),
            "elsewhere",
            "a sibling worktree"
        );
        assert_eq!(
            section_of(&it("/w/other", false), Some(make_proc("w1:p1", None, "running"))),
            "elsewhere"
        );
        // A dir reached through a symlink is in the worktree it resolves into, either way round.
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/sections");
        drop(fs::remove_dir_all(&tmp));
        fs::create_dir_all(tmp.join("repo/sub")).unwrap();
        symlink(tmp.join("repo"), tmp.join("link")).unwrap();
        assert!(inside(&tmp.join("repo"), &tmp.join("link/sub")));
        // `App` resolves its root once; a root reached through the link resolves to the repo.
        let link_root = fs::canonicalize(tmp.join("link")).unwrap();
        assert!(inside(&link_root, &tmp.join("repo/sub")));
        assert!(inside(&link_root, &tmp.join("link/sub")));
        assert!(!inside(&link_root, &tmp));
    }

    #[test]
    fn the_running_block_lists_live_runs_then_the_ended_ones_of_this_repository() {
        let mut app = App::new(mpsc::channel().0, "/w/repo".into());
        let target = |name: &str| {
            let target = json!({
                "name": name, "ecosystem": "cargo", "dir": "/w/repo", "kind": "binary",
                "package": null, "needs_port": false, "port": null, "target_dir": null
            });
            serde_json::from_value::<Target>(target).unwrap()
        };
        app.local = vec![target("api"), target("web")];
        let make_proc =
            |id: &str, name: &str, dir: &str, kind: &str, holder: &str, ended: Option<u64>| {
                let state = if ended.is_some() { "exited" } else { "running" };
                json!({
                    "id": id, "target": name, "dir": dir, "kind": kind, "holder": holder,
                    "agent": null, "state": state, "since": id.parse::<u64>().unwrap(),
                    "ended_at": ended
                })
            };
        app.status = json!({"processes": [
            make_proc("1", "api", "/w/repo", "binary", "w1:p1", None),
            make_proc("2", "srv", "/w/other", "binary", "w1:p1", None),
            make_proc("3", "web", "/w/repo", "binary", "claude:s1", None),
            make_proc("4", "check", "/w/repo", "exec", "w1:p1", None),
            // Ended this session: still in `status`, not yet in `history`.
            make_proc("5", "web", "/w/repo", "binary", "w1:p1", Some(6)),
            make_proc("6", "check", "/w/repo", "exec", "w1:p1", Some(7)),
        ]});
        app.history = vec![
            make_proc("0", "api", "/w/repo", "binary", "w1:p1", Some(9)),
            make_proc("5", "web", "/w/repo", "binary", "w1:p1", Some(6)),
            make_proc("7", "srv", "/w/other", "binary", "w1:p1", Some(10)),
            make_proc("8", "web", "/w/fix", "binary", "w1:p1", Some(8)),
        ];
        app.repos.borrow_mut().extend([
            ("/w/repo".into(), Some("/w/repo/.git".into())),
            ("/w/fix".into(), Some("/w/repo/.git".into())),
            ("/w/other".into(), Some("/w/other/.git".into())),
        ]);
        app.recent = Recent::Open(3);
        app.rebuild_items();
        let rows = |pane: &App| -> Vec<String> {
            pane.running
                .iter()
                .map(|row| match row {
                    RunRow::Section(name) => format!("# {name}"),
                    RunRow::Gap => String::new(),
                    RunRow::Run(section, run) => format!("{section} {}", text(&run["id"])),
                    RunRow::About(about) => format!("  {about}"),
                    RunRow::Slot(run, slot) => format!("  {run} holds {slot}"),
                    RunRow::Dib(run, lease) => format!("  {run:?} holds dib {}", lease["id"]),
                    RunRow::HeldAlone => "# held without a run".into(),
                    RunRow::Alone(line) => format!("  {line}"),
                    RunRow::Folded(run, label) => format!("folded {} {label}", text(&run["id"])),
                    RunRow::Unfolded { older } => format!("unfolded, older: {older}"),
                    RunRow::RecentRun(run, label) => format!("{} {label}", text(&run["id"])),
                })
                .collect()
        };
        let live = [
            "# yours",
            "yours 1",
            "  w1:p1",
            "yours 4",
            "  w1:p1",
            "",
            "# agents",
            "agents 3",
            "  claude:s1",
            "",
            "# other projects",
            "other projects 2",
            "  other \u{b7} w1:p1",
            "",
        ];
        let open = ["unfolded, older: true", "0 api", "8 web fix", "6 check"];
        assert_eq!(rows(&app), [&live[..], &open].concat(), "each id once, the last to end first");
        app.recent = Recent::Folded;
        app.rebuild_items();
        assert_eq!(rows(&app), [&live[..], &["folded 0 api"]].concat());
        assert_eq!(app.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["api", "web"]);
        assert_eq!(
            app.runs.iter().map(|run| text(&run["id"])).collect::<Vec<_>>(),
            ["7", "0", "8", "6", "5"]
        );
        // A picked process that ends stays picked, found in `status`; then in `history` once a
        // rerun drops it from `status`.
        app.run = Some("6".into());
        assert_eq!(app.picked().map(|run| text(&run["id"])), Some("6"));
        let six = app.status["processes"][5].clone();
        drop(app.status["processes"].as_array_mut().unwrap().pop());
        app.history.push(six);
        app.rebuild_items();
        assert_eq!(app.picked().map(|run| text(&run["id"])), Some("6"));
        // Found nowhere: no longer picked, so the view falls back to the selected target.
        drop(app.history.pop());
        app.rebuild_items();
        assert_eq!(app.run, None);
    }

    #[test]
    fn a_run_belongs_to_the_repo_stored_with_it_also_once_its_worktree_is_gone() {
        let mut app = App::new(mpsc::channel().0, "/w/repo".into());
        let run = |id: &str, dir: &str, repo: Option<&str>, ended: Option<u64>| {
            json!({
                "id": id, "target": id, "dir": dir, "branch": "fix/it", "repo": repo,
                "holder": "w1:p1", "ended_at": ended
            })
        };
        let (ours, theirs) = (Some("/w/repo/.git"), Some("/w/other/.git"));
        app.repos.borrow_mut().extend([
            ("/w/repo".into(), ours.map(Into::into)),
            ("/w/fix".into(), ours.map(Into::into)),
            ("/w/now-theirs".into(), theirs.map(Into::into)),
            ("/w/now-ours".into(), ours.map(Into::into)),
            ("/w/gone".into(), None),
            ("/w/gone-too".into(), None),
        ]);
        app.status = json!({"processes": [
            run("live-ours", "/w/now-theirs", ours, None),
            run("live-theirs", "/w/now-ours", theirs, None),
        ]});
        // Saved before collie stored the repo.
        let mut older = run("gone-older", "/w/gone", None, Some(3));
        drop(older.as_object_mut().unwrap().remove("repo"));
        app.history = vec![
            run("gone-ours", "/w/gone", ours, Some(8)),
            run("gone-theirs", "/w/gone-too", theirs, Some(7)),
            run("reused-by-them", "/w/now-theirs", ours, Some(6)),
            run("reused-by-us", "/w/now-ours", theirs, Some(5)),
            run("fix-older", "/w/fix", None, Some(4)),
            older,
        ];
        app.recent = Recent::Open(10);
        app.rebuild_items();
        let recent: Vec<&str> = app
            .running
            .iter()
            .filter_map(|row| {
                if let RunRow::RecentRun(_, label) = row {
                    Some(&**label)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            recent,
            [
                "gone-ours fix/it",
                "reused-by-them fix/it",
                "fix-older fix/it"
            ]
        );
        let live: Vec<(&str, &str)> = app
            .running
            .iter()
            .filter_map(|row| {
                if let RunRow::Run(section, proc) = row {
                    Some((*section, text(&proc["id"])))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            live,
            [
                ("other worktrees", "live-ours"),
                ("other projects", "live-theirs")
            ]
        );
    }

    #[test]
    fn a_live_run_is_grouped_by_its_worktree_and_named_by_that_worktrees_folder() {
        let groups = |root: &str, repo: Option<&str>, runs: &[(&str, Option<&str>, &str)]| {
            let mut app = App::new(mpsc::channel().0, root.into());
            app.repos.borrow_mut().extend([(root.into(), repo.map(PathBuf::from))]);
            let procs: Vec<Value> = runs
                .iter()
                .map(|(dir, worktree, holder)| {
                    let stored = if *dir == "/w/other/app" {
                        Some("/w/other/.git")
                    } else {
                        repo
                    };
                    json!({"id": dir, "target": "hi", "dir": dir, "worktree": worktree,
                        "repo": stored, "holder": holder, "state": "running", "ended_at": null})
                })
                .collect();
            app.status = json!({"processes": procs});
            app.rebuild_items();
            let mut found: Vec<(&str, String, String)> = vec![];
            for row in &app.running {
                if let RunRow::Run(section, proc) = row {
                    found.push((section, text(&proc["id"]).to_owned(), String::new()));
                } else if let (RunRow::About(about), Some(last)) = (row, found.last_mut()) {
                    last.2.clone_from(about);
                }
            }
            found
        };
        let row = |section: &'static str, dir: &str, about: &str| {
            (section, dir.to_owned(), about.to_owned())
        };
        let (person, agent) = ("w1:p1", "claude:s1");
        let (nested, by_agent) = ("/w/repo/.claude/worktrees/x", "/w/repo/.claude/worktrees/y");
        let older = "/w/repo/.claude/worktrees/z";
        let in_nested = format!("{nested}/app");
        let runs = [
            (nested, Some(nested), person),
            (&*in_nested, Some(nested), person),
            (by_agent, Some(by_agent), agent),
            ("/w/fix/app", Some("/w/fix"), person),
            ("/w/other/app", Some("/w/other"), person),
            ("/w/repo", Some("/w/repo"), person),
            ("/w/repo/crates/a", Some("/w/repo"), person),
            ("/w/repo/crates/b", Some("/w/repo"), agent),
            (older, None, person),
        ];
        assert_eq!(
            groups("/w/repo", Some("/w/repo/.git"), &runs),
            [
                row("yours", "/w/repo", person),
                row("yours", "/w/repo/crates/a", person),
                row("yours", older, person),
                row("agents", "/w/repo/crates/b", agent),
                row("other worktrees", nested, "x \u{b7} w1:p1"),
                row("other worktrees", &in_nested, "x \u{b7} w1:p1"),
                row("other worktrees", by_agent, "y \u{b7} claude:s1"),
                row("other worktrees", "/w/fix/app", "fix \u{b7} w1:p1"),
                row("other projects", "/w/other/app", "other \u{b7} w1:p1"),
            ],
            "a run without a stored worktree goes by its dir"
        );
        assert_eq!(
            groups("/w/plain", None, &[("/w/plain/sub", Some("/w/plain/sub"), person)]),
            [row("yours", "/w/plain/sub", person)],
            "a subfolder of a pane outside git"
        );
    }

    #[test]
    fn a_recent_run_of_another_worktree_says_its_branch_or_else_that_worktrees_folder() {
        let labels = |root: &str, repo: Option<&str>, runs: &[(&str, Option<&str>, Value)]| {
            let mut app = App::new(mpsc::channel().0, root.into());
            app.repos.borrow_mut().extend([
                (root.into(), repo.map(PathBuf::from)),
                ("/w/fix".into(), repo.map(PathBuf::from)),
            ]);
            app.status = json!({"processes": []});
            app.history = runs
                .iter()
                .zip((1..=runs.len()).rev())
                .map(|((dir, worktree, branch), ended)| {
                    let stored = if *dir == "/w/other" {
                        Some("/w/other/.git")
                    } else {
                        repo
                    };
                    json!({"id": ended.to_string(), "target": "hi", "dir": dir, "repo": stored,
                        "worktree": worktree, "branch": branch, "ended_at": ended})
                })
                .collect();
            app.recent = Recent::Open(runs.len());
            app.rebuild_items();
            app.running
                .iter()
                .filter_map(|row| match row {
                    RunRow::RecentRun(_, label) => Some(label.clone()),
                    RunRow::Section(_)
                    | RunRow::Gap
                    | RunRow::Run(..)
                    | RunRow::About(_)
                    | RunRow::Slot(..)
                    | RunRow::Dib(..)
                    | RunRow::HeldAlone
                    | RunRow::Alone(_)
                    | RunRow::Folded(..)
                    | RunRow::Unfolded { .. } => None,
                })
                .collect::<Vec<_>>()
        };
        let nested = "/w/repo/.claude/worktrees/x";
        let detached = "/w/repo/.claude/worktrees/y";
        let runs = [
            ("/w/repo", Some("/w/repo"), json!("main")),
            ("/w/repo/crates/a", Some("/w/repo"), json!("main")),
            (nested, Some(nested), json!("fix-nested")),
            ("/w/repo/.claude/worktrees/y/app", Some(detached), Value::Null),
            ("/w/fix", Some("/w/fix"), json!("fix-beside")),
            (nested, None, json!("fix-nested")),
            ("/w/gone/app", Some("/w/gone"), Value::Null),
            ("/w/other", Some("/w/other"), json!("main")),
        ];
        assert_eq!(
            labels("/w/repo", Some("/w/repo/.git"), &runs),
            [
                "hi",
                "hi",
                "hi fix-nested",
                "hi y",
                "hi fix-beside",
                "hi",
                "hi gone"
            ]
        );
        assert_eq!(
            labels("/w/plain", None, &[("/w/plain/sub", Some("/w/plain/sub"), Value::Null)]),
            ["hi"],
            "a subfolder of a pane outside git"
        );
    }

    #[test]
    fn a_run_holds_the_leases_it_lists_and_its_slot_and_the_rest_is_held_without_a_run() {
        let mut app = App::new(mpsc::channel().0, "/w/repo".into());
        let port = |id: u64| json!({"id": id, "resource": "port", "port": 3000_i32, "holder": "a"});
        let proc = |id: &str, ended: Option<u64>, leases: &[u64]| {
            json!({"id": id, "dir": "/w/repo", "holder": crate::holder(), "ended_at": ended,
                "leases": leases})
        };
        app.status = json!({
            "processes": [proc("p1", None, &[2, 3, 99]), proc("p2", Some(5), &[4])],
            "leases": [port(1), port(2), port(3), port(4)],
            "queue": [
                {"holder": "b", "resource": "build", "process": "p9"},
                {"holder": "b", "resource": "build", "name": "ci"},
                {"holder": "b", "agent": "claude", "resource": "port", "preferred": 3000_i32}
            ],
            "builds": {"cap": 2_i32, "running": ["dibs:1", "p1"]}
        });
        app.rebuild_running();
        let held: Vec<String> = app
            .running
            .iter()
            .filter_map(|row| match row {
                RunRow::Slot(run, slot) => Some(format!("{run}: {slot}")),
                RunRow::Dib(run, lease) => {
                    Some(format!("{}: {}", run.as_deref().unwrap_or("nobody"), lease["id"]))
                }
                RunRow::Alone(line) => Some(line.clone()),
                RunRow::Section(_)
                | RunRow::Gap
                | RunRow::Run(..)
                | RunRow::About(_)
                | RunRow::HeldAlone
                | RunRow::Folded(..)
                | RunRow::Unfolded { .. }
                | RunRow::RecentRun(..) => None,
            })
            .collect();
        assert_eq!(
            held,
            [
                "p1: build slot 2 of 2",
                "p1: 2",
                "p1: 3",
                "nobody: 1",
                "nobody: 4",
                "\u{2026} b waits for a build slot (ci)",
                "\u{2026} claude waits for port 3000",
            ]
        );
    }
}
