use super::feed::{MESSAGE, PROTOCOL, Reader, ascii};
use super::methods::{aside, call, frame};
use super::update::working;
use super::{At as _, Daemon, Shared, coded};
use crate::builds;
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::fs;
use std::fs::File;
use std::io;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::io::{AsyncWrite, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time;
use tokio::time::MissedTickBehavior;

/// How long a new connection has to say hello, and a reader to take a message.
const PATIENCE: Duration = Duration::from_secs(10);
/// Silence at most this long: Herdr's reads give up after 30 s.
const HEARTBEAT: Duration = Duration::from_secs(20);
/// Connections open at once, and requests one connection may have running.
const MOST: usize = 32;

/// Where the port and its token are while the daemon listens; only the user can read it.
pub(super) fn address_path(daemon: &Daemon) -> PathBuf {
    daemon.dir.join("desktop.json")
}

/// Listens for the Herdr desktop app while `[desktop] enabled` is on in the machine-wide config,
/// read again every 5 s: on a free port of this machine, with a new token, both saved for the app.
/// A config that doesn't parse, such as one being edited, changes nothing.
pub(super) async fn watch_desktop(daemon: Shared) -> ! {
    let config = builds::config_path();
    let mut tick = time::interval(Duration::from_millis(builds::EVERY_MS));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let path = address_path(&daemon);
    drop(fs::remove_file(&path));
    let mut told = false;
    loop {
        _ = tick.tick().await;
        if builds::desktop(&config) != Some(true) {
            continue;
        }
        let opening = async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let mut bytes = [0_u8; 32];
            File::open("/dev/urandom")?.read_exact(&mut bytes)?;
            let secret = bytes.iter().fold(String::new(), |mut text, byte| {
                _ = write!(text, "{byte:02x}");
                text
            });
            let address = json!({
                "protocol": PROTOCOL,
                "port": listener.local_addr()?.port(),
                "token": secret
            });
            let new = path.with_extension("json.new");
            // Its mode counts only when the file is created.
            drop(fs::remove_file(&new));
            let mut file = File::options().write(true).create_new(true).mode(0o600).open(&new)?;
            file.write_all(address.to_string().as_bytes())?;
            fs::rename(new, &path)?;
            anyhow::Ok((listener, secret))
        };
        let (listener, secret) = match opening.await {
            Ok(listening) => listening,
            Err(err) => {
                if !told {
                    elog!("collie: can't listen for the desktop app: {err:#}");
                }
                told = true;
                continue;
            }
        };
        told = false;
        let mut open = JoinSet::new();
        loop {
            tokio::select! {
                Ok((stream, _)) = listener.accept(), if open.len() < MOST => {
                    let (owned, expected) = (Arc::clone(&daemon), secret.clone());
                    drop(open.spawn(async move {
                        drop(connection(owned, stream, &expected).await);
                    }));
                }
                Some(_) = open.join_next() => {}
                _ = tick.tick() => {
                    if builds::desktop(&config) == Some(false) {
                        break;
                    }
                }
            }
        }
        // Dropping `open` closes every connection.
        drop(fs::remove_file(&path));
    }
}

