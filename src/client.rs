use crate::daemon::{self, At as _, Coded, coded};
use anyhow::{Context as _, Error, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::cell::Cell;
use std::env;
use std::fs::File;
use std::io;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::iter;
use std::mem;
use std::net::Shutdown;
#[cfg(target_os = "macos")]
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::parent_id;
use std::path::Path;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::mpsc::{self, TryRecvError};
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

pub(crate) const NO_ANSWER: &str = "the daemon has not answered for 30 s and may still do this \
    later; if it stays stuck, `collie daemon stop` says how to end it";

thread_local! {
    /// Whether a request without `reconnects` went unanswered on this thread: later ones then fail
    /// without waiting, until the pane clears it for its next event.
    pub(crate) static RAN_OUT: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy)]
enum Patience {
    Asks { quiet: Duration, limit: Duration },
    Brief(Duration),
}

impl Patience {
    fn ran_out(self) -> Error {
        match self {
            Self::Asks { .. } => coded("unavailable", NO_ANSWER),
            Self::Brief(_) => {
                RAN_OUT.set(true);
                anyhow!("no answer from the daemon yet; it may still do this")
            }
        }
    }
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
/// `reconnects`, an error when the daemon moves to another build instead of waiting for that one,
/// and when it doesn't answer within 2 s: for the pane's drawing thread.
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
    let patience = if reconnects {
        Patience::Asks {
            quiet: Duration::from_secs(10),
            limit: Duration::from_secs(30),
        }
    } else {
        Patience::Brief(Duration::from_secs(2))
    };
    if !reconnects && RAN_OUT.get() {
        return Err(patience.ran_out());
    }
    let mut asked_at = Instant::now();
    let stream = match connect(&daemon::socket_path(), patience, asked_at) {
        Ok(stream) => stream,
        Err(err) if !start || !err.is::<io::Error>() => return Err(err),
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
            asked_at = Instant::now();
            connect(&daemon::socket_path(), patience, asked_at)?
        }
    };
    let mut lines = BufReader::new(stream);
    if let Err(err) = ask_within(lines.get_ref(), method, &params, gives_up, patience, asked_at) {
        let answers =
            err.is::<io::Error>() && lines.fill_buf().is_ok_and(|unread| unread.ends_with(b"\n"));
        if !answers {
            return Err(err);
        }
    }
    let mut waited = asked_at.elapsed();
    let sent = method.to_owned();
    let check = !matches!(method, "daemon.stop" | "daemon.update");
    let mut resent = false;
    let mut answered = move || loop {
        let sock = daemon::socket_path();
        let line = match next_line(&mut lines, &sock, patience, mem::take(&mut waited)) {
            Ok(None) => return Ok(None),
            Err(err) if resent && err.is::<io::Error>() => bail!("daemon closed the connection"),
            Ok(Some(read)) if !read.ends_with(b"\n") => bail!(
                "the daemon's answer was cut off, as when nothing reads it for 5 s during an \
                update; run it again"
            ),
            Ok(Some(read)) => read,
            Err(err) => return Err(err),
        };
        let msg: Value = serde_json::from_slice(&line)?;
        if reconnects && let Some(resend) = msg.get("resend").and_then(Value::as_object) {
            let since = Instant::now();
            let next = reconnect(&daemon::socket_path(), Duration::from_secs(30))?;
            change(&sent, &mut params, resend, since.elapsed());
            let back = Instant::now();
            ask_within(&next, &sent, &params, gives_up, patience, back).map_err(|err| {
                if err.is::<io::Error>() {
                    anyhow!("daemon closed the connection")
                } else {
                    err
                }
            })?;
            waited = back.elapsed();
            resent = true;
            lines = BufReader::new(next);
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

fn change(method: &str, params: &mut Value, resend: &Map<String, Value>, moved: Duration) {
    for (key, value) in resend {
        *params.at_mut(key) = value.clone();
    }
    let waits = method == "wait" || (method == "lease.acquire" && *params.at("wait") == true);
    if let Some(ms) = params.at("timeout_ms").as_u64().filter(|_| waits) {
        let gone = u64::try_from(moved.as_millis()).unwrap_or(u64::MAX);
        *params.at_mut("timeout_ms") = ms.saturating_sub(gone).into();
    }
}

fn connect(sock: &Path, patience: Patience, since: Instant) -> Result<UnixStream> {
    let (Patience::Asks { limit, .. } | Patience::Brief(limit)) = patience;
    loop {
        // macOS 27.0 refuses a connection to a daemon that hangs once 128 others wait for it.
        let refused = match connect_within(sock, limit.saturating_sub(since.elapsed())) {
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => err,
            Err(err) if timed_out(&err) => return Err(patience.ran_out()),
            connected => return Ok(connected?),
        };
        let held = File::open(sock.with_file_name("daemon.lock"))
            .is_ok_and(|lock| lock.try_lock().is_err());
        if !held {
            return Err(refused.into());
        }
        if since.elapsed() >= limit {
            return Err(patience.ran_out());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn connect_within(sock: &Path, limit: Duration) -> io::Result<UnixStream> {
    let (tx, rx) = mpsc::channel();
    let path = sock.to_owned();
    // Linux waits here for a place in a full queue, and std's `connect` takes no limit.
    drop(thread::spawn(move || tx.send(UnixStream::connect(path))));
    rx.recv_timeout(limit).unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

fn timed_out(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

fn next_line(
    reader: &mut BufReader<UnixStream>,
    sock: &Path,
    patience: Patience,
    mut spent: Duration,
) -> Result<Option<Vec<u8>>> {
    let mut line = vec![];
    let mut asking: Option<(Instant, Option<mpsc::Receiver<bool>>)> = None;
    loop {
        let wait = match patience {
            Patience::Asks { .. } if asking.is_some() => Duration::from_millis(100),
            Patience::Asks { quiet: most, .. } | Patience::Brief(most) => {
                most.saturating_sub(spent).max(Duration::from_millis(100))
            }
        };
        // macOS 27.0 refuses this once the daemon has gone; reading then doesn't wait anyway.
        drop(reader.get_ref().set_read_timeout(Some(wait)));
        let had = line.len();
        match reader.read_until(b'\n', &mut line) {
            Ok(_) => return Ok((!line.is_empty()).then_some(line)),
            Err(err) if !timed_out(&err) => return Err(err.into()),
            Err(_) => {}
        }
        let Patience::Asks { quiet, limit } = patience else {
            return Err(patience.ran_out());
        };
        if line.len() > had {
            spent = Duration::ZERO;
            asking = None;
            continue;
        }
        let (since, second) = asking.get_or_insert_with(|| (Instant::now(), None));
        let answer = second.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel();
            let path = sock.to_owned();
            drop(thread::spawn(move || {
                let read = UnixStream::connect(path).and_then(|mut stream| {
                    stream.set_read_timeout(Some(limit))?;
                    ask(&stream, "status", &json!({}), None)?;
                    stream.read(&mut [0_u8])
                });
                tx.send(read.is_ok_and(|count| count > 0))
            }));
            rx
        });
        match answer.try_recv() {
            Ok(true) => {
                spent = Duration::ZERO;
                asking = None;
                continue;
            }
            Err(TryRecvError::Empty) => {}
            Ok(false) | Err(TryRecvError::Disconnected) => *second = None,
        }
        if since.elapsed() >= limit.saturating_sub(quiet.max(spent)) {
            return Err(patience.ran_out());
        }
    }
}

fn ask_within(
    stream: &UnixStream,
    method: &str,
    params: &Value,
    gives_up: Option<Instant>,
    patience: Patience,
    since: Instant,
) -> Result<()> {
    let (Patience::Asks { limit, .. } | Patience::Brief(limit)) = patience;
    let left = limit.saturating_sub(since.elapsed()).max(Duration::from_millis(1));
    // macOS 27.0 refuses this once the daemon has gone, which sending then reports.
    drop(stream.set_write_timeout(Some(left)));
    ask(stream, method, params, gives_up).map_err(|err| {
        if timed_out(&err) {
            patience.ran_out()
        } else {
            err.into()
        }
    })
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
    let request = format!("{}\n", json!({"id": 1_i32, "method": method, "params": params}));
    let limit = stream.write_timeout().ok().flatten();
    let since = Instant::now();
    let mut rest = request.as_bytes();
    // A write that times out halfway reports what it wrote, and the next one waits anew.
    while !rest.is_empty() {
        match stream.write(rest) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => rest = rest.get(count..).unwrap_or_default(),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
        if !rest.is_empty() && limit.is_some_and(|most| since.elapsed() >= most) {
            return Err(io::ErrorKind::TimedOut.into());
        }
    }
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
        let left_to_connect = limit.saturating_sub(since.elapsed());
        let serving = connect_within(sock, left_to_connect).and_then(|stream| {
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
    use std::path::PathBuf;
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
    fn a_move_takes_its_time_off_a_limit_on_waiting_only() {
        for (method, asked, resend, left) in [
            ("wait", json!({"timeout_ms": 9000_u64}), json!({}), 7000_u64),
            ("wait", json!({"timeout_ms": 9000_u64}), json!({"timeout_ms": 5000_u64}), 3000),
            ("lease.acquire", json!({"wait": true, "timeout_ms": 9000_u64}), json!({}), 7000),
            ("lease.acquire", json!({"wait": false, "timeout_ms": 9000_u64}), json!({}), 9000),
            ("exec", json!({"timeout_ms": 9000_u64}), json!({}), 9000),
        ] {
            let mut params = asked.clone();
            change(method, &mut params, resend.as_object().unwrap(), Duration::from_secs(2));
            assert_eq!(params["timeout_ms"], left, "{method} {asked} {resend}");
        }
    }

    fn asks(quiet: u64, limit: u64) -> Patience {
        Patience::Asks {
            quiet: Duration::from_millis(quiet),
            limit: Duration::from_millis(limit),
        }
    }

    fn scratch_sock(name: &str) -> PathBuf {
        env::temp_dir().join(format!("collie-{name}-{}.sock", process::id()))
    }

    #[test]
    fn a_daemon_that_accepts_and_never_answers_is_given_up_on() {
        let sock = scratch_sock("silent");
        let listener = UnixListener::bind(&sock).unwrap();
        let ended = [asks(100, 500), Patience::Brief(Duration::from_millis(200))].map(|patience| {
            let stream = UnixStream::connect(&sock).unwrap();
            ask_within(&stream, "wait", &json!({}), None, patience, Instant::now()).unwrap();
            next_line(&mut BufReader::new(stream), &sock, patience, Duration::ZERO).unwrap_err()
        });
        drop(listener);
        drop(fs::remove_file(&sock));
        let coded = ended[0].downcast_ref::<Coded>().unwrap();
        assert_eq!((coded.0.as_str(), coded.1.as_str()), ("unavailable", NO_ANSWER));
        assert!(!ended[1].is::<Coded>(), "the pane asks again after it");
        let brief = "no answer from the daemon yet; it may still do this";
        assert_eq!(ended[1].to_string(), brief);
    }

    #[test]
    fn a_request_waits_as_long_as_the_daemon_answers_another() {
        let sock = scratch_sock("alive");
        let listener = UnixListener::bind(&sock).unwrap();
        let stream = UnixStream::connect(&sock).unwrap();
        let (mut first, _) = listener.accept().unwrap();
        drop(thread::spawn(move || {
            for asking in listener.incoming().map_while(io::Result::ok) {
                let mut line = String::new();
                _ = BufReader::new(&asking).read_line(&mut line).unwrap();
                assert!(line.contains("\"status\""), "only a sign of life is asked for: {line}");
                writeln!(&asking, "{{}}").unwrap();
            }
        }));
        drop(thread::spawn(move || {
            thread::sleep(Duration::from_secs(6));
            writeln!(first, "the answer").unwrap();
        }));
        let answer = next_line(&mut BufReader::new(stream), &sock, asks(100, 2000), Duration::ZERO);
        drop(fs::remove_file(&sock));
        assert_eq!(answer.unwrap().unwrap(), b"the answer\n");
    }

    #[test]
    fn an_answer_counts_while_a_second_connection_is_refused_or_has_no_socket() {
        let sock = scratch_sock("refused");
        for case in ["refused", "no socket"] {
            if case == "refused" {
                drop(UnixListener::bind(&sock).unwrap());
            } else {
                fs::remove_file(&sock).unwrap();
            }
            let (stream, mut daemon) = UnixStream::pair().unwrap();
            drop(thread::spawn(move || {
                thread::sleep(Duration::from_secs(1));
                writeln!(daemon, "the answer").unwrap();
            }));
            let mut reader = BufReader::new(stream);
            let answer = next_line(&mut reader, &sock, asks(100, 20_000), Duration::ZERO);
            assert_eq!(answer.unwrap().unwrap(), b"the answer\n", "{case}");
        }
    }

    #[test]
    fn a_request_that_the_daemon_never_reads_is_given_up_on() {
        let params = json!({"env": "x".repeat(4_000_000)});
        for patience in [asks(100, 4000), Patience::Brief(Duration::from_millis(200))] {
            let (stream, _daemon) = UnixStream::pair().unwrap();
            let since = Instant::now();
            let err = ask_within(&stream, "run", &params, None, patience, since).unwrap_err();
            assert!(since.elapsed() < Duration::from_secs(7), "sending has one limit in all");
            assert_eq!(err.to_string(), patience.ran_out().to_string());
            assert_eq!(err.is::<Coded>(), matches!(patience, Patience::Asks { .. }), "{err}");
        }
    }

    #[test]
    fn the_wait_for_a_connection_counts_towards_the_limit() {
        let sock = scratch_sock("spent");
        let (stream, _daemon) = UnixStream::pair().unwrap();
        let since = Instant::now();
        let mut reader = BufReader::new(stream);
        let spent = Duration::from_millis(59_900);
        let err = next_line(&mut reader, &sock, asks(20_000, 60_000), spent).unwrap_err();
        assert_eq!(err.to_string(), NO_ANSWER);
        assert!(since.elapsed() < Duration::from_secs(15), "{:?}", since.elapsed());
    }

    #[test]
    fn a_line_that_comes_in_two_halves_is_read_whole() {
        let (stream, mut daemon) = UnixStream::pair().unwrap();
        drop(thread::spawn(move || {
            write!(daemon, "one ").unwrap();
            thread::sleep(Duration::from_secs(1));
            writeln!(daemon, "line").unwrap();
        }));
        let sock = scratch_sock("halves");
        let mut reader = BufReader::new(stream);
        let line = next_line(&mut reader, &sock, asks(100, 20_000), Duration::ZERO);
        assert_eq!(line.unwrap().unwrap(), b"one line\n");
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
