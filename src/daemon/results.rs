use super::history::{HISTORY, of_worktree, read_history, records};
use super::{D, coded};
use crate::eco::{Ctx, Ecosystem, Target};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// One target's runs' results (oldest first), merged into each test's newest result, and their
/// `sep`. A full run drops the tests gone from it (renamed, deleted); a run of some tests only
/// (`"only": true`) drops none, and the tests it adds stay until the next full run.
pub(super) fn merge_results(runs: impl Iterator<Item = Value>) -> (Value, Vec<Value>) {
    let (mut sep, mut tests, mut at) = (Value::Null, Vec::<Value>::new(), HashMap::new());
    let mut kept: Option<HashSet<String>> = None;
    for v in runs {
        sep = v["sep"].clone();
        let ids = v["tests"].as_array().into_iter().flatten().map(|t| t["id"].to_string());
        match &mut kept {
            Some(k) if v["only"] == true => k.extend(ids),
            _ if v["only"] == true => {}
            _ => kept = Some(ids.collect()),
        }
        for t in v["tests"].as_array().into_iter().flatten() {
            if let Some(&i) = at.get(&t["id"].to_string()) {
                tests[i] = t.clone();
            } else {
                at.insert(t["id"].to_string(), tests.len());
                tests.push(t.clone());
            }
        }
    }
    if let Some(kept) = kept {
        tests.retain(|t| kept.contains(&t["id"].to_string()));
    }
    (sep, tests)
}

/// Adds `outcome` to a test run's totals.
pub(super) fn count(tests: &mut Option<Value>, outcome: &str) {
    let t = tests.get_or_insert_with(
        || json!({"passed": 0, "failed": 0, "skipped": 0, "duration_ms": null}),
    );
    t[outcome] = (t[outcome].as_u64().unwrap_or_default() + 1).into();
}

/// The adapter's results for ended test run `id`, written to `<id>.tests.json` beside its log
/// (`ctx.log`) with each test's `path` (its id split on `sep`) and `process`, and their totals; the
/// totals replace the live counts. Without results (a runner the adapter can't read, a failed
/// parse) the live counts stay. `partial` (some tests only, or cut short) marks them `"only":
/// true`, so `merge_results` drops no test for missing from them.
pub(super) async fn save_results(
    d: &D,
    id: &str,
    e: &'static dyn Ecosystem,
    t: Target,
    ctx: Ctx,
    partial: bool,
) {
    let pid = id.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        let recs = records(&ctx.log, &pid);
        e.results(&t, &ctx, &recs)
    });
    let Ok(Some(mut v)) = read.await else { return };
    let sep = v["sep"].as_str().unwrap_or("/").to_owned();
    let (mut totals, mut ms) = (None, None);
    for test in v["tests"].as_array_mut().into_iter().flatten() {
        test["path"] = test["id"]
            .as_str()
            .unwrap_or_default()
            .split(sep.as_str())
            .collect::<Vec<_>>()
            .into();
        test["process"] = id.into();
        count(&mut totals, test["status"].as_str().unwrap_or("failed"));
        if let Some(took) = test["duration_ms"].as_u64() {
            ms = Some(ms.unwrap_or(0) + took);
        }
    }
    let Some(mut totals) = totals else { return };
    totals["duration_ms"] = ms.into();
    (v["process"], v["totals"]) = (id.into(), totals.clone());
    v["only"] = partial.into();
    if let Err(x) = std::fs::write(d.logs.join(format!("{id}.tests.json")), v.to_string()) {
        elog!("collie: couldn't write {id}'s test results: {x}");
    }
    if let Some(p) = d.lock().procs.iter_mut().find(|p| p.id == id) {
        p.tests = Some(totals);
    }
}

/// `run`'s `args` with `only`'s test ids (from `tests`) as `e`, `t`'s ecosystem, selects them.
/// Empty runs it all.
pub(super) fn only_args(
    e: &dyn Ecosystem,
    t: &Target,
    only: &[String],
    args: Vec<String>,
) -> Result<Vec<String>> {
    if only.is_empty() {
        return Ok(args);
    }
    e.select(t, only, args)
}

