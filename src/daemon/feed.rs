use super::methods::aside;
use super::{At as _, Daemon, coded, now_ms};
use crate::logs;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time;
use tokio::time::Instant;

/// The version of the messages here and of the local port's hello, raised with every change an
/// older reader would misread.
pub(crate) const PROTOCOL: u64 = 1;
/// The most bytes one message takes on the wire.
pub(super) const MESSAGE: usize = 256 * 1024;
/// How many removals are remembered; a reader further behind gets the state whole again.
const REMOVALS: usize = 1000;
/// How many of a log's last records a reader new to it gets, unless it asks for another number.
const TAIL: usize = 200;
const GROUP_MS: u64 = 500;
const TIMEOUT_MS: u64 = 20_000;

/// What the snapshot holds that goes out by itself when it changes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Item {
    Process(String),
    /// `leases`, `queue` or `builds`, each whole.
    Part(&'static str),
}

struct Change {
    item: Item,
    /// None once a process is gone.
    value: Option<Value>,
    /// Bytes it takes in a message.
    size: usize,
}

/// The snapshot as numbered changes, only the newest of each item kept.
#[derive(Default)]
struct Changes {
    /// The `Feed::state` count at the last look.
    looked: Option<u64>,
    last: u64,
    by_number: BTreeMap<u64, Change>,
    number_of: BTreeMap<Item, u64>,
    /// The newest removal forgotten.
    forgotten: u64,
}

impl Changes {
    fn put(&mut self, item: Item, value: Option<Value>) {
        if let Some(number) = self.number_of.get(&item) {
            if self.by_number.get(number).is_some_and(|change| change.value == value) {
                return;
            }
            drop(self.by_number.remove(number));
        }
        self.last = self.last.saturating_add(1);
        let size = match (&item, &value) {
            (_, Some(some)) => wire_size(some),
            (Item::Process(id), None) => wire_size(&json!(id)),
            (Item::Part(_), None) => 0,
        };
        _ = self.number_of.insert(item.clone(), self.last);
        drop(self.by_number.insert(self.last, Change { item, value, size }));
    }

    /// Numbers what differs in `snapshot` from the last one.
    fn take(&mut self, mut snapshot: Value) {
        let mut here = BTreeSet::new();
        if let Value::Array(rows) = snapshot.at_mut("processes").take() {
            for row in rows {
                let item = Item::Process(row.at("id").as_str().unwrap_or_default().to_owned());
                _ = here.insert(item.clone());
                self.put(item, Some(row));
            }
        }
        for part in ["leases", "queue", "builds"] {
            self.put(Item::Part(part), Some(snapshot.at_mut(part).take()));
        }
        let gone: Vec<Item> = self
            .number_of
            .keys()
            .filter(|item| matches!(item, Item::Process(_)) && !here.contains(item))
            .cloned()
            .collect();
        for item in gone {
            self.put(item, None);
        }
        let removals: Vec<u64> = self
            .by_number
            .iter()
            .filter(|(_, change)| change.value.is_none())
            .map(|(number, _)| *number)
            .collect();
        for number in removals.iter().take(removals.len().saturating_sub(REMOVALS)) {
            if let Some(change) = self.by_number.remove(number) {
                _ = self.number_of.remove(&change.item);
            }
            self.forgotten = *number;
        }
    }
}

/// What `events` and the local port send from: which changes there were, and the wake-ups for new
/// ones.
#[derive(Default)]
pub(super) struct Feed {
    /// Tells this daemon's cursors from an earlier one's: its start, Unix ms.
    epoch: u64,
    changes: Mutex<Changes>,
    /// Counts `Daemon::changed` calls.
    state: watch::Sender<u64>,
    /// Counts records logged, of any process.
    log: watch::Sender<u64>,
}

impl Feed {
    pub(super) fn new() -> Self {
        Self { epoch: now_ms(), ..Self::default() }
    }

    pub(super) fn state_changed(&self) {
        self.state.send_modify(|count| *count = count.wrapping_add(1));
    }

    pub(super) fn logged(&self) {
        self.log.send_modify(|count| *count = count.wrapping_add(1));
    }
}

/// How much of the numbered changes a reader has.
#[derive(Clone, Copy)]
struct Seen {
    /// It was complete at this one, or was reset then: removals up to it don't concern it.
    base: u64,
    /// The last one sent to it; past `base` only between the pages of a long update.
    last: u64,
}