/// The next line of `reader`: its JSON object, or what is wrong with it. None at the end.
async fn line(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Option<Result<Value>>> {
    let limit = u64::try_from(MESSAGE).unwrap_or(u64::MAX);
    let mut bytes = vec![];
    _ = (&mut *reader).take(limit).read_until(b'\n', &mut bytes).await?;
    if bytes.last() == Some(&b'\n') {
        let value = serde_json::from_slice(&bytes).ok().filter(Value::is_object);
        return Ok(Some(value.ok_or_else(|| coded("bad_request", "a line isn't a JSON object"))));
    }
    // Too long: its rest is dropped a piece at a time, up to where the next line starts.
    while bytes.last() != Some(&b'\n') {
        bytes.clear();
        if (&mut *reader).take(limit).read_until(b'\n', &mut bytes).await? == 0 {
            return Ok(None);
        }
    }
    Ok(Some(Err(coded("bad_request", "a line is longer than 256 KB"))))
}

/// Sends `message`; an answer longer than a message may be goes as `{"id", "part", "more"}`, whose
/// parts joined are its JSON.
async fn write(out: &mut (impl AsyncWrite + Unpin), message: Value) -> Result<()> {
    let wire = aside(move || {
        let text = ascii(&message);
        let mut wire = String::new();
        if text.len() < MESSAGE {
            wire = text;
            wire.push('\n');
        } else {
            // A quote or backslash takes two bytes once more inside a string.
            let parts: Vec<&[u8]> =
                text.as_bytes().chunks(MESSAGE.div_euclid(2).saturating_sub(1024)).collect();
            for (index, part) in parts.iter().enumerate() {
                let more = index.saturating_add(1) < parts.len();
                let row = json!({
                    "id": message.at("id"),
                    "part": String::from_utf8_lossy(part),
                    "more": more
                });
                _ = writeln!(wire, "{row}");
            }
        }
        wire
    });
    time::timeout(PATIENCE, async {
        out.write_all(wire.as_bytes()).await?;
        out.flush().await
    })
    .await??;
    Ok(())
}

/// Serves one window: its hello, then every change as it happens, and answers to its requests in
/// the order they are ready.
async fn connection(daemon: Shared, stream: TcpStream, expected: &str) -> Result<()> {
    stream.set_nodelay(true)?;
    let (read_half, mut out) = stream.into_split();
    let mut input = BufReader::new(read_half);
    let opened = async {
        let hello = time::timeout(PATIENCE, line(&mut input)).await??.context("no hello")??;
        if hello.at("protocol") != PROTOCOL {
            let theirs = hello.at("protocol");
            bail!(coded("protocol", format!("collie speaks protocol {PROTOCOL}, not {theirs}")));
        }
        let given = hello.at("token").as_str().unwrap_or_default();
        // Compares every byte, so the time it takes doesn't tell how much of a guess is right.
        let differing = given
            .bytes()
            .zip(expected.bytes())
            .fold(0_u8, |diff, (one, two)| diff | (one ^ two));
        ensure!(
            given.len() == expected.len() && differing == 0,
            coded("bad_token", "wrong token: read desktop.json in collie's state dir again")
        );
        Reader::open(&daemon, &hello)
    }
    .await;
    let mut reader = match opened {
        Ok(reader) => reader,
        Err(err) => {
            let mut refusal = frame(&daemon, &Value::Null, Err(err));
            *refusal.at_mut("protocol") = PROTOCOL.into();
            return write(&mut out, refusal).await;
        }
    };
    let (answered, mut answers) = mpsc::channel(MOST);
    let (asked, mut requests) = mpsc::channel(1);
    // Lines are read by a future of their own: a read dropped halfway would lose its start.
    let read = async move {
        while let Some(asking) = line(&mut input).await? {
            asked.send(asking).await?;
        }
        anyhow::Ok(())
    };
    let serve = async {
        let mut running = 0_usize;
        let mut silence = time::interval(HEARTBEAT);
        silence.reset();
        loop {
            let message = tokio::select! {
                message = reader.next(&daemon) => message,
                Some(asking) = requests.recv(), if running < MOST => match asking {
                    Err(err) => frame(&daemon, &Value::Null, Err(err)),
                    Ok(request) if request.at("method") == "follow" => {
                        let done = reader.follow(&daemon, request.at("params").at("logs"));
                        frame(&daemon, request.at("id"), done.map(|()| json!({})))
                    }
                    Ok(request) => {
                        running = running.saturating_add(1);
                        let (owned, reply) = (Arc::clone(&daemon), answered.clone());
                        // Outlives the connection: a stop or a run cut halfway would leave its
                        // dibs and processes behind.
                        drop(tokio::spawn(async move {
                            let method = request.at("method").as_str().unwrap_or_default();
                            let params = request.at("params");
                            let (result, _working) = match method {
                                "daemon.stop" | "daemon.update" => {
                                    let why = format!("{method} works on collie's socket only");
                                    (Err(coded("bad_request", why)), None)
                                }
                                _ => {
                                    let work = Box::pin(call(&owned, method, params));
                                    working(&owned, method, params, reply.closed(), work).await
                                }
                            };
                            drop(reply.send(frame(&owned, request.at("id"), result)).await);
                        }));
                        continue;
                    }
                },
                Some(reply) = answers.recv() => {
                    running = running.saturating_sub(1);
                    reply
                }
                _ = silence.tick() => reader.heartbeat(&daemon),
            };
            write(&mut out, message).await?;
            silence.reset();
        }
    };
    tokio::select! {
        done = read => done,
        failed = serve => failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use std::os::fd::AsFd as _;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{sink, split};
    use tokio::runtime::Builder;
    use tokio::sync::{Notify, broadcast};
    use tokio::task;
    use tokio::time::Instant;

    fn quiet() -> Shared {
        Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::new(),
        })
    }

    /// How long a window of `daemon` hears nothing after its first message, when it sends a slow
    /// request after each of the `pauses`.
    async fn silence(daemon: &Shared, pauses: &[Duration]) -> Duration {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (far, _) = listener.accept().await.unwrap();
        let owned = Arc::clone(daemon);
        drop(tokio::spawn(async move { drop(connection(owned, far, "secret").await) }));
        let (read_half, mut out) = split(near);
        let mut input = BufReader::new(read_half).lines();
        let greeting = json!({"protocol": PROTOCOL, "token": "secret"});
        write(&mut out, greeting).await.unwrap();
        let hello: Value =
            serde_json::from_str(&input.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(hello["reset"], true, "{hello}");
        let started = Instant::now();
        for pause in pauses {
            time::sleep(*pause).await;
            let params = json!({"since": hello["cursor"], "timeout_ms": 600_000_i32});
            let slow = json!({"id": 1_i32, "method": "events", "params": params});
            write(&mut out, slow).await.unwrap();
        }
        let next: Value = serde_json::from_str(&input.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(next["cursor"], hello["cursor"], "nothing changed: {next}");
        assert!(next["id"].is_null(), "the requests still wait: {next}");
        started.elapsed()
    }

    #[test]
    fn others_are_served_while_a_big_message_is_put_together() {
        let rt = Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let (writing, seen) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (now, saw) = (Arc::clone(&writing), Arc::clone(&seen));
        drop(rt.spawn(async move {
            loop {
                if now.load(Ordering::SeqCst) {
                    saw.store(true, Ordering::SeqCst);
                }
                task::yield_now().await;
            }
        }));
        let served = Arc::clone(&seen);
        let sending = rt.spawn(async move {
            let started = Instant::now();
            while !served.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(20) {
                let message = json!({"id": 1_i32, "result": vec![json!({"line": "x"}); 50_000]});
                writing.store(true, Ordering::SeqCst);
                write(&mut sink(), message).await.unwrap();
                writing.store(false, Ordering::SeqCst);
                task::yield_now().await;
            }
        });
        rt.block_on(sending).unwrap();
        rt.shutdown_background();
        assert!(seen.load(Ordering::SeqCst), "the other task of the one worker never ran");
    }

    #[tokio::test]
    async fn a_quiet_connection_hears_something_in_time_whatever_it_asks_meanwhile() {
        let daemon = quiet();
        let pauses = [Duration::from_secs(7); 2];
        let (quiet, asking) = tokio::join!(silence(&daemon, &[]), silence(&daemon, &pauses));
        // Herdr's reads give up after 30 s.
        for (waited, about) in [(quiet, "a quiet window"), (asking, "one that asks")] {
            assert!((19..30).contains(&waited.as_secs()), "{about} waited {waited:?}");
        }
    }

    #[tokio::test]
    async fn a_closed_connection_ends_for_the_app_though_a_process_still_has_a_copy() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut near = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (far, _) = listener.accept().await.unwrap();
        let copy = far.as_fd().try_clone_to_owned().unwrap();
        let daemon = quiet();
        let served = tokio::spawn(async move { drop(connection(daemon, far, "secret").await) });
        let greeting = json!({"protocol": PROTOCOL, "token": "secret"});
        write(&mut near, greeting).await.unwrap();
        let mut input = BufReader::new(near).lines();
        assert!(input.next_line().await.unwrap().is_some(), "the hello is answered");
        served.abort();
        let end = time::timeout(Duration::from_secs(20), input.next_line()).await;
        assert!(end.expect("the connection ends").unwrap().is_none(), "nothing more is sent");
        drop(copy);
    }
}
