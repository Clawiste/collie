use super::herdr::Pane;
use super::leases::{Lease, Leases};
use super::lifecycle::adopt_run;
use super::output::Stream;
use super::update::drain;
use super::{Proc, Shared, State, coded};
use crate::eco::{self, Target};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::io;
use std::io::{Read as _, Write as _};
use std::mem;
use std::os::fd::{FromRawFd as _, IntoRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use tokio::net::unix::pipe::Receiver;
use tokio::sync::mpsc;

/// A build reads only its own; the test of the handover's shape says when to raise it.
const FORMAT: u32 = 2;

pub(super) const F_SETFD: i32 = 2;
pub(super) const FD_CLOEXEC: i32 = 1;

// From libc, which std has no stable wrapper for.
unsafe extern "C" {
    pub(super) fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Limit {
    pub(super) ms: u64,
    /// Unix ms.
    pub(super) ends_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Terms {
    pub(super) builds: bool,
    pub(super) command: Vec<String>,
    pub(super) limit: Option<Limit>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Pipe {
    pub(super) fd: RawFd,
    pub(super) unread: Vec<u8>,
}

impl Pipe {
    pub(super) fn of(fd: OwnedFd, mut unread: Vec<u8>, mut later: io::Cursor<Vec<u8>>) -> Self {
        drop(later.read_to_end(&mut unread));
        Self { fd: raw(fd), unread }
    }

    pub(super) fn open(self) -> io::Result<Stream> {
        Ok(Stream::new(receiver(self.fd)?, self.unread))
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Frozen {
    pub(super) pid: u32,
    pub(super) stdout: Pipe,
    pub(super) stderr: Pipe,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Carried {
    pub(super) id: String,
    pub(super) terms: Terms,
    pub(super) frozen: Frozen,
}

/// Everything the next daemon needs to go on where this one stopped. Its descriptors are plain
/// numbers: `check` reads it in a process that doesn't have them.
#[derive(Serialize, Deserialize)]
pub(super) struct Handover {
    format: u32,
    pub(super) listener: RawFd,
    pub(super) lock: RawFd,
    procs: Vec<Kept>,
    pub(super) runs: Vec<Carried>,
    held: Vec<Lease>,
    next_lease: u64,
    devices: Vec<String>,
    retire_failed: Vec<String>,
    pending: Vec<String>,
    groups: Vec<(u32, String)>,
    pub(super) pruned_at: u64,
    drained: Vec<RawFd>,
    panes: Vec<Pane>,
}

#[derive(Serialize, Deserialize)]
struct Kept {
    proc: Proc,
    spec: Target,
}

#[derive(Deserialize)]
struct Format {
    format: u32,
}

impl Handover {
    pub(super) fn of(st: &mut State, listener: RawFd) -> Self {
        let runs = st.swap.runs.iter_mut().filter_map(|(id, run)| {
            Some(Carried {
                id: id.clone(),
                terms: run.terms.clone(),
                frozen: run.frozen.take()?,
            })
        });
        let carried = runs.collect();
        Self {
            format: FORMAT,
            listener,
            lock: -1,
            procs: st
                .procs
                .iter()
                .map(|proc| Kept {
                    proc: proc.clone(),
                    spec: proc.spec.clone(),
                })
                .collect(),
            runs: carried,
            held: st.leases.held.clone(),
            next_lease: st.leases.next,
            devices: st.leases.devices.clone(),
            retire_failed: st.leases.retire_failed.clone(),
            pending: st.leases.pending.clone(),
            groups: st.leases.groups.clone(),
            pruned_at: st.pruned_at,
            drained: st.swap.drained.clone(),
            panes: st.swap.panes.clone(),
        }
    }

    fn read(file: &Path) -> Result<Self> {
        let bytes = fs::read(file)?;
        let Format { format } = serde_json::from_slice(&bytes)?;
        if format != FORMAT {
            let why = format!("it reads handover format {FORMAT}, the daemon writes {format}");
            bail!(coded("handover_format", why));
        }
        let handover: Self = serde_json::from_slice(&bytes)?;
        for run in &handover.runs {
            let kept = handover.procs.iter().find(|kept| kept.proc.id == run.id);
            let found = kept.with_context(|| format!("{} has no process", run.id))?;
            _ = eco::get(&found.spec.ecosystem)?;
        }
        Ok(handover)
    }

    pub(super) fn take(file: &Path) -> Result<Self> {
        let read = Self::read(file);
        drop(fs::remove_file(file));
        let handover = read?;
        inherit(&handover, false)?;
        Ok(handover)
    }

    pub(super) fn write(&self, file: &Path) -> Result<()> {
        drop(fs::remove_file(file));
        let mut out = File::options().write(true).create_new(true).mode(0o600).open(file)?;
        Ok(out.write_all(&serde_json::to_vec(self)?)?)
    }

    pub(super) fn procs(&mut self) -> Vec<Proc> {
        let mut procs = vec![];
        for Kept { mut proc, spec } in mem::take(&mut self.procs) {
            proc.spec = spec;
            procs.push(proc);
        }
        procs
    }

    pub(super) fn writing(&self) -> HashSet<String> {
        self.runs.iter().map(|run| run.id.clone()).collect()
    }

    pub(super) fn dibs(&mut self, dir: &Path, retire: mpsc::UnboundedSender<String>) -> Leases {
        let leases = Leases {
            held: mem::take(&mut self.held),
            next: self.next_lease,
            devices: mem::take(&mut self.devices),
            retire_failed: mem::take(&mut self.retire_failed),
            pending: mem::take(&mut self.pending),
            groups: mem::take(&mut self.groups),
            snapshot: Some(dir.join("leases.json")),
            ..Default::default()
        };
        leases.save();
        for udid in leases.to_retire() {
            drop(retire.send(udid.clone()));
        }
        Leases { retire: Some(retire), ..leases }
    }

    pub(super) fn resume(self, daemon: &Shared) {
        // Without it `adopt_run` says which log it couldn't open.
        drop(fs::create_dir_all(&daemon.logs));
        for run in self.runs {
            adopt_run(daemon, run);
        }
        for fd in self.drained {
            match receiver(fd) {
                Ok(pipe) => drain(daemon, pipe),
                Err(err) => elog!("collie: lost the output of a process left running: {err}"),
            }
        }
        daemon.lock().swap.panes = self.panes;
    }
}

/// Whether `handover`'s descriptors stay open across an exec, and so in every child spawned
/// meanwhile. Sets them all; the first error if one failed.
pub(super) fn inherit(handover: &Handover, on: bool) -> io::Result<()> {
    let pipes = handover
        .runs
        .iter()
        .flat_map(|run| [run.frozen.stdout.fd, run.frozen.stderr.fd])
        .chain(handover.drained.iter().copied());
    let mut res = Ok(());
    for fd in pipes.chain([handover.listener, handover.lock]) {
        // SAFETY: sets a flag of a descriptor; one that isn't open only fails it.
        if unsafe { fcntl(fd, F_SETFD, if on { 0 } else { FD_CLOEXEC }) } == -1_i32 {
            res = res.and_then(|()| Err(io::Error::last_os_error()));
        }
    }
    res
}

/// Takes `fd` from a handover.
///
/// # Safety
///
/// `fd` is open and nothing else owns it: it was made with `raw`, and is taken once.
pub(super) unsafe fn own(fd: RawFd) -> OwnedFd {
    // SAFETY: as the caller promises.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

fn receiver(fd: RawFd) -> io::Result<Receiver> {
    // SAFETY: made with `raw`, in `Pipe::of` or in `drain`, and a handover is resumed once.
    Receiver::from_owned_fd(unsafe { own(fd) })
}

pub(super) fn raw(fd: impl Into<OwnedFd>) -> RawFd {
    fd.into().into_raw_fd()
}

pub(crate) fn check_handover(file: &Path) -> Result<()> {
    Handover::read(file).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Usage;
    use crate::daemon::leases::Service;
    use crate::daemon::testkit::*;
    use crate::eco::Sim;
    use insta::assert_snapshot;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt as _;

    /// When this fails because the shape changed, raise `FORMAT`. Only an added `Option` that both
    /// builds can do without keeps it: then test that a handover without it still loads.
    #[test]
    fn a_change_to_a_handovers_shape_is_noticed() {
        let mut st = carrying();
        let app = st.procs.first_mut().unwrap();
        app.code = Some(0_i32);
        app.signal = Some(9_i32);
        app.agent = Some("claude".into());
        app.terminal = Some("tab-1".into());
        app.port = Some(3000);
        app.device = Some(Sim { platform: "android".into(), ..phone() });
        app.ended_at = Some(2);
        app.tests = Some(json!({"passed": 1_i32}));
        app.profile = Some("release".into());
        app.progress = Some(json!({"done": 1_i32}));
        app.steps = Some(5);
        app.branch = Some("main".into());
        app.repo = Some("/r/.git".into());
        app.output_at = Some(3);
        app.problems = Some(json!({"error": 0_i32}));
        app.usage = Some(Usage { cpu: 1.5, mem: 2 });
        app.remote = Some(json!({"name": "mini"}));
        app.not_copied_back = Some(
            serde_json::from_value(json!({"count": 1_i32, "files": ["a"], "with": ["b"]})).unwrap(),
        );
        app.spec.package = Some("app".into());
        app.spec.port = Some(3000);
        app.spec.cargo_target_dir = Some("/r/target".into());
        app.spec.offload = Some(true);
        app.spec.profile = Some("release".into());
        let lease = st.leases.held.first_mut().unwrap();
        lease.agent = Some("claude".into());
        lease.port = Some(3000);
        lease.device = Some(phone());
        lease.service = Some(Service {
            image: "postgres:17".into(),
            container: "collie-4-1".into(),
            url: "postgres://127.0.0.1:54320/collie".into(),
        });
        lease.pid = Some(71);
        lease.pid_started = Some("Mon Dec 28 10:00:00 2026".into());
        lease.name = Some("db".into());
        lease.priority = Some("ci".into());
        st.leases.retire_failed = vec!["udid-2".into()];
        st.leases.pending = vec!["collie-5-1".into()];
        st.pruned_at = 6;
        st.swap.drained = vec![13_i32];
        st.swap.panes = vec![Pane {
            id: "w1:p1".into(),
            terminal: "term_1".into(),
        }];
        let handover = Handover::of(&mut st, 10);
        assert_snapshot!(serde_json::to_string_pretty(&handover).unwrap());
    }

    #[test]
    fn a_carried_app_keeps_its_simulator() {
        let mut st = carrying();
        st.leases.devices.push("left-over".into());
        let dir = scratch();
        let file = dir.join("handover.json");
        Handover::of(&mut st, 10).write(&file).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "it holds what the processes printed and their args");

        let mut read = Handover::read(&file).unwrap();
        let (retire, mut retired) = mpsc::unbounded_channel();
        let dibs = read.dibs(&dir, retire);
        assert_eq!(json!(dibs.held), json!(st.leases.held));
        assert_eq!(
            (dibs.next, &dibs.devices, &dibs.groups),
            (9, &st.leases.devices, &st.leases.groups)
        );
        let saved = fs::read_to_string(dir.join("next-dib.json")).unwrap();
        assert_eq!(saved, "9", "the next number is saved by the new build");
        assert_eq!(retired.try_recv().unwrap(), "left-over");
        assert!(retired.try_recv().is_err(), "the app's own simulator stays");
        let [app] = read.procs().try_into().ok().expect("one process");
        assert_eq!(json!(app), json!(st.procs[0]));
        assert_eq!(app.spec.ecosystem, "xcode");
    }

    #[test]
    fn a_handover_from_before_runs_stored_their_repo_still_loads() {
        let mut older = json!(Handover::of(&mut carrying(), 10));
        let proc = older["procs"][0]["proc"].as_object_mut().unwrap();
        assert!(proc.remove("repo").is_some(), "a run has its repo now");
        let file = scratch().join("handover.json");
        fs::write(&file, older.to_string()).unwrap();
        let [app] = Handover::read(&file).unwrap().procs().try_into().ok().expect("one process");
        assert_eq!(app.repo, None);
    }

    #[test]
    fn another_format_is_refused_whatever_follows_it() {
        let file = scratch().join("handover.json");
        fs::write(&file, r#"{"format": 3, "procs": "of another shape"}"#).unwrap();
        let refused = check_handover(&file).unwrap_err();
        assert_eq!(refused.to_string(), "it reads handover format 2, the daemon writes 3");
    }
}