/// A log being followed, read up to `offset`.
struct Tail {
    id: String,
    offset: u64,
}

/// One reader's place in the feed.
pub(super) struct Reader {
    /// None when it needs the state whole again; `logs` keep their places.
    seen: Option<Seen>,
    /// In the order they are read: the next message starts with the first.
    logs: Vec<Tail>,
    tail: usize,
    group: Duration,
    /// The followed logs may hold more than was read.
    unread: bool,
    /// Records alone don't make a message before.
    due: Instant,
    state: watch::Receiver<u64>,
    log: watch::Receiver<u64>,
}

/// `<daemon start>.<base>.<last>`, then `/<process id>@<offset>` for each log: an id never holds a
/// `/` (`logs::parse_cursor`).
type Cursor = (u64, Seen, Vec<Tail>);

fn parse_cursor(text: &str) -> Result<Cursor> {
    let mut parts = text.split('/');
    let mut numbers = parts.next().unwrap_or_default().split('.').map(str::parse::<u64>);
    let (Some(Ok(epoch)), Some(Ok(base)), Some(Ok(last)), None) =
        (numbers.next(), numbers.next(), numbers.next(), numbers.next())
    else {
        return Err(coded(
            "bad_request",
            format!("malformed cursor {text:?}: pass one that a message of `events` carried"),
        ));
    };
    let tails = parts
        .map(|part| logs::parse_cursor(part).map(|(id, offset)| Tail { id, offset }))
        .collect::<Result<_>>()?;
    Ok((epoch, Seen { base, last }, tails))
}

impl Reader {
    /// A reader as `params` describe it: `since`, a cursor to go on from; `logs`, ids of the
    /// processes whose logs it follows; `tail`; `log_group_ms`.
    pub(super) fn open(daemon: &Daemon, params: &Value) -> Result<Self> {
        let cursor = params.at("since").as_str().map(parse_cursor).transpose()?;
        let (seen, tails) = cursor.map_or((None, vec![]), |(epoch, seen, tails)| {
            ((epoch == daemon.feed.epoch).then_some(seen), tails)
        });
        let now = Instant::now();
        let group = Duration::from_millis(params.at("log_group_ms").as_u64().unwrap_or(GROUP_MS));
        let mut reader = Self {
            seen,
            logs: tails,
            tail: params
                .at("tail")
                .as_u64()
                .map_or(TAIL, |n| usize::try_from(n).unwrap_or(usize::MAX)),
            group,
            unread: true,
            // A cursor's reader has just had a message: `collie events` in a loop is grouped too.
            due: now.checked_add(group).unwrap_or(now),
            state: daemon.feed.state.subscribe(),
            log: daemon.feed.log.subscribe(),
        };
        reader.follow(daemon, params.at("logs"))?;
        Ok(reader)
    }

    /// Follows the logs of the processes `ids` and no others. A log it has a place in goes on from
    /// there, however far behind; a new one starts at its last `tail` records.
    pub(super) fn follow(&mut self, daemon: &Daemon, ids: &Value) -> Result<()> {
        let mut added: Vec<Tail> = vec![];
        let wanted: Vec<&str> =
            ids.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        for id in &wanted {
            ensure!(logs::names_log(id), coded("bad_request", format!("bad process id {id:?}")));
            if self.logs.iter().chain(&added).all(|tail| tail.id != *id) {
                let offset = aside(|| logs::last(&daemon.log_path(id), self.tail))?;
                added.push(Tail { id: (*id).to_owned(), offset });
            }
        }
        self.logs.retain(|tail| wanted.contains(&tail.id.as_str()));
        let page = u64::try_from(MESSAGE).unwrap_or(u64::MAX);
        let behind = self.logs.iter().any(|tail| {
            fs::metadata(daemon.log_path(&tail.id))
                .is_ok_and(|meta| meta.len().saturating_sub(tail.offset) > page)
        });
        // Nothing to wait for: a message's worth of records is there already.
        if behind || !added.is_empty() {
            self.due = Instant::now();
        }
        self.logs.append(&mut added);
        self.unread = true;
        Ok(())
    }

