use crate::daemon::{self, At as _, Coded, coded};
use anyhow::{Context as _, Error, Result, bail};
use serde_json::{Value, json};
use std::env;
use std::io;
use std::io::{BufRead as _, BufReader, Write as _};
use std::iter;
use std::net::Shutdown;
#[cfg(target_os = "macos")]
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::parent_id;
use std::path::Path;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::thread;
use std::time::{Duration, Instant};

// From libc, which std has no stable wrapper for.
#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
}

pub(crate) fn holder() -> String {
    holder_from(|key| env::var(key).ok(), parent_id())
}

/// The herdr pane first: herdr's pane-close release looks holders up by pane id, so an override
/// mustn't hide it. Claude Code runs each Bash call in a fresh shell, so its session id, not the
/// parent shell, keeps one holder.
// ponytail: other agent harnesses that spawn a fresh shell per call fall back to `host:<ppid>`;
// they can set COLLIE_HOLDER. CLAUDE_CODE_SESSION_ID is observed, not a documented Claude Code
// contract: without it, holders fall back to `host:<ppid>` (per call).
fn holder_from(env: impl Fn(&str) -> Option<String>, ppid: u32) -> String {
    let set = |key| env(key).filter(|value: &String| !value.is_empty());
    env("HERDR_PANE_ID")
        .or_else(|| set("COLLIE_HOLDER"))
        .or_else(|| set("CLAUDE_CODE_SESSION_ID").map(|id| format!("claude:{id}")))
        .unwrap_or_else(|| format!("host:{ppid}"))
}

/// Set by the last response when the daemon that sent it runs an older build than this binary: what
/// to tell the user, and the daemon's build time.
pub(crate) static STALE: Mutex<Option<(String, u64)>> = Mutex::new(None);

/// The warning for a daemon built at `daemon` (Unix ms of its binary at its start; None: a build
/// from before daemons reported it) talking to this binary, built at `me`.
fn stale(daemon: Option<u64>, me: u64) -> Option<String> {
    let older = daemon.is_none_or(|built| built < me);
    older.then(|| {
        "the collie daemon runs an older build than this collie; `collie daemon update` moves it \
        to this build and keeps running servers and apps, but holds new runs until builds and \
        tests end, so it's the user's call"
            .into()
    })
}

/// Sends one request carrying the caller's holder and cwd (unless `params` names one); yields its
/// response frames.
pub(crate) fn send(
    method: &str,
    params: Value,
) -> Result<impl Iterator<Item = Result<Value>> + use<>> {
    send_with(method, params, true, true, None)
}