/// `tests`: process `p["process"]`'s results, else `target`'s merged across its runs in the dir
/// nearest above `cwd` in this worktree.
pub(super) fn tests(
    d: &D,
    p: &Value,
    target: Option<&str>,
    cwd: &Path,
    here: Option<&Path>,
) -> Result<Value> {
    let results = |id: &str| -> Option<Value> {
        serde_json::from_slice(&std::fs::read(d.logs.join(format!("{id}.tests.json"))).ok()?).ok()
    };
    if let Some(id) = p["process"].as_str() {
        // As `logs`' `process`: an id names a file in the logs dir.
        if id.contains('/') || id.starts_with('.') {
            bail!(coded("bad_request", format!("bad process id {id:?}")));
        }
        return results(id).ok_or_else(|| coded("not_found", format!("no test results for {id}")));
    }
    let name = target.context("missing target or process")?;
    let mut runs = {
        let _g = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        read_history(&d.dir)
    };
    // The target's runs in this worktree, in the dir nearest above cwd: not a same-named target's
    // elsewhere, nor a workspace's above a package's.
    runs.retain(|r| {
        r["target"] == name
            && r["kind"] != "exec"
            && of_worktree(r, here, cwd)
            && r["dir"].as_str().is_some_and(|dir| !dir.is_empty() && cwd.starts_with(dir))
    });
    let nearest = runs
        .iter()
        .filter_map(|r| r["dir"].as_str())
        .max_by_key(|dir| dir.len())
        .map(String::from);
    runs.retain(|r| r["dir"].as_str() == nearest.as_deref());
    let (sep, tests) = merge_results(runs.iter().filter_map(|r| results(r["id"].as_str()?)));
    if tests.is_empty() {
        bail!(coded("not_found", format!("no test results for {name}")));
    }
    Ok(json!({"sep": sep, "tests": tests}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon, State};
    use crate::eco::{self, Level, Source};
    use crate::logs::{LogFile, Record};
    use std::sync::{Arc, Mutex};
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
        };
        let s = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        let map = |t: &Target, only: &[&str], args: &[&str]| {
            only_args(eco::get(&t.ecosystem), t, &s(only), s(args))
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
        for t in [
            target("node", "test"),
            target("cargo", "bin"),
            target("xcode", "app"),
        ] {
            let e = map(&t, &["x"], &[]).unwrap_err();
            assert_eq!(e.downcast_ref::<Coded>().unwrap().0, "bad_request");
        }
    }

    #[tokio::test]
    async fn a_stopped_runs_results_drop_no_tests() {
        let logs = scratch();
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![],
                leases: Leases::default(),
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: logs.clone(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let mut log = LogFile::open(&logs.join("stopped.log")).unwrap();
        log.append(&Record {
            ts: 0,
            source: Source::Stdout,
            level: Level::Info,
            line: "test tests::a ... ok".into(),
        });
        let t = Target {
            name: "cargo test".into(),
            ecosystem: "cargo".into(),
            dir: "/w".into(),
            kind: "test".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
        };
        save_results(
            &d,
            "stopped",
            eco::get("cargo"),
            t,
            Ctx {
                log: logs.join("stopped.log"),
                ..Default::default()
            },
            true,
        )
        .await;
        let saved: Value =
            serde_json::from_slice(&std::fs::read(logs.join("stopped.tests.json")).unwrap())
                .unwrap();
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
            let tests: Vec<_> =
                tests.iter().map(|(id, s)| json!({"id": id, "status": s})).collect();
            json!({"sep": "::", "only": only, "tests": tests})
        };
        let ids = |runs: Vec<Value>| {
            merge_results(runs.into_iter())
                .1
                .iter()
                .map(|t| format!("{}={}", t["id"].as_str().unwrap(), t["status"].as_str().unwrap()))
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
}