    fn cursor(&self, daemon: &Daemon) -> String {
        let seen = self.seen.unwrap_or(Seen { base: 0, last: 0 });
        let mut text = format!("{}.{}.{}", daemon.feed.epoch, seen.base, seen.last);
        for tail in &self.logs {
            text.push('/');
            text.push_str(&logs::cursor(&tail.id, tail.offset));
        }
        text
    }

    /// The message without news: where this reader is.
    pub(super) fn heartbeat(&self, daemon: &Daemon) -> Value {
        json!({
            "protocol": PROTOCOL,
            "cursor": self.cursor(daemon),
            "reset": false,
            "more": false
        })
    }

    /// Adds the changes this reader lacks to `message`, up to `left` bytes; whether more remain.
    fn add_state(&mut self, daemon: &Daemon, message: &mut Value, left: &mut usize) -> bool {
        // Held while the snapshot is taken, so an older one can't be put over a newer; `state`'s
        // count is read before it for the same reason.
        let mut changes = daemon.feed.changes.lock().unwrap_or_else(PoisonError::into_inner);
        let count = *daemon.feed.state.borrow();
        if changes.looked != Some(count) {
            changes.take(daemon.snapshot());
            changes.looked = Some(count);
        }
        let known = self
            .seen
            .filter(|seen| (changes.forgotten..=changes.last).contains(&seen.base))
            .filter(|seen| seen.last <= changes.last);
        *message.at_mut("reset") = known.is_none().into();
        let mut seen = known.unwrap_or(Seen { base: changes.last, last: 0 });
        let (mut processes, mut gone) = (vec![], vec![]);
        let mut more = false;
        let mut empty = true;
        for (number, change) in changes.by_number.range(seen.last.saturating_add(1)..) {
            if change.value.is_none() && *number <= seen.base {
                continue;
            }
            if change.size > *left && !empty {
                more = true;
                break;
            }
            empty = false;
            *left = left.saturating_sub(change.size);
            seen.last = *number;
            match (&change.item, &change.value) {
                (Item::Process(_), Some(row)) => processes.push(row.clone()),
                (Item::Process(id), None) => gone.push(id.clone()),
                (Item::Part(part), value) => *message.at_mut(part) = json!(value),
            }
        }
        if !more {
            seen = Seen { base: changes.last, last: changes.last };
        }
        drop(changes);
        self.seen = Some(seen);
        if !processes.is_empty() {
            *message.at_mut("processes") = processes.into();
        }
        if !gone.is_empty() {
            *message.at_mut("gone") = json!(gone);
        }
        more
    }

    /// The followed logs' new records, up to `left` bytes; whether more remain. A record that takes
    /// more than that by itself is cut when the message is `empty`, else left for the next one.
    fn records(&mut self, daemon: &Daemon, mut left: usize, empty: bool) -> (Vec<Value>, bool) {
        let (mut records, mut more) = (vec![], false);
        let count = self.logs.len();
        for (index, tail) in self.logs.iter_mut().enumerate() {
            // An even share of what is left, so a busy log can't keep the others out.
            let others = count.saturating_sub(index);
            let mut share = left.checked_div(others).unwrap_or(left);
            let page = match logs::page(&daemon.log_path(&tail.id), tail.offset, MESSAGE) {
                Ok(page) => page,
                Err(err) => {
                    elog!("collie: can't read {}'s log: {err:#}", tail.id);
                    continue;
                }
            };
            more |= page.more;
            let mut whole = true;
            for (record, end) in page.records {
                let mut row = json!(record);
                *row.at_mut("process") = tail.id.clone().into();
                let mut size = wire_size(&row);
                if size > left && records.is_empty() && empty {
                    *row.at_mut("line") = cut(&record.line, left.saturating_sub(1024)).into();
                    *row.at_mut("cut") = true.into();
                    size = wire_size(&row);
                } else if size > left || (size > share && !records.is_empty()) {
                    whole = false;
                    break;
                }
                share = share.saturating_sub(size);
                left = left.saturating_sub(size);
                tail.offset = end;
                records.push(row);
            }
            if whole {
                tail.offset = page.end;
            } else {
                more = true;
            }
        }
        // The next message starts with another log: each gets to send a record larger than its
        // share.
        if count > 0 {
            self.logs.rotate_left(1);
        }
        (records, more)
    }

