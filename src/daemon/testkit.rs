use super::handover::{Frozen, Limit, Pipe, Terms};
use super::leases::{Lease, Leases, TTL_MS};
use super::update::Swap;
use super::{Proc, Scope, St, Stage, State};
use crate::builds::Slots;
use crate::eco::{Sim, SimKind, Target};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// A fresh, empty dir under `target/tmp`, so a test daemon's history and logs never touch the real
/// ones.
pub(super) fn scratch() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
    let dir = tmp.join(format!("scratch-{}-{n}", process::id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).unwrap();
    // Above the scratch dir rather than in it, which some tests list: what runs under it never sees
    // the repo's tasks, nor its `offload = false`.
    fs::write(tmp.join("collie.toml"), "offload = true\n").unwrap();
    dir
}

pub(super) fn ci_dib(id: u64, pid: u32, started: &str, acquired_at: u64) -> Lease {
    let at = Some(started.into());
    Lease {
        id,
        holder: "ci".into(),
        resource: "build".into(),
        pid: Some(pid),
        pid_started: at,
        acquired_at,
        expires_at: acquired_at.saturating_add(TTL_MS),
        ..Default::default()
    }
}

pub(super) fn phone() -> Sim {
    Sim {
        udid: "00000000-0000000000000001".into(),
        name: "Test iPhone".into(),
        device: "iPhone 13 Pro".into(),
        runtime: "iOS 27.0".into(),
        slim: None,
        platform: "ios".into(),
    }
}

pub(super) fn state(leases: Leases) -> State {
    State {
        procs: vec![],
        leases,
        stopping: false,
        writing: HashSet::new(),
        pruned_at: 0,
        slots: Slots::default(),
        swap: Swap::default(),
    }
}

pub(super) fn kind(device: &str) -> SimKind {
    SimKind {
        device: String::new(),
        device_name: device.into(),
        runtime: String::new(),
        runtime_name: "iOS 27.0".into(),
    }
}

/// A `MyApp` process held by `w1:p1` on `sim`'s device.
pub(super) fn my_app(id: &str, leases: Vec<u64>, sim: &Lease, launched: bool) -> Proc {
    let target = Target {
        name: "MyApp".into(),
        ecosystem: "xcode".into(),
        dir: "/r".into(),
        kind: "app".into(),
        package: None,
        needs_port: false,
        port: None,
        cargo_target_dir: None,
        offload: None,
        profile: None,
    };
    Proc {
        id: id.into(),
        target: target.name.clone(),
        kind: target.kind.clone(),
        dir: target.dir.clone(),
        state: St::Running,
        code: None,
        signal: None,
        pid: None,
        holder: "w1:p1".into(),
        agent: None,
        terminal: None,
        leases,
        port: None,
        simulator: sim.simulator.clone(),
        device: sim.device.clone(),
        since: 0,
        ended_at: None,
        stage: if launched { Stage::Launched } else { Stage::Built },
        blocked: false,
        tests: None,
        scope: Scope::Full,
        profile: None,
        progress: None,
        steps: None,
        branch: None,
        worktree: target.dir.clone(),
        repo: None,
        output_at: None,
        problems: None,
        usage: None,
        awaits_slot: false,
        remote: None,
        not_copied_back: None,
        ending: None,
        forward: None,
        spec: target,
    }
}

pub(super) fn carrying() -> State {
    let sim = Lease {
        id: 4,
        holder: "w1:p1".into(),
        resource: "simulator".into(),
        simulator: Some(phone()),
        run: true,
        process: Some("app-1".into()),
        ..Default::default()
    };
    let mut app = my_app("app-1", vec![4], &sim, true);
    app.pid = Some(70);
    app.spec.ecosystem = "xcode".into();
    let mut st = state(Leases {
        held: vec![sim],
        next: 9,
        devices: vec![phone().udid],
        groups: vec![(70, "Mon Dec 28 10:00:00 2026".into())],
        ..Default::default()
    });
    st.procs.push(app);
    assert!(st.writing.insert("app-1".into()), "it still writes its log");
    let limit = Some(Limit { ms: 60_000, ends_at: 1_798_450_060_000 });
    st.swap.begin(
        "app-1",
        Terms {
            builds: true,
            command: vec!["sh".into()],
            limit,
        },
    );
    let pipe = |fd| Pipe { fd, unread: b"half".to_vec() };
    st.swap.freeze(
        "app-1",
        Frozen {
            pid: 70,
            stdout: pipe(11_i32),
            stderr: pipe(12_i32),
        },
    );
    st
}