/// `send`; without `start`, an error when no daemon runs instead of starting one; without
/// `reconnects`, an error when the daemon moves to another build instead of waiting for that one.
/// At `gives_up` it closes its writing side: a run that an update still holds then fails with
/// `timeout` and never starts, one that is being started goes on.
pub(crate) fn send_with(
    method: &str,
    mut params: Value,
    start: bool,
    reconnects: bool,
    gives_up: Option<Instant>,
) -> Result<impl Iterator<Item = Result<Value>> + use<>> {
    #[cfg(test)]
    no_daemon_in_tests(method);
    if params.at("cwd").is_null() {
        *params.at_mut("cwd") = env::current_dir()?.to_string_lossy().into();
    }
    *params.at_mut("holder") = holder().into();
    *params.at_mut("terminal") = env::var("HC_TERMINAL_ID").ok().into();
    if let Ok(run) = env::var("COLLIE_RUN")
        && !run.is_empty()
        && (method == "daemon.update" || daemon::can_be_held(method, &params))
    {
        *params.at_mut("within") = run.into();
    }
    let stream = match UnixStream::connect(daemon::socket_path()) {
        Ok(stream) => stream,
        Err(err) if !start => return Err(err.into()),
        // Set in a GitHub Actions job: a daemon started here would be the job's child, which the
        // runner kills (and with it every process the daemon runs) when the job ends or is
        // cancelled.
        Err(_) if env::var_os("RUNNER_TRACKING_ID").is_some() => {
            return Err(coded(
                "unavailable",
                "no collie daemon is running, and a CI job doesn't start one: run it as a \
                LaunchAgent (README, CI)",
            ));
        }
        Err(_) => {
            daemon::start(false)?;
            UnixStream::connect(daemon::socket_path())?
        }
    };
    ask(&stream, method, &params, gives_up)?;
    let sent = method.to_owned();
    let check = !matches!(method, "daemon.stop" | "daemon.update");
    let mut lines = BufReader::new(stream).lines();
    let mut resent = false;
    let mut answered = move || loop {
        let line = match lines.next() {
            None => return Ok(None),
            Some(Err(_)) if resent => bail!("daemon closed the connection"),
            Some(read) => read?,
        };
        let msg: Value = serde_json::from_str(&line)?;
        if reconnects && let Some(resend) = msg.get("resend").and_then(Value::as_object) {
            let since = Instant::now();
            for (key, value) in resend {
                *params.at_mut(key) = value.clone();
            }
            let next = reconnect(&daemon::socket_path(), Duration::from_secs(30))?;
            if let Some(ms) = resend.get("timeout_ms").and_then(Value::as_u64) {
                let gone = u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX);
                *params.at_mut("timeout_ms") = ms.saturating_sub(gone).into();
            }
            if ask(&next, &sent, &params, gives_up).is_err() {
                bail!("daemon closed the connection");
            }
            resent = true;
            lines = BufReader::new(next).lines();
            continue;
        }
        if check && msg.get("id").is_some() {
            let built = msg.get("built").and_then(Value::as_u64);
            *STALE.lock().unwrap_or_else(PoisonError::into_inner) =
                stale(built, daemon::build_time()).map(|w| (w, built.unwrap_or_default()));
        }
        if let Some(error) = msg.get("error") {
            return Err(coded(
                error["code"].as_str().unwrap_or("error"),
                error["message"].as_str().unwrap_or_default(),
            ));
        }
        return Ok(Some(msg));
    };
    Ok(iter::from_fn(move || answered().transpose()))
}

fn ask(
    mut stream: &UnixStream,
    method: &str,
    params: &Value,
    gives_up: Option<Instant>,
) -> io::Result<()> {
    // With SIGPIPE at its default (`main`), a write to a daemon that has gone would end the CLI
    // without a word; this keeps it an error.
    #[cfg(target_os = "macos")]
    {
        const SOL_SOCKET: i32 = 0xffff;
        const SO_NOSIGPIPE: i32 = 0x1022;
        let on = 1_i32;
        let fd = AsRawFd::as_raw_fd(stream);
        // SAFETY: `fd` is `stream`'s open socket for the call, which only reads `on`'s 4 bytes.
        unsafe {
            _ = setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &raw const on, 4);
        }
    }
    writeln!(stream, "{}", json!({"id": 1_i32, "method": method, "params": params}))?;
    if let Some(at) = gives_up {
        let writing = stream.try_clone()?;
        drop(thread::spawn(move || {
            thread::sleep(at.saturating_duration_since(Instant::now()));
            writing.shutdown(Shutdown::Write)
        }));
    }
    Ok(())
}