    /// What this reader lacks, as one message; None when it is up to date.
    fn collect(&mut self, daemon: &Daemon) -> Option<Value> {
        let mut message = json!({"protocol": PROTOCOL});
        // Each `\"` and `,` of the envelope is in 1 KB with room to spare; the cursor can take
        // more.
        let envelope = wire_size(&json!(self.cursor(daemon))).saturating_add(1024);
        let room = MESSAGE.saturating_sub(envelope);
        let mut left = room;
        let mut more = self.add_state(daemon, &mut message, &mut left);
        let mut news = message.at("reset") == true || left != room;
        // Records that wait for their group go along with a changed state: else one that changes
        // more often than that would keep them out of `collie events` for good.
        if !more && self.unread && (news || Instant::now() >= self.due) {
            let (records, unread) = self.records(daemon, left, !news);
            self.unread = unread;
            more = unread;
            let now = Instant::now();
            self.due = if unread {
                now
            } else {
                now.checked_add(self.group).unwrap_or(now)
            };
            if !records.is_empty() {
                *message.at_mut("records") = records.into();
                news = true;
            }
        }
        *message.at_mut("cursor") = self.cursor(daemon).into();
        *message.at_mut("more") = more.into();
        news.then_some(message)
    }

    /// The next message, waiting until there is one: a changed state at once, records with it or
    /// once per `group`. Dropped while it waits, it loses nothing.
    pub(super) async fn next(&mut self, daemon: &Daemon) -> Value {
        loop {
            if let Some(message) = self.collect(daemon) {
                return message;
            }
            let due = self.due;
            tokio::select! {
                Ok(()) = self.state.changed() => {}
                Ok(()) = self.log.changed(), if !self.unread && !self.logs.is_empty() => {
                    self.unread = true;
                }
                () = time::sleep_until(due), if self.unread && !self.logs.is_empty() => {}
            }
        }
    }
}

/// The method `events`: what changed since `params`' cursor, waiting up to `timeout_ms` for
/// something to.
pub(super) async fn events(daemon: &Daemon, params: &Value) -> Result<Value> {
    let mut reader = Reader::open(daemon, params)?;
    let limit = Duration::from_millis(params.at("timeout_ms").as_u64().unwrap_or(TIMEOUT_MS));
    if let Ok(message) = time::timeout(limit, reader.next(daemon)).await {
        return Ok(message);
    }
    // Records still waiting for their group.
    reader.due = Instant::now();
    Ok(reader.collect(daemon).unwrap_or_else(|| reader.heartbeat(daemon)))
}

