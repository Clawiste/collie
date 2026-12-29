use super::history::{HISTORY, of_worktree, read_history, records};
use super::{At as _, Shared, coded};
use crate::eco::{Ctx, Ecosystem, Target};
use crate::logs;
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::PoisonError;
use tokio::task;

/// One target's runs' results (oldest first), merged into each test's newest result, and their
/// `sep`. A full run drops the tests gone from it (renamed, deleted); a run of some tests only
/// (`"only": true`) drops none, and the tests it adds stay until the next full run.
pub(super) fn merge_results(runs: impl Iterator<Item = Value>) -> (Value, Vec<Value>) {
    let (mut sep, mut tests, mut at) = (Value::Null, Vec::<Value>::new(), HashMap::new());
    let mut kept: Option<HashSet<String>> = None;
    for run in runs {
        sep = run.at("sep").clone();
        let ids = run
            .at("tests")
            .as_array()
            .into_iter()
            .flatten()
            .map(|test| test["id"].to_string());
        match &mut kept {
            Some(kept_ids) if run.at("only") == true => kept_ids.extend(ids),
            _ if run.at("only") == true => {}
            _ => kept = Some(ids.collect()),
        }
        for test in run.at("tests").as_array().into_iter().flatten() {
            if let Some(&i) = at.get(&test["id"].to_string()) {
                if let Some(newest) = tests.get_mut(i) {
                    *newest = test.clone();
                }
            } else {
                _ = at.insert(test["id"].to_string(), tests.len());
                tests.push(test.clone());
            }
        }
    }
    if let Some(ids) = kept {
        tests.retain(|test| ids.contains(&test["id"].to_string()));
    }
    (sep, tests)
}

/// Adds `outcome` to a test run's totals.
pub(super) fn count(tests: &mut Option<Value>, outcome: &str) {
    let totals = tests.get_or_insert_with(
        || json!({"passed": 0_i32, "failed": 0_i32, "skipped": 0_i32, "duration_ms": null}),
    );
    let n = totals.at(outcome).as_u64().unwrap_or_default().saturating_add(1);
    *totals.at_mut(outcome) = n.into();
}

/// The adapter's results for ended test run `id`, written to `<id>.tests.json` beside its log
/// (`ctx.log`) with each test's `path` (its id split on `sep`) and `process`, and their totals; the
/// totals replace the live counts. Without results (a runner the adapter can't read, a failed
/// parse) the live counts stay. `partial` (some tests only, or cut short) marks them `"only":
/// true`, so `merge_results` drops no test for missing from them.
pub(super) async fn save_results(
    daemon: &Shared,
    id: &str,
    eco: &'static dyn Ecosystem,
    target: Target,
    ctx: Ctx,
    partial: bool,
) {
    let pid = id.to_owned();
    let read = task::spawn_blocking(move || {
        let recs = records(&ctx.log, &pid);
        eco.results(&target, &ctx, &recs)
    });
    let Ok(Some(mut results)) = read.await else {
        return;
    };
    let sep = results.at("sep").as_str().unwrap_or("/").to_owned();
    let (mut totals, mut ms) = (None, None);
    for test in results.at_mut("tests").as_array_mut().into_iter().flatten() {
        *test.at_mut("path") = test
            .at("id")
            .as_str()
            .unwrap_or_default()
            .split(sep.as_str())
            .collect::<Vec<_>>()
            .into();
        *test.at_mut("process") = id.into();
        count(&mut totals, test.at("status").as_str().unwrap_or("failed"));
        if let Some(took) = test.at("duration_ms").as_u64() {
            ms = Some(ms.unwrap_or(0_u64).saturating_add(took));
        }
    }
    let Some(mut sum) = totals else { return };
    *sum.at_mut("duration_ms") = ms.into();
    *results.at_mut("process") = id.into();
    *results.at_mut("totals") = sum.clone();
    *results.at_mut("only") = partial.into();
    if let Err(x) = fs::write(daemon.logs.join(format!("{id}.tests.json")), results.to_string()) {
        elog!("collie: couldn't write {id}'s test results: {x}");
    }
    if let Some(proc) = daemon.lock().procs.iter_mut().find(|proc| proc.id == id) {
        proc.tests = Some(sum);
    }
}