/// Connects to the daemon an update leaves behind, once it answers; never starts one, and fails
/// after `limit`. A connection waits unread while the update goes on, and just ends when the new
/// build dies: a request sent on it could neither subtract that time nor tell whether it ran.
fn reconnect(sock: &Path, limit: Duration) -> Result<UnixStream> {
    let since = Instant::now();
    loop {
        let serving = UnixStream::connect(sock).and_then(|stream| {
            // `set_read_timeout` refuses zero.
            let left = limit.saturating_sub(since.elapsed()).max(Duration::from_millis(1));
            stream.set_read_timeout(Some(left))?;
            ask(&stream, "status", &json!({}), None)?;
            let mut line = String::new();
            _ = BufReader::new(&stream).read_line(&mut line).map_err(|err| {
                if err.kind() == io::ErrorKind::WouldBlock {
                    io::ErrorKind::TimedOut.into()
                } else {
                    err
                }
            })?;
            let status: Value = serde_json::from_str(&line)?;
            if status.get("resend").is_some() {
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            // macOS 27.0 refuses this once the daemon has gone, which sending then reports.
            drop(stream.set_read_timeout(None));
            Ok(stream)
        });
        match serving {
            Ok(stream) => return Ok(stream),
            Err(err) if err.kind() == io::ErrorKind::NotFound || since.elapsed() >= limit => {
                let why = "the daemon did not come back from moving to another build (see \
                    daemon.log); run it again";
                return Err(Error::from(err).context(Coded("unavailable".into(), why.into())));
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
pub(crate) fn no_daemon_in_tests(method: &str) {
    panic!(
        "a unit test sent `{method}` to the collie daemon: move what it tests into a pure fn that \
        needs none"
    );
}

pub(crate) fn request(method: &str, params: Value) -> Result<Value> {
    request_with(method, params, true, true)
}

/// `request`; `start` and `reconnects` as in `send_with`.
pub(crate) fn request_with(
    method: &str,
    params: Value,
    start: bool,
    reconnects: bool,
) -> Result<Value> {
    let frame = send_with(method, params, start, reconnects, None)?
        .next()
        .context("daemon closed the connection")??;
    Ok(frame.at("result").clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::process;

    #[test]
    #[should_panic(expected = "a unit test sent `status` to the collie daemon")]
    fn a_unit_test_cannot_reach_the_daemon() {
        drop(request_with("status", json!({}), false, true));
    }

    #[test]
    fn a_new_build_that_accepts_but_never_answers_is_given_up_on() {
        let sock = env::temp_dir().join(format!("collie-hangs-{}.sock", process::id()));
        let listener = UnixListener::bind(&sock).unwrap();
        let hanging = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            BufReader::new(stream).lines().map_while(io::Result::ok).collect::<Vec<_>>()
        });
        let given_up = reconnect(&sock, Duration::from_millis(200));
        drop(fs::remove_file(&sock));
        let err = given_up.unwrap_err();
        assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "unavailable");
        assert!(err.to_string().ends_with("(see daemon.log); run it again"), "{err}");
        let asked = hanging.join().unwrap();
        assert_eq!(asked.len(), 1, "the request itself was not sent: {asked:?}");
        assert!(asked[0].contains("\"status\""), "{asked:?}");
    }

    #[test]
    fn warns_only_about_a_daemon_older_than_the_client() {
        assert!(stale(None, 5).is_some(), "a daemon from before `built` existed");
        assert!(stale(Some(4), 5).unwrap().contains("`collie daemon update`"));
        assert!(stale(Some(5), 5).is_none());
        assert!(stale(Some(6), 5).is_none(), "an older client talking to a newer daemon");
    }

    #[test]
    fn holder_precedence() {
        let holder_of = |vars: &[(&str, &str)]| {
            holder_from(
                |key| vars.iter().find(|(n, _)| *n == key).map(|(_, value)| value.to_string()),
                42,
            )
        };
        let all = [
            ("HERDR_PANE_ID", "w1:p2"),
            ("COLLIE_HOLDER", "ci"),
            ("CLAUDE_CODE_SESSION_ID", "s1"),
        ];
        assert_eq!(holder_of(&all), "w1:p2");
        assert_eq!(holder_of(&all[1..]), "ci");
        assert_eq!(
            holder_of(&[("COLLIE_HOLDER", ""), ("CLAUDE_CODE_SESSION_ID", "s1")]),
            "claude:s1",
            "empty doesn't pin"
        );
        assert_eq!(holder_of(&[("CLAUDE_CODE_SESSION_ID", "")]), "host:42");
    }
}