/// `value`'s JSON with everything outside ASCII as `\u` escapes, so that a message cut anywhere
/// between two reads still decodes.
pub(crate) fn ascii(value: &Value) -> String {
    let text = value.to_string();
    if text.is_ascii() {
        return text;
    }
    let mut out = String::with_capacity(text.len().saturating_mul(2));
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// Bytes `value` takes in a message, with the comma after it.
fn wire_size(value: &Value) -> usize {
    ascii(value).len().saturating_add(1)
}

/// The start of `line` that takes at most `max` bytes in a message.
fn cut(line: &str, max: usize) -> String {
    let mut size = 0_usize;
    line.chars()
        .take_while(|ch| {
            size = size.saturating_add(match ch {
                '"' | '\\' => 2,
                ' '..='~' => 1,
                _ => ch.len_utf16().saturating_mul(6),
            });
            size <= max
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Proc, Shared};
    use crate::eco::{Level, Source};
    use crate::logs::{LogFile, Record};
    use std::collections::HashSet;
    use std::fs::File;
    use std::process::Command;
    use std::sync::{Arc, mpsc};
    use tokio::runtime;
    use tokio::sync::{Notify, broadcast};

    fn daemon() -> Shared {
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

    fn proc(id: &str) -> Proc {
        my_app(id, vec![], &Lease::default(), true)
    }

    fn log(daemon: &Shared, id: &str, lines: impl Iterator<Item = String>) {
        let mut file = LogFile::open(&daemon.log_path(id)).unwrap();
        for line in lines {
            let record = Record {
                ts: 1,
                source: Source::Stdout,
                level: Level::Info,
                line,
            };
            _ = file.append(&record);
        }
        daemon.feed.logged();
    }

    /// `events` from `message`'s cursor on, following `logs`.
    async fn after(daemon: &Shared, message: &Value, logs: &[&str]) -> Value {
        let next = events(
            daemon,
            &json!({"since": message["cursor"], "logs": logs, "timeout_ms": 0_i32, "tail": 1_i32}),
        )
        .await
        .unwrap();
        assert!(ascii(&next).len() <= MESSAGE, "a message is at most 256 KB");
        next
    }

    fn ids(list: &Value) -> Vec<&str> {
        list.as_array()
            .into_iter()
            .flatten()
            .map(|row| row["id"].as_str().unwrap_or_else(|| row.as_str().unwrap()))
            .collect()
    }

    #[test]
    fn a_log_read_for_its_tail_keeps_nobody_else_waiting() {
        let daemon = daemon();
        // Opening a pipe to read it waits until someone opens it to write.
        let path = daemon.log_path("p");
        let made = Command::new("mkfifo").arg(&path).status();
        assert!(made.expect("this test needs mkfifo").success());
        let rt = runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
        let (done, other) = mpsc::channel();
        let (at, started) = mpsc::channel();
        let opening = rt.spawn(async move {
            at.send(()).unwrap();
            Reader::open(&daemon, &json!({"logs": ["p"], "tail": 1_000_000_i32})).is_ok()
        });
        started.recv_timeout(Duration::from_secs(20)).unwrap();
        drop(rt.spawn(async move { done.send(()) }));
        let served = other.recv_timeout(Duration::from_secs(20));
        drop(File::options().read(true).write(true).open(&path).unwrap());
        assert!(served.is_ok(), "another client waits for the log to be read");
        assert!(rt.block_on(opening).unwrap());
    }

    #[tokio::test]
    async fn a_reader_gets_everything_once_and_then_only_what_changed() {
        let daemon = daemon();
        daemon.lock().procs.extend([proc("a-1"), proc("b-2")]);
        daemon.changed();
        let first = after(&daemon, &Value::Null, &[]).await;
        assert_eq!((&first["reset"], &first["more"]), (&json!(true), &json!(false)));
        assert_eq!(ids(&first["processes"]), ["a-1", "b-2"]);
        assert!(first["builds"].is_object() && first["leases"].is_array(), "{first}");

        let quiet = after(&daemon, &first, &[]).await;
        assert_eq!(quiet["cursor"], first["cursor"], "nothing changed");
        assert!(quiet["processes"].is_null() && quiet["builds"].is_null(), "{quiet}");

        {
            let mut st = daemon.lock();
            st.procs.retain(|proc| proc.id != "a-1");
            st.procs[0].port = Some(3000);
        }
        daemon.changed();
        let second = after(&daemon, &quiet, &[]).await;
        assert_eq!(second["reset"], false);
        assert_eq!((ids(&second["processes"]), ids(&second["gone"])), (vec!["b-2"], vec!["a-1"]));
        assert!(second["builds"].is_null(), "the slots are the same: {second}");
    }

    #[tokio::test]
    async fn a_cursor_of_another_daemon_or_ahead_of_this_one_starts_over() {
        let daemon = daemon();
        daemon.lock().procs.push(proc("a-1"));
        let first = after(&daemon, &Value::Null, &[]).await;
        let epoch = daemon.feed.epoch;
        for cursor in [format!("{}.4.4", epoch - 1), format!("{epoch}.900.900")] {
            let again = after(&daemon, &json!({"cursor": cursor}), &[]).await;
            assert_eq!(again["reset"], true, "{cursor}");
            assert_eq!(again["processes"], first["processes"], "{cursor}");
        }
        for cursor in ["", "x", "1.2", "1.2.3.4", "1.2.3/../x@0", "1.2.3/a"] {
            let err = events(&daemon, &json!({"since": cursor})).await.unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "bad_request", "{cursor}");
        }
    }

    #[tokio::test]
    async fn a_cursor_of_another_daemon_resets_the_state_but_a_followed_log_goes_on() {
        let daemon = daemon();
        daemon.lock().procs.push(proc("a-1"));
        log(&daemon, "a-1", ["old".to_owned()].into_iter());
        let first = after(&daemon, &Value::Null, &["a-1"]).await;
        assert_eq!(lines(&first), ["old"]);
        let (_, place) = first["cursor"].as_str().unwrap().split_once('/').unwrap();
        let earlier = json!({"cursor": format!("{}.4.4/{place}", daemon.feed.epoch - 1)});

        let quiet = after(&daemon, &earlier, &["a-1"]).await;
        assert_eq!(quiet["reset"], true);
        assert_eq!(ids(&quiet["processes"]), ["a-1"], "the state comes again");
        assert!(quiet["records"].is_null(), "the old record doesn't: {quiet}");

        log(&daemon, "a-1", ["one".to_owned(), "two".to_owned()].into_iter());
        let late = after(&daemon, &earlier, &["a-1"]).await;
        assert_eq!(late["reset"], true);
        assert_eq!(lines(&late), ["one", "two"], "from its place, not its tail of 1");
    }

    #[tokio::test]
    async fn a_long_list_comes_in_pages_that_miss_no_later_change() {
        let daemon = daemon();
        let wide = |number: usize| {
            let mut row = proc(&format!("p-{number}"));
            row.holder = "\u{17e}".repeat(1000);
            row
        };
        daemon.lock().procs.extend((0..200).map(wide));
        daemon.changed();
        let mut message = after(&daemon, &Value::Null, &[]).await;
        assert_eq!(message["more"], true, "200 rows of 6 KB don't fit one message");
        daemon.lock().procs.retain(|proc| proc.id != "p-0" && proc.id != "p-199");
        daemon.changed();
        let mut have = HashSet::new();
        for page in 0_i32.. {
            have.extend(ids(&message["processes"]).into_iter().map(String::from));
            for id in ids(&message["gone"]) {
                _ = have.remove(id);
            }
            if message["more"] == false {
                break;
            }
            assert!(page < 20_i32, "the pages end");
            message = after(&daemon, &message, &[]).await;
            assert_eq!(message["reset"], false, "a page goes on from the last");
        }
        assert_eq!(have.len(), 198);
        assert!(!have.contains("p-0") && !have.contains("p-199"), "removed between two pages");
    }

    #[tokio::test]
    async fn a_reader_behind_more_removals_than_are_kept_starts_over() {
        let daemon = daemon();
        daemon
            .lock()
            .procs
            .extend((0_i32..1100_i32).map(|number| proc(&format!("p-{number}"))));
        daemon.changed();
        let mut message = after(&daemon, &Value::Null, &[]).await;
        while message["more"] == true {
            message = after(&daemon, &message, &[]).await;
        }
        daemon.lock().procs.clear();
        daemon.changed();
        let late = after(&daemon, &message, &[]).await;
        assert_eq!((&late["reset"], &late["processes"]), (&json!(true), &Value::Null));
        assert!(daemon.feed.changes.lock().unwrap().by_number.len() <= REMOVALS + 3);
    }

    #[tokio::test]
    async fn a_flood_in_two_logs_loses_and_repeats_no_line() {
        let daemon = daemon();
        let mut message = after(&daemon, &Value::Null, &["a-1", "b 2"]).await;
        let text = |number: usize| format!("\u{17e}lu\u{165}\u{ff}\u{1f415} \"{number}\"");
        log(&daemon, "a-1", (0..5000).map(text));
        log(&daemon, "b 2", (0..5000).map(text));
        let (mut from_a, mut from_b) = (vec![], vec![]);
        for page in 0_i32.. {
            assert!(page < 100_i32, "the records end");
            message = after(&daemon, &message, &["a-1", "b 2"]).await;
            for record in message["records"].as_array().into_iter().flatten() {
                let line = record["line"].as_str().unwrap().to_owned();
                if record["process"] == "a-1" {
                    &mut from_a
                } else {
                    &mut from_b
                }
                .push(line);
            }
            if message["more"] == false {
                break;
            }
        }
        let all: Vec<String> = (0..5000).map(text).collect();
        assert!(from_a == all, "{} records of a-1", from_a.len());
        assert!(from_b == all, "{} records of b 2", from_b.len());
    }

    #[tokio::test]
    async fn a_record_longer_than_a_message_is_cut_and_the_next_one_follows() {
        let daemon = daemon();
        let mut message = after(&daemon, &Value::Null, &["a-1"]).await;
        let long = "\u{1f415}".repeat(MESSAGE);
        log(
            &daemon,
            "a-1",
            ["before".to_owned(), long.clone(), "after".to_owned()].into_iter(),
        );
        let mut records = vec![];
        for _ in 0_i32..4_i32 {
            message = after(&daemon, &message, &["a-1"]).await;
            records.extend(message["records"].as_array().cloned().unwrap_or_default());
        }
        assert_eq!(records.len(), 3);
        assert_eq!((&records[0]["line"], &records[2]["line"]), (&json!("before"), &json!("after")));
        assert_eq!((&records[1]["cut"], &records[0]["cut"]), (&json!(true), &Value::Null));
        assert!(long.starts_with(records[1]["line"].as_str().unwrap()), "its start");
    }

    fn lines(message: &Value) -> Vec<&str> {
        message["records"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|record| record["line"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_new_log_starts_at_its_tail_and_a_known_one_goes_on_however_far_behind() {
        let daemon = daemon();
        log(&daemon, "a-1", (0_i32..50_i32).map(|number| format!("{number}")));
        let ask = |since: &Value| {
            json!({"since": since, "logs": ["a-1"], "tail": 3_i32,
                "timeout_ms": 0_i32})
        };
        let first = events(&daemon, &ask(&Value::Null)).await.unwrap();
        assert_eq!(first["reset"], true);
        assert_eq!(lines(&first), ["47", "48", "49"], "with the state, in one message");
        let later: Vec<String> = (50_i32..60_i32).map(|number| format!("{number}")).collect();
        log(&daemon, "a-1", later.iter().cloned());
        let second = events(&daemon, &ask(&first["cursor"])).await.unwrap();
        assert_eq!(lines(&second), later, "more than the tail");

        let mut reader = Reader::open(&daemon, &ask(&second["cursor"])).unwrap();
        log(&daemon, "a-1", later.iter().cloned());
        reader.follow(&daemon, &json!(["b-2", "a-1"])).unwrap();
        assert_eq!(lines(&reader.next(&daemon).await), later, "after another `follow`");
    }

    #[tokio::test]
    async fn a_log_without_records_is_passed_over_and_a_shorter_one_starts_again() {
        let daemon = daemon();
        let first = after(&daemon, &Value::Null, &["a-1"]).await;
        let path = daemon.log_path("a-1");
        fs::write(&path, "not a record\n".repeat(MESSAGE.div_euclid(4))).unwrap();
        log(&daemon, "a-1", ["behind it".to_owned()].into_iter());
        let waiting = json!({"since": first["cursor"], "logs": ["a-1"]});
        let second = events(&daemon, &waiting).await.unwrap();
        assert_eq!(lines(&second), ["behind it"]);

        fs::remove_file(&path).unwrap();
        log(&daemon, "a-1", ["new".to_owned()].into_iter());
        assert_eq!(lines(&after(&daemon, &second, &["a-1"]).await), ["new"]);
    }

    #[tokio::test]
    async fn a_record_that_does_not_fit_beside_the_state_comes_whole_in_the_next_message() {
        let daemon = daemon();
        let first = after(&daemon, &Value::Null, &["a-1"]).await;
        let mut row = proc("a-1");
        row.holder = "h".repeat(MESSAGE.div_euclid(2));
        daemon.lock().procs.push(row);
        daemon.changed();
        let long = "x".repeat(MESSAGE.div_euclid(4).saturating_mul(3));
        log(&daemon, "a-1", ["short".to_owned(), long.clone()].into_iter());
        let second = after(&daemon, &first, &["a-1"]).await;
        assert_eq!((ids(&second["processes"]), lines(&second)), (vec!["a-1"], vec!["short"]));
        assert_eq!(second["more"], true, "the long one waits");
        let third = after(&daemon, &second, &["a-1"]).await;
        assert!(lines(&third) == [long.as_str()] && third["records"][0]["cut"].is_null());
    }

    #[tokio::test]
    async fn logs_take_turns_from_one_call_to_the_next() {
        let daemon = daemon();
        let mut message = after(&daemon, &Value::Null, &["a-1", "b-2"]).await;
        let long = "x".repeat(MESSAGE.div_euclid(4).saturating_mul(3));
        for id in ["a-1", "b-2"] {
            log(&daemon, id, [long.clone(), long.clone()].into_iter());
        }
        let mut order = vec![];
        for _ in 0_i32..4_i32 {
            message = after(&daemon, &message, &["a-1", "b-2"]).await;
            assert_eq!(message["records"].as_array().unwrap().len(), 1);
            order.push(message["records"][0]["process"].clone());
        }
        assert_ne!(order[0], order[1], "{order:?}");
        assert_eq!((&order[0], &order[1]), (&order[2], &order[3]));
    }

    #[tokio::test]
    async fn records_wait_for_their_group_between_two_calls_too() {
        let daemon = daemon();
        let first = after(&daemon, &Value::Null, &["a-1"]).await;
        log(&daemon, "a-1", ["one".to_owned()].into_iter());
        let started = Instant::now();
        let ask = json!({"since": first["cursor"], "logs": ["a-1"], "log_group_ms": 300_i32});
        assert_eq!(lines(&events(&daemon, &ask).await.unwrap()), ["one"]);
        assert!(started.elapsed() >= Duration::from_millis(300), "{:?}", started.elapsed());

        // Never past the timeout.
        let hour = json!({"since": first["cursor"], "logs": ["a-1"],
            "log_group_ms": 3_600_000_i32, "timeout_ms": 50_i32});
        assert_eq!(lines(&events(&daemon, &hour).await.unwrap()), ["one"]);
    }

    #[tokio::test]
    async fn after_more_a_call_with_a_group_of_0_answers_at_once() {
        let daemon = daemon();
        let runs = ["a-1", "b-2", "c-3"];
        let first = after(&daemon, &Value::Null, &runs).await;
        for id in runs {
            log(&daemon, id, (0_i32..200_i32).map(|number| format!("{number:01000}")));
            let size = fs::metadata(daemon.log_path(id)).unwrap().len();
            assert!(size < u64::try_from(MESSAGE).unwrap(), "{id} alone fits a message");
        }
        let ask = |message: &Value, group: i32| {
            json!({"since": message["cursor"], "logs": runs, "log_group_ms": group,
                "timeout_ms": 20_000_i32})
        };
        let mut message = events(&daemon, &ask(&first, 100_i32)).await.unwrap();
        assert_eq!(message["more"], true, "together they don't fit");
        let mut records = message["records"].as_array().unwrap().clone();
        while message["more"] == true {
            let params = ask(&message, 0_i32);
            message = time::timeout(Duration::ZERO, events(&daemon, &params))
                .await
                .expect("the rest is there, so nothing to wait for")
                .unwrap();
            records.extend(message["records"].as_array().unwrap().iter().cloned());
        }
        assert_eq!(records.len(), 600);
    }

    #[tokio::test]
    async fn a_run_whose_id_starts_with_a_dot_is_followed_and_one_outside_the_logs_refused() {
        let daemon = daemon();
        let first = after(&daemon, &Value::Null, &["._build.sh-1"]).await;
        log(&daemon, "._build.sh-1", ["built".to_owned()].into_iter());
        assert_eq!(lines(&after(&daemon, &first, &["._build.sh-1"]).await), ["built"]);
        for id in ["../x", "a/b", ""] {
            let err = events(&daemon, &json!({"logs": [id]})).await.unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "bad_request", "{id:?}");
        }
    }

    #[tokio::test]
    async fn a_change_wakes_a_waiting_reader_and_records_wait_for_their_group() {
        let daemon = daemon();
        let hello = json!({"logs": ["a-1"], "log_group_ms": 3_600_000_i32});
        let mut reader = Reader::open(&daemon, &hello).unwrap();
        log(&daemon, "a-1", ["one".to_owned()].into_iter());
        assert_eq!(lines(&reader.next(&daemon).await), ["one"], "with the first message");
        log(&daemon, "a-1", ["two".to_owned()].into_iter());
        let soon = Duration::from_millis(200);
        assert!(time::timeout(soon, reader.next(&daemon)).await.is_err(), "grouped for an hour");
        daemon.lock().procs.push(proc("a-1"));
        daemon.changed();
        let message = reader.next(&daemon).await;
        assert_eq!(ids(&message["processes"]), ["a-1"], "a changed state doesn't wait");
        assert_eq!(lines(&message), ["two"], "and takes the waiting records along");
    }

    #[test]
    fn a_message_is_ascii_and_decodes_to_the_same() {
        let value = json!({"line": "p\u{159}\u{ed}li\u{161} \u{1f415} \"\\\u{7f}\u{1}"});
        let text = ascii(&value);
        assert!(text.is_ascii(), "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), value);
        let line = value["line"].as_str().unwrap();
        for max in 0..80 {
            let short = cut(line, max);
            assert!(line.starts_with(&short), "{short}");
            assert!(ascii(&json!(short)).len() <= max + 2, "{max}: {short}");
        }
    }
}