/// `run`'s `args` with `only`'s test ids (from `tests`) as `eco`, `target`'s ecosystem, selects
/// them. Empty runs it all.
pub(super) fn only_args(
    eco: &dyn Ecosystem,
    target: &Target,
    only: &[String],
    args: Vec<String>,
) -> Result<Vec<String>> {
    if only.is_empty() {
        return Ok(args);
    }
    eco.select(target, only, args)
}

/// `tests`: process `params["process"]`'s results, else `target`'s merged across its runs in the
/// dir nearest above `cwd` in this worktree.
pub(super) fn tests(
    daemon: &Shared,
    params: &Value,
    target: Option<&str>,
    cwd: &Path,
    here: Option<&Path>,
) -> Result<Value> {
    let results = |id: &str| -> Option<Value> {
        serde_json::from_slice(&fs::read(daemon.logs.join(format!("{id}.tests.json"))).ok()?).ok()
    };
    if let Some(id) = params["process"].as_str() {
        if !logs::names_log(id) {
            bail!(coded("bad_request", format!("bad process id {id:?}")));
        }
        return results(id).ok_or_else(|| coded("not_found", format!("no test results for {id}")));
    }
    let name = target.context("missing target or process")?;
    let mut runs = {
        let _g = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
        read_history(&daemon.dir)
    };
    // The target's runs in this worktree, in the dir nearest above cwd: not a same-named target's
    // elsewhere, nor a workspace's above a package's.
    runs.retain(|run| {
        run["target"] == name
            && run["kind"] != "exec"
            && of_worktree(run, here, cwd)
            && run["dir"].as_str().is_some_and(|dir| !dir.is_empty() && cwd.starts_with(dir))
    });
    let nearest = runs
        .iter()
        .filter_map(|run| run["dir"].as_str())
        .max_by_key(|dir| dir.len())
        .map(String::from);
    runs.retain(|run| run["dir"].as_str() == nearest.as_deref());
    let (sep, tests) = merge_results(runs.iter().filter_map(|run| results(run["id"].as_str()?)));
    if tests.is_empty() {
        bail!(coded("not_found", format!("no test results for {name}")));
    }
    Ok(json!({"sep": sep, "tests": tests}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::exec::exec;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::output::Sink;
    use crate::daemon::testkit::*;
    use crate::daemon::update::Swap;
    use crate::daemon::{Coded, Daemon, St, State};
    use crate::eco::{self, Level, Resource, Source};
    use crate::logs::{LogFile, Record};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio::sync::broadcast;

    #[test]
    fn only_becomes_the_runners_own_selection() {
        let target = |ecosystem: &str, kind: &str| Target {
            name: "t".into(),
            ecosystem: ecosystem.into(),
            dir: "/w".into(),
            kind: kind.into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        let strings = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        let map = |subject: &Target, only: &[&str], args: &[&str]| {
            only_args(eco::get(&subject.ecosystem).unwrap(), subject, &strings(only), strings(args))
        };
        let xcode = target("xcode", "test");
        assert_eq!(
            map(&xcode, &["SumTests/Outer/adds()", "SumTests/Inner/"], &[]).unwrap(),
            [
                "-only-testing:SumTests/Outer/adds()",
                "-only-testing:SumTests/Inner"
            ]
        );
        let cargo = target("cargo", "test");
        assert_eq!(
            map(&cargo, &["tests::passes"], &[]).unwrap(),
            ["--", "tests::passes", "--exact"]
        );
        assert_eq!(
            map(&cargo, &["tests::passes"], &["-p", "a", "--", "--nocapture"]).unwrap(),
            ["-p", "a", "--", "--nocapture", "tests::passes", "--exact"],
            "after the existing `--`"
        );
        assert_eq!(
            map(&cargo, &["tests::", "x::y"], &[]).unwrap(),
            ["--", "tests::", "x::y"],
            "a group: no --exact"
        );
        assert_eq!(map(&cargo, &[], &["-p", "a"]).unwrap(), ["-p", "a"], "none: the whole target");
        for sample in [
            target("node", "test"),
            target("cargo", "bin"),
            target("xcode", "app"),
        ] {
            let err = map(&sample, &["x"], &[]).unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "bad_request");
        }
    }

    #[test]
    fn the_results_of_a_run_whose_id_starts_with_a_dot_are_read_and_ones_elsewhere_refused() {
        let daemon = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let read = |id: &str| tests(&daemon, &json!({"process": id}), None, Path::new("/w"), None);
        let saved = json!({"sep": "::", "tests": []});
        fs::write(daemon.logs.join("._test.sh-1.tests.json"), saved.to_string()).unwrap();
        assert_eq!(read("._test.sh-1").unwrap(), saved);
        for id in ["../x", ""] {
            let err = read(id).unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "bad_request", "{id:?}");
        }
    }

    #[tokio::test]
    async fn a_stopped_runs_results_drop_no_tests() {
        let logs = scratch();
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![],
                leases: Leases::default(),
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
                swap: Swap::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: logs.clone(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let mut log = LogFile::open(&logs.join("stopped.log")).unwrap();
        _ = log.append(&Record {
            ts: 0,
            source: Source::Stdout,
            level: Level::Info,
            line: "test tests::a ... ok".into(),
        });
        let target = Target {
            name: "cargo test".into(),
            ecosystem: "cargo".into(),
            dir: "/w".into(),
            kind: "test".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        save_results(
            &daemon,
            "stopped",
            eco::get("cargo").unwrap(),
            target,
            Ctx {
                log: logs.join("stopped.log"),
                ..Default::default()
            },
            true,
        )
        .await;
        let saved: Value =
            serde_json::from_slice(&fs::read(logs.join("stopped.tests.json")).unwrap()).unwrap();
        assert_eq!(saved["only"], true);
        let full = json!({"sep": "::", "only": false, "tests": [
            {"id": "tests::a", "status": "failed"},
            {"id": "tests::b", "status": "passed"}
        ]});
        let ids: Vec<_> = merge_results([full, saved].into_iter())
            .1
            .iter()
            .map(|test| test["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["tests::a", "tests::b"], "the stop cut tests::b short; it stays");
    }

    #[test]
    fn a_full_run_drops_gone_tests_and_a_filtered_one_adds_new_ones() {
        let run = |only: bool, tests: &[(&str, &str)]| {
            let records: Vec<_> =
                tests.iter().map(|(id, status)| json!({"id": id, "status": status})).collect();
            json!({"sep": "::", "only": only, "tests": records})
        };
        let ids = |runs: Vec<Value>| {
            merge_results(runs.into_iter())
                .1
                .iter()
                .map(|test| {
                    format!("{}={}", test["id"].as_str().unwrap(), test["status"].as_str().unwrap())
                })
                .collect::<Vec<_>>()
        };
        // `old` was renamed `new`: the next full run drops it.
        assert_eq!(
            ids(vec![
                run(false, &[("a", "failed"), ("old", "failed")]),
                run(false, &[("a", "passed"), ("new", "passed")])
            ]),
            ["a=passed", "new=passed"]
        );
        // A filtered rerun updates `a` and keeps `b`; a test first seen in it stays.
        let filtered = vec![
            run(false, &[("a", "failed"), ("b", "passed")]),
            run(true, &[("a", "passed"), ("added", "failed")]),
        ];
        assert_eq!(ids(filtered), ["a=passed", "b=passed", "added=failed"]);
    }

    /// An ecosystem made of the trait alone, never registered in `ECOSYSTEMS`: what the daemon
    /// needs from one.
    struct Toy;

    impl Ecosystem for Toy {
        fn id(&self) -> &'static str {
            "toy"
        }
        fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
            Ok(vec![Target {
                name: "suite".into(),
                ecosystem: "toy".into(),
                dir: dir.into(),
                kind: "test".into(),
                package: None,
                needs_port: false,
                port: None,
                cargo_target_dir: None,
                offload: None,
                profile: None,
            }])
        }
        fn needs(&self, _: &Target) -> Vec<Resource> {
            vec![]
        }
        fn build(&self, _: &Target, _: &Ctx) -> Option<Command> {
            None
        }
        fn run(&self, _: &Target, _: &Ctx) -> Command {
            let mut cmd = Command::new("sh");
            _ = cmd.args(["-c", "echo 'pass a'; echo 'fail b'; echo 'pass c'"]);
            cmd
        }
        fn classify(&self, _: Source, line: &str) -> (Level, String) {
            (Level::Info, line.into())
        }
        fn outcome(&self, line: &str) -> Option<&'static str> {
            [("pass ", "passed"), ("fail ", "failed")]
                .iter()
                .find(|(prefix, _)| line.starts_with(prefix))
                .map(|(_, outcome)| *outcome)
        }
        fn select(&self, _: &Target, ids: &[String], mut args: Vec<String>) -> Result<Vec<String>> {
            args.extend(ids.iter().map(|id| format!("--only={id}")));
            Ok(args)
        }
    }

    /// `Toy` without its optional methods: the defaults.
    struct Bare;

    impl Ecosystem for Bare {
        fn id(&self) -> &'static str {
            "bare"
        }
        fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
            Toy.detect(dir)
        }
        fn needs(&self, target: &Target) -> Vec<Resource> {
            Toy.needs(target)
        }
        fn build(&self, target: &Target, ctx: &Ctx) -> Option<Command> {
            Toy.build(target, ctx)
        }
        fn run(&self, target: &Target, ctx: &Ctx) -> Command {
            Toy.run(target, ctx)
        }
        fn classify(&self, src: Source, line: &str) -> (Level, String) {
            Toy.classify(src, line)
        }
    }

    #[tokio::test]
    async fn an_ecosystem_needs_only_the_trait_for_counts_only_and_args() {
        let target = Toy.detect(Path::new("/w")).unwrap().remove(0);
        let strings = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            only_args(&Toy, &target, &strings(&["a", "c"]), strings(&["-v"])).unwrap(),
            ["-v", "--only=a", "--only=c"],
            "its own select"
        );
        assert_eq!(
            only_args(&Toy, &target, &[], strings(&["-v"])).unwrap(),
            ["-v"],
            "none: the whole run"
        );
        let refused = only_args(&Bare, &target, &strings(&["a"]), vec![]).unwrap_err();
        assert_eq!(
            refused.downcast_ref::<Coded>().unwrap().0,
            "bad_request",
            "the default select refuses"
        );
        assert!(
            Bare.check_args(&target, &strings(&["-v"])).is_ok(),
            "the default check_args takes any args"
        );
        // Its outcome lines reach the live counts.
        for (kind, want) in [
            ("test", Some((2, 1, 0))),
            ("exec", Some((2, 1, 0))),
            ("app", None),
        ] {
            let mut ls = Leases::default();
            let id = ls.reserve();
            let lease = ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                run: true,
                ..Default::default()
            });
            let mut proc = my_app("TOY-1", vec![], &lease, false);
            (proc.kind, proc.device) = (kind.into(), None);
            let daemon: Shared = Arc::new(Daemon {
                st: Mutex::new(State {
                    procs: vec![proc],
                    leases: ls,
                    stopping: false,
                    writing: HashSet::new(),
                    pruned_at: 0,
                    slots: Slots::default(),
                    swap: Swap::default(),
                }),
                tx: broadcast::channel(64).0,
                dir: scratch(),
                logs: scratch(),
                built: 0,
                wake: Notify::default(),
                feed: Feed::default(),
            });
            let log = Mutex::new(LogFile::open(&scratch().join("toy.log")).unwrap());
            _ = exec(
                Sink {
                    daemon: &daemon,
                    id: "TOY-1",
                    log: &log,
                    ecosystem: &Toy,
                },
                Toy.run(&target, &Ctx::default()),
                &HashMap::new(),
                None,
                St::Running,
            )
            .await;
            let tests = daemon.lock().procs[0].tests.clone();
            let count = |counts: &Value, key: &str| counts[key].as_u64().unwrap();
            assert_eq!(
                tests.map(|got| (
                    count(&got, "passed"),
                    count(&got, "failed"),
                    count(&got, "skipped")
                )),
                want,
                "{kind}"
            );
        }
    }
}
