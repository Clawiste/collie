use super::handover::{Handover, inherit};
use super::history::HISTORY;
use super::methods::answer;
use super::sim_devices::drain_retirements;
use super::{At as _, Coded, Shared, coded};
use anyhow::{Context as _, Error, Result, bail, ensure};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::ffi::{CString, c_char};
use std::fs;
use std::io;
use std::io::{Read as _, Write as _};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::{Arc, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::time;

const CHECK_LIMIT: Duration = Duration::from_secs(10);

// From libc, which std has no stable wrapper for (`CommandExt::exec` runs a file the kernel refuses
// with /bin/sh, and resets SIGPIPE even when it fails).
unsafe extern "C" {
    fn execv(path: *const c_char, argv: *const *const c_char) -> i32;
}

pub(super) struct Update {
    stream: UnixStream,
    id: Value,
    binary: PathBuf,
}

impl Update {
    pub(super) fn new(stream: UnixStream, id: Value, binary: PathBuf) -> Self {
        // Its frames are written once no runtime is left to wait for them.
        drop(stream.set_nonblocking(false));
        drop(stream.set_write_timeout(Some(Duration::from_secs(2))));
        Self { stream, id, binary }
    }
}

pub(super) fn unavailable(reason: &Error) -> Error {
    let format = reason.downcast_ref().is_some_and(|Coded(code, _)| code == "handover_format");
    let why = if format {
        format!(
            "this collie can't take over from the running daemon ({reason:#}); nothing it runs was \
            stopped. `collie daemon stop` restarts it and stops every process it runs"
        )
    } else {
        format!(
            "the update failed: {reason:#}; nothing changed, and `collie daemon update` can be run \
            again"
        )
    };
    coded("unavailable", why)
}

pub(super) fn check(binary: &Path, file: &Path) -> Result<()> {
    let approval = if cfg!(target_os = "macos") {
        "; macOS may first want the new build approved"
    } else {
        ""
    };
    let mut child = Command::new(binary)
        .args(["--json", "daemon", "--foreground", "--check"])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("can't run {}", binary.display()))?;
    let deadline = Instant::now().checked_add(CHECK_LIMIT);
    let stderr = child.stderr.take();
    // A thread, given up on after the exit: a process the check left behind may hold the pipe.
    let reader = thread::spawn(move || {
        let mut text = vec![];
        if let Some(pipe) = stderr {
            drop(pipe.take(4096).read_to_end(&mut text));
        }
        String::from_utf8_lossy(&text).into_owned()
    });
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if deadline.is_none_or(|at| Instant::now() >= at) {
            drop(child.kill());
            drop(child.wait());
            let limit = CHECK_LIMIT.as_secs();
            bail!("the new build's check took longer than {limit} s{approval}");
        }
        thread::sleep(Duration::from_millis(20));
    };
    if status.success() {
        return Ok(());
    }
    for _ in 0_i32..50_i32 {
        if reader.is_finished() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let said = if reader.is_finished() {
        reader.join().unwrap_or_default()
    } else {
        String::new()
    };
    let Some(first) = said.lines().find(|line| !line.trim().is_empty()) else {
        let hint = if status.signal() == Some(9_i32) { approval } else { "" };
        bail!("the new build's check ended with {status}{hint}");
    };
    let frame: Value = serde_json::from_str(first).unwrap_or_default();
    let error = frame.at("error");
    let message = error.at("message").as_str().unwrap_or(first);
    if error.at("code") == "handover_format" {
        bail!(coded("handover_format", message));
    }
    bail!("the new build's check failed: {message}")
}

pub(super) struct Swapping {
    update: Update,
    daemon: Shared,
    handover: Handover,
}

pub(super) async fn hand_over(daemon: &Shared, mut update: Update, listener: RawFd) -> Swapping {
    let answering = Instant::now();
    loop {
        {
            let st = daemon.lock();
            let frozen = st.writing.iter().all(|id| st.swap.runs.contains_key(id))
                && st.swap.runs.values().all(|run| run.frozen.is_some());
            let answered =
                st.swap.requests.is_empty() || answering.elapsed() > Duration::from_secs(2);
            if answered && st.swap.draining == 0 && st.swap.unread == 0 && frozen {
                break;
            }
        }
        time::sleep(Duration::from_millis(10)).await;
    }
    drain_retirements(daemon).await;
    let handover = Handover::of(&mut daemon.lock(), listener);
    let kept: Vec<&String> = handover.runs.iter().map(|run| &run.id).collect();
    let from = json!({"version": env!("CARGO_PKG_VERSION"), "built": daemon.built});
    let data = json!({"kept": kept, "from": from});
    let frame = json!({"id": update.id, "event": "swapping", "pid": process::id(), "data": data});
    drop(writeln!(update.stream, "{frame}"));
    Swapping {
        update,
        daemon: Arc::clone(daemon),
        handover,
    }
}

impl Swapping {
    pub(super) fn swap(mut self, lock: RawFd, stop: &watch::Receiver<bool>) -> Handover {
        self.handover.lock = lock;
        let file = self.daemon.dir.join("handover.json");
        let err = {
            // `prune` rewrites the history on a thread of its own, which the exec would cut off.
            let _history = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
            match self.replace(&file, stop) {
                Err(err) => err,
                Ok(never) => match never {},
            }
        };
        drop(fs::remove_file(&file));
        elog!("collie: not replaced by {}: {err:#}", self.update.binary.display());
        let refused = if *stop.borrow() {
            coded("stopping", "the daemon is stopping")
        } else {
            unavailable(&err)
        };
        let refusal = answer(&self.daemon, &self.update.id, Err(refused));
        drop(writeln!(self.update.stream, "{refusal}"));
        self.handover
    }

    fn replace(&self, file: &Path, stop: &watch::Receiver<bool>) -> Result<Infallible> {
        ensure!(!*stop.borrow(), "the daemon is stopping");
        self.handover.write(file)?;
        check(&self.update.binary, file)?;
        ensure!(!*stop.borrow(), "the daemon is stopping");
        let path = CString::new(self.update.binary.as_os_str().as_bytes())?;
        let resume = CString::new(file.as_os_str().as_bytes())?;
        let argv: [*const c_char; 6] = [
            path.as_ptr(),
            c"daemon".as_ptr(),
            c"--foreground".as_ptr(),
            c"--resume".as_ptr(),
            resume.as_ptr(),
            ptr::null(),
        ];
        let failed = match inherit(&self.handover, true) {
            Ok(()) => {
                // SAFETY: `path` and `argv`, null-terminated, point to C strings that outlive the
                // call.
                _ = unsafe { execv(path.as_ptr(), argv.as_ptr()) };
                io::Error::last_os_error()
            }
            Err(err) => err,
        };
        drop(inherit(&self.handover, false));
        Err(Error::from(failed).context(format!("can't run {}", self.update.binary.display())))
    }
}
