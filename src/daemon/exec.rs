use super::history::{prune_soon, record};
use super::output::{Sink, emit, pump};
use super::slots::Slot;
use super::stop::{kill_group, started};
use super::{D, St, Stage, State, now_ms};
use crate::eco::{Level, Source};
use crate::logs::Record;
use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

/// Reads `child`'s output (`out` and `err`) into the log until it exits: its exit, and the Xcode
/// steps its output counted.
async fn read_output(
    sink: Sink<'_>,
    child: &mut tokio::process::Child,
    out: Source,
    err: Source,
    watch: bool,
) -> (std::io::Result<ExitStatus>, Option<u64>) {
    let Sink { d, id, log, .. } = sink;
    let (mut stdout, mut stderr) =
        (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let (status, drained) = {
        let pumps = async {
            tokio::join!(pump(sink, &mut stdout, out, watch), pump(sink, &mut stderr, err, watch))
        };
        tokio::pin!(pumps);
        let mut drained = None;
        let status = tokio::select! {
            status = child.wait() => status,
            both = &mut pumps => {
                drained = Some(both);
                child.wait().await
            }
        };
        // A pump ends at EOF, which never comes while a process it left running (outside its group,
        // or not killed with it) still holds the pipe; that would hold the slot and `writing` for
        // as long.
        let drained = match drained {
            Some(both) => Some(both),
            None => tokio::time::timeout(Duration::from_secs(5), &mut pumps).await.ok(),
        };
        (status, drained)
    };
    let steps = if let Some((a, b)) = drained {
        a.into_iter().chain(b).find(|pr| pr.unit == "steps").map(|pr| pr.done)
    } else {
        let line = "collie: stopped reading its output 5 s after it exited: a process it left \
                    running still holds it"
            .to_owned();
        emit(
            d,
            id,
            log,
            Record {
                ts: now_ms(),
                source: err,
                level: Level::Warn,
                line,
            },
        );
        // Drained, not closed: a closed pipe would kill the leftover with SIGPIPE on its next
        // write.
        tokio::spawn(async move {
            let (mut a, mut b) = (tokio::io::sink(), tokio::io::sink());
            drop(tokio::join!(
                tokio::io::copy(&mut stdout, &mut a),
                tokio::io::copy(&mut stderr, &mut b)
            ));
        });
        let shown = d.lock().procs.iter().find(|p| p.id == id).and_then(|p| p.progress.clone());
        shown.filter(|pr| pr["unit"] == "steps").and_then(|pr| pr["done"].as_u64())
    };
    (status, steps)
}

/// Runs one phase: its exit, and the Xcode steps it counted (`progress`); None if it could not
/// spawn or the process was stopped meanwhile. A build phase, and every phase of an exec or test
/// run, first waits for a build slot.
pub(super) async fn exec(
    sink: Sink<'_>,
    cmd: std::process::Command,
    env: &HashMap<String, String>,
    port: Option<u16>,
    phase: St,
) -> Option<(ExitStatus, Option<u64>)> {
    let Sink { d, id, log, .. } = sink;
    // The adapter's env (DEVELOPER_DIR from .xcode-version) must beat the caller's, so it is
    // applied again last.
    let own: Vec<_> = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
        .collect();
    let mut cmd = tokio::process::Command::from(cmd);
    // Line by line through the pipe unless the caller says otherwise. ponytail: C programs on stdio
    // still buffer a pipe; only a pty covers them (dropped for launches in cac2a18).
    cmd.envs([("PYTHONUNBUFFERED", "1"), ("NSUnbufferedIO", "YES")]);
    cmd.envs(env)
        .envs(own)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(p) = port {
        cmd.env("PORT", p.to_string());
    }
    let (out, err) = if phase == St::Building {
        (Source::Build, Source::Build)
    } else {
        (Source::Stdout, Source::Stderr)
    };
    let kind = d.lock().procs.iter().find(|p| p.id == id).map(|p| p.kind.clone());
    // An app's or server's run phase holds none: it may run for hours, and its CPU isn't a build's.
    let _slot = if phase == St::Building || matches!(kind.as_deref(), Some("exec" | "test")) {
        Some(Slot::take(d, id).await?)
    } else {
        None
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(x) => {
            emit(
                d,
                id,
                log,
                Record {
                    ts: now_ms(),
                    source: err,
                    level: Level::Error,
                    line: format!("spawn failed: {x}"),
                },
            );
            return None;
        }
    };
    let pid = child.id();
    let watch = {
        let mut st = d.lock();
        let watch = match st.procs.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                p.pid = pid;
                (p.state, p.output_at) = (phase, Some(now_ms()));
                if phase == St::Running {
                    let bare = p.simulator.is_none() && p.device.is_none();
                    p.stage = p.stage.max(if bare { Stage::Launched } else { Stage::Built });
                }
                // A test run launches no app of its own; its output mustn't pass for the launch
                // line either.
                Some(phase == St::Running && p.stage != Stage::Launched && p.t.kind != "test")
            }
            None => None,
        };
        if watch.is_some() {
            st.writing.insert(id.to_owned());
        }
        watch
    };
    let Some(watch) = watch else {
        if let Some(pid) = pid {
            kill_group(pid).await;
        }
        return None;
    };
    d.changed();
    // After `p.pid` is set, so a stop meanwhile still finds the group to kill.
    // ponytail: a SIGKILL between spawn and this record orphans the group; record before spawn
    // (pre_exec) if that bites
    if let Some(p) = pid
        && let Ok(Some(at)) = tokio::task::spawn_blocking(move || started(p)).await
    {
        let mut st = d.lock();
        st.leases.groups.push((p, at));
        st.leases.save();
    }
    let (status, steps) = read_output(sink, &mut child, out, err, watch).await;
    {
        let mut st = d.lock();
        if let Some(p) = st.procs.iter_mut().find(|p| p.id == id) {
            p.progress = None;
        }
        st.writing.remove(id);
        st.leases.groups.retain(|(g, _)| Some(*g) != pid);
        st.leases.save();
    }
    d.changed();
    status.ok().map(|s| (s, steps))
}

pub(super) fn finish(d: &D, id: &str, status: Option<ExitStatus>) {
    {
        let mut st = d.lock();
        let State { procs, leases, .. } = &mut *st;
        // A run that ends while queued (its build failed) mustn't be handed the device later, nor
        // keep one handed to it during the build.
        leases.queue.retain(|w| w.process.as_deref() != Some(id));
        leases.remove(|l| l.process.as_deref() == Some(id), now_ms());
        let Some(p) = procs.iter_mut().find(|p| p.id == id) else {
            return;
        };
        (p.code, p.signal) = (status.and_then(|s| s.code()), status.and_then(|s| s.signal()));
        p.state = match p.ending {
            Some(ending) => ending,
            None if status.is_some_and(|s| s.success()) => St::Exited,
            None => St::Crashed,
        };
        (p.pid, p.ended_at, p.blocked) = (None, Some(now_ms()), false);
        // A simulator whose app never launched (failed build or launch, and every test run, which
        // never gets `launched`) stays leased to the ended process, so the holder's next run (of
        // any test target in the same dir, for a test) carries it; stop, pane close, TTL, release
        // or another holder's run still retire it. Not after a timeout: a hung run may have left
        // the device wedged, so the next run gets a fresh one.
        let kept: Vec<u64> = if p.simulator.is_some()
            && p.stage != Stage::Launched
            && p.ending != Some(St::TimedOut)
        {
            leases
                .held
                .iter()
                .filter(|l| l.simulator.is_some() && p.leases.contains(&l.id))
                .map(|l| l.id)
                .collect()
        } else {
            vec![]
        };
        let ids: Vec<u64> = std::mem::take(&mut p.leases)
            .into_iter()
            .filter(|lease_id| !kept.contains(lease_id))
            .collect();
        p.leases = kept;
        leases.remove(|l| ids.contains(&l.id), now_ms());
        record(&d.dir, p);
        drop(st);
    }
    d.changed();
    prune_soon(d);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::leases::{Ask, Lease, Leases};
    use crate::daemon::lifecycle::run_limit;
    use crate::daemon::results::only_args;
    use crate::daemon::run_leases::{carry, sim_fits};
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon};
    use crate::eco::{self, Ctx, Ecosystem, Resource, Sim, Target};
    use crate::logs::LogFile;
    use anyhow::Result;
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tokio::sync::{broadcast, mpsc};

    #[test]
    fn unlaunched_failure_keeps_the_simulator_but_an_app_exit_retires_it() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases { retire: Some(tx), ..Default::default() };
        let mut sim_lease = |udid: &str| {
            let id = ls.reserve();
            let sim = Sim {
                udid: udid.into(),
                name: format!("collie {id}"),
                device: "iPhone 18 Pro".into(),
                runtime: "iOS 27.0".into(),
                slim: None,
                platform: "ios".into(),
            };
            ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                simulator: Some(sim),
                run: true,
                ..Default::default()
            })
        };
        let (failed, exited) = (sim_lease("FAILED"), sim_lease("EXITED"));
        let mut building = my_app("APP-1", vec![failed.id], &failed, false);
        building.state = St::Building;
        let running = my_app("APP-2", vec![exited.id], &exited, true);
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![building, running],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "APP-1", Some(ExitStatus::from_raw(1 << 8)));
        finish(&d, "APP-2", Some(ExitStatus::from_raw(0)));
        assert_eq!(rx.try_recv().unwrap(), "EXITED");
        assert!(rx.try_recv().is_err(), "the build failure's device stays");
        let mut st = d.lock();
        assert_eq!(st.procs[0].state, St::Crashed);
        let carried = carry(
            &mut st,
            |p| p.id == "APP-1" && p.holder == "w1:p1",
            sim_fits(&kind("iPhone 18 Pro"), None),
        );
        drop(st);
        assert_eq!(carried.map(|l| l.id), Some(failed.id));
    }

    #[test]
    fn a_timed_out_run_retires_its_simulator_while_a_failed_test_run_keeps_it() {
        assert_eq!(json!(St::TimedOut), "timed-out");
        let ms = |ms| Some(Duration::from_millis(ms));
        assert_eq!(run_limit("test", None), ms(30 * 60 * 1000), "tests default to 30 min");
        assert_eq!(run_limit("test", Some(0)), None, "0 turns it off");
        assert_eq!(run_limit("bin", None), None, "other kinds have none");
        assert_eq!(run_limit("exec", Some(500)), ms(500));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases { retire: Some(tx), ..Default::default() };
        let mut sim_lease = |udid: &str| {
            let id = ls.reserve();
            let sim = Sim {
                udid: udid.into(),
                name: format!("collie {id}"),
                device: "iPhone 18 Pro".into(),
                runtime: "iOS 27.0".into(),
                slim: None,
                platform: "ios".into(),
            };
            ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                simulator: Some(sim),
                run: true,
                ..Default::default()
            })
        };
        let (failed, hung) = (sim_lease("FAILED"), sim_lease("HUNG"));
        let test = |id: &str, l: &Lease, timed_out: bool| {
            let mut p = my_app(id, vec![l.id], l, false);
            (p.t.kind, p.ending) = ("test".into(), timed_out.then_some(St::TimedOut));
            assert!(!p.ended(), "being killed is not ended yet");
            p
        };
        let procs = vec![test("T-1", &failed, false), test("T-2", &hung, true)];
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs,
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "T-1", Some(ExitStatus::from_raw(65 << 8)));
        finish(&d, "T-2", Some(ExitStatus::from_raw(15)));
        assert_eq!(rx.try_recv().unwrap(), "HUNG");
        assert!(rx.try_recv().is_err(), "the failed run's device stays for the next run");
        let st = d.lock();
        let v = json!(st.procs[1]);
        assert_eq!(
            (&v["state"], &v["signal"], v["ended_at"].is_u64()),
            (&json!("timed-out"), &json!(15), true),
            "finish keeps the state"
        );
        assert!(st.procs[1].ended() && st.procs[1].leases.is_empty());
        assert_eq!((st.procs[0].state, &st.procs[0].leases), (St::Crashed, &vec![failed.id]));
    }

    #[test]
    fn a_mirror_whose_twin_was_stopped_ends_stopped() {
        let mut mirror = my_app("APP-2", vec![], &Lease::default(), true);
        mirror.ending = Some(St::Stopped);
        let mut st = state(Leases::default());
        st.procs.push(mirror);
        let d: D = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "APP-2", Some(ExitStatus::from_raw(15)));
        let locked = d.lock();
        assert!(locked.procs[0].ended() && locked.procs[0].state == St::Stopped);
        drop(locked);
    }

    #[test]
    fn a_failed_device_build_releases_the_device_to_the_waiter() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let (_, mut rx) = ls.enqueue(
            Ask {
                holder: "w1:p2",
                device: Some(phone()),
                ..Default::default()
            },
            None,
            0,
        );
        let mut building = my_app("APP-1", vec![l.id], &l, false);
        building.state = St::Building;
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![building],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "APP-1", Some(ExitStatus::from_raw(1 << 8)));
        assert_eq!(
            rx.try_recv().unwrap().holder,
            "w1:p2",
            "unlike a simulator, it doesn't stay with the ended process"
        );
    }

    #[tokio::test]
    async fn a_device_run_is_not_launched_at_spawn() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let mut port_only = my_app("NODE-1", vec![], &l, false);
        port_only.device = None;
        let procs = vec![my_app("APP-1", vec![l.id], &l, false), port_only];
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs,
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let log = Mutex::new(LogFile::open(&tmp.join("device-launched.log")).unwrap());
        let t0 = now_ms();
        for proc_id in ["APP-1", "NODE-1"] {
            exec(
                Sink {
                    d: &d,
                    id: proc_id,
                    log: &log,
                    e: &eco::Xcode,
                },
                std::process::Command::new("true"),
                &HashMap::new(),
                None,
                St::Running,
            )
            .await;
        }
        let stages: Vec<Stage> = d.lock().procs.iter().map(|p| p.stage).collect();
        assert_eq!(stages, [Stage::Built, Stage::Launched]);
        assert!(
            d.lock().procs.iter().all(|p| p.output_at.is_some_and(|t| t >= t0)),
            "a silent phase's start counts as output"
        );
    }

    #[tokio::test]
    async fn a_lock_wait_blocks_until_newer_output_and_the_end_is_stamped() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            run: true,
            ..Default::default()
        });
        let mut p = my_app("TASK-1", vec![], &l, false);
        p.device = None;
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![p],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let log = Mutex::new(LogFile::open(&tmp.join("lock-wait.log")).unwrap());
        let sh = |script: &str| {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", script]);
            c
        };
        let blocked = |daemon: &D| daemon.lock().procs[0].blocked;
        let lock = "echo '    Blocking waiting for file lock on build directory' >&2";
        exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(lock),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert!(blocked(&d));
        exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(&format!("{lock}; echo '   Compiling beta v0.1.0' >&2")),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert!(!blocked(&d), "a newer line clears it");
        exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(lock),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert_eq!(d.lock().procs[0].ended_at, None);
        finish(&d, "TASK-1", Some(ExitStatus::from_raw(0)));
        let v = json!(d.lock().procs[0]);
        assert!(v["ended_at"].as_u64().is_some_and(|t| t <= now_ms()), "{v}");
        assert_eq!(
            (&v["blocked"], &v["state"], &v["code"], &v["signal"]),
            (&json!(false), &json!("exited"), &json!(0), &Value::Null)
        );
        // Killed by SIGKILL (a raw wait status of 9): no exit code, the signal instead.
        finish(&d, "TASK-1", Some(ExitStatus::from_raw(9)));
        let killed = json!(d.lock().procs[0]);
        assert_eq!(
            (&killed["state"], &killed["code"], &killed["signal"]),
            (&json!("crashed"), &Value::Null, &json!(9))
        );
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
            }])
        }
        fn needs(&self, _: &Target) -> Vec<Resource> {
            vec![]
        }
        fn build(&self, _: &Target, _: &Ctx) -> Option<std::process::Command> {
            None
        }
        fn run(&self, _: &Target, _: &Ctx) -> std::process::Command {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", "echo 'pass a'; echo 'fail b'; echo 'pass c'"]);
            c
        }
        fn classify(&self, _: Source, line: &str) -> (Level, String) {
            (Level::Info, line.into())
        }
        fn outcome(&self, line: &str) -> Option<&'static str> {
            [("pass ", "passed"), ("fail ", "failed")]
                .iter()
                .find(|(p, _)| line.starts_with(p))
                .map(|(_, o)| *o)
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
        fn needs(&self, t: &Target) -> Vec<Resource> {
            Toy.needs(t)
        }
        fn build(&self, t: &Target, ctx: &Ctx) -> Option<std::process::Command> {
            Toy.build(t, ctx)
        }
        fn run(&self, t: &Target, ctx: &Ctx) -> std::process::Command {
            Toy.run(t, ctx)
        }
        fn classify(&self, src: Source, line: &str) -> (Level, String) {
            Toy.classify(src, line)
        }
    }

    #[tokio::test]
    async fn an_ecosystem_needs_only_the_trait_for_counts_only_and_args() {
        let t = Toy.detect(Path::new("/w")).unwrap().remove(0);
        let strings = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            only_args(&Toy, &t, &strings(&["a", "c"]), strings(&["-v"])).unwrap(),
            ["-v", "--only=a", "--only=c"],
            "its own select"
        );
        assert_eq!(
            only_args(&Toy, &t, &[], strings(&["-v"])).unwrap(),
            ["-v"],
            "none: the whole run"
        );
        let refused = only_args(&Bare, &t, &strings(&["a"]), vec![]).unwrap_err();
        assert_eq!(
            refused.downcast_ref::<Coded>().unwrap().0,
            "bad_request",
            "the default select refuses"
        );
        assert!(
            Bare.check_args(&t, &strings(&["-v"])).is_ok(),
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
            let l = ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                run: true,
                ..Default::default()
            });
            let mut p = my_app("TOY-1", vec![], &l, false);
            (p.kind, p.device) = (kind.into(), None);
            let d: D = Arc::new(Daemon {
                st: Mutex::new(State {
                    procs: vec![p],
                    leases: ls,
                    stopping: false,
                    writing: HashSet::new(),
                    pruned_at: 0,
                    slots: Slots::default(),
                }),
                tx: broadcast::channel(64).0,
                dir: scratch(),
                logs: scratch(),
                built: 0,
                wake: tokio::sync::Notify::default(),
            });
            let log = Mutex::new(LogFile::open(&scratch().join("toy.log")).unwrap());
            exec(
                Sink { d: &d, id: "TOY-1", log: &log, e: &Toy },
                Toy.run(&t, &Ctx::default()),
                &HashMap::new(),
                None,
                St::Running,
            )
            .await;
            let tests = d.lock().procs[0].tests.clone();
            let count = |counts: &Value, k: &str| counts[k].as_u64().unwrap();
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
