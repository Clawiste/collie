use super::history::{HISTORY, read_history};
use super::results::count;
use super::{At as _, D, Stage, now_ms};
use crate::eco::{self, Ecosystem, Level, Source};
use crate::logs::{self, LogFile, Record};
use serde_json::json;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};

pub(super) fn emit(d: &D, id: &str, log: &Mutex<LogFile>, rec: Record) {
    let off = log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).append(&rec);
    let mut v = match serde_json::to_value(rec) {
        Ok(v) => v,
        Err(e) => {
            elog!("collie: not sending a record of {id}: {e}");
            return;
        }
    };
    *v.at_mut("process") = id.into();
    *v.at_mut("cursor") = logs::cursor(id, off).into();
    drop(d.tx.send(json!({"event": "log", "data": v})));
}

/// Logs collie's own `line` about process `id` at `level`, on its stderr.
pub(super) fn emit_line(d: &D, id: &str, log: &Mutex<LogFile>, level: Level, line: String) {
    emit(
        d,
        id,
        log,
        Record {
            ts: now_ms(),
            source: Source::Stderr,
            level,
            line,
        },
    );
}

/// Where a process's output goes: process `id` in `d`, its log, and the adapter that reads its
/// lines.
#[derive(Clone, Copy)]
pub(super) struct Sink<'run> {
    pub(super) d: &'run D,
    pub(super) id: &'run str,
    pub(super) log: &'run Mutex<LogFile>,
    pub(super) e: &'run dyn Ecosystem,
}

/// A finished record: when its first line came, that line, and the lines that continue it.
type Finished = (u64, String, Vec<String>);

/// One stream's record in the making: its first line (with when it came) and the lines that
/// continue it.
#[derive(Default)]
struct Block {
    head: Option<(u64, String)>,
    rest: Vec<String>,
    /// Blank lines after a block's last line: kept only if another of its lines follows.
    blanks: usize,
}

impl Block {
    /// Takes `line`, arrived at `ts`; true when it starts a record, with the record it ends (first
    /// line, the rest).
    fn push(&mut self, ts: u64, line: &str, continues: bool) -> (bool, Option<Finished>) {
        let open = self.head.is_some() && !self.rest.is_empty();
        if open && line.trim().is_empty() {
            self.blanks = self.blanks.saturating_add(1);
            return (false, None);
        }
        // ponytail: 200 lines a block, against runaway input; past that, lines go on as records of
        // their own.
        if continues
            && self.head.is_some()
            && self.rest.len().saturating_add(self.blanks).saturating_add(1) < 200
        {
            self.rest
                .extend(std::iter::repeat_n(String::new(), std::mem::take(&mut self.blanks)));
            self.rest.push(line.into());
            return (false, None);
        }
        let done = self.take();
        self.head = Some((ts, line.into()));
        (true, done)
    }

    /// The record so far, if any, without trailing blank lines.
    fn take(&mut self) -> Option<Finished> {
        self.blanks = 0;
        self.head.take().map(|(ts, head)| (ts, head, std::mem::take(&mut self.rest)))
    }
}

/// `lines` as records, each a first line with the lines `continues` joins to it (`Block`, minus the
/// timing).
#[cfg(test)]
pub(crate) fn group(lines: &[&str], continues: impl Fn(&str, &str) -> bool) -> Vec<String> {
    let mut b = Block::default();
    let join = |(_, head, rest): Finished| {
        std::iter::once(head).chain(rest).collect::<Vec<_>>().join("\n")
    };
    let mut out = vec![];
    for l in lines {
        let joins = b.head.as_ref().is_some_and(|(_, open)| continues(open, l));
        out.extend(b.push(0, l, joins).1.map(join));
    }
    out.extend(b.take().map(join));
    out
}

/// Emits a finished record, classified by its first line.
fn emit_block(
    d: &D,
    id: &str,
    log: &Mutex<LogFile>,
    e: &dyn Ecosystem,
    src: Source,
    (ts, head, rest): Finished,
) {
    let (level, mut line) = e.classify(src, &head);
    for l in rest {
        line.push('\n');
        line.push_str(&l);
    }
    emit(d, id, log, Record { ts, source: src, level, line });
}

/// With `watch`, asks the adapter whether each record's first line shows the app launched, until
/// one does. Lines the adapter says continue a record (`Ecosystem::continues`) join it; a record
/// goes out when the next one starts, the stream ends, or 200 ms pass without a line, so live
/// output lags by that at most. A build's (and an exec's) lines go through the adapter's `progress`
/// first, which may leave some out; returns the stream's last progress, None once the build part of
/// an exec is over. Once `cut` completes it stops reading, with what it read so far logged.
pub(super) async fn pump(
    sink: Sink<'_>,
    r: impl AsyncRead + Unpin,
    src: Source,
    mut watch: bool,
    cut: impl Future<Output = ()>,
) -> Option<eco::Progress> {
    let Sink { d, id, log, e } = sink;
    let mut r = BufReader::new(r);
    // `read_until` keeps a line cut short in `buf`; once `cut`, `left` holds the rest `r` had read.
    let (mut buf, mut left) = (vec![], None::<std::io::Cursor<Vec<u8>>>);
    tokio::pin!(cut);
    let (mut counted_at, mut shown_at) = (0_u64, 0_u64);
    let mut block = Block::default();
    let tracks =
        src == Source::Build || d.lock().procs.iter().any(|p| p.id == id && p.kind == "exec");
    let (mut progress, mut shown, mut estimate) = (None::<eco::Progress>, None, None);
    loop {
        let next = if let Some(rest) = &mut left {
            std::io::BufRead::read_until(rest, b'\n', &mut buf)
        } else {
            tokio::select! {
                next = r.read_until(b'\n', &mut buf) => next,
                () = &mut cut => {
                    left = Some(std::io::Cursor::new(r.buffer().to_vec()));
                    continue;
                }
                () = tokio::time::sleep(Duration::from_millis(200)), if block.head.is_some() => {
                    if let Some(b) = block.take() {
                        emit_block(d, id, log, e, src, b);
                    }
                    continue;
                }
            }
        };
        let l = next.ok().filter(|_| !buf.is_empty()).map(|_| std::mem::take(&mut buf));
        let Some(l) = l else { break };
        let raw = String::from_utf8_lossy(&l);
        let raw = raw.trim_end_matches(['\r', '\n']);
        let raw = if tracks {
            let kept = e.progress(raw, &mut progress);
            let tests_started = e.outcome(raw).is_some();
            if tests_started {
                progress = None;
            }
            if let Some(pr) = progress.as_mut().filter(|pr| pr.unit == "steps") {
                pr.total = *estimate.get_or_insert_with(|| last_steps(d, id));
                pr.estimated = pr.total.is_some();
            }
            let now = progress.as_ref().map(|pr| (pr.done, pr.total, pr.targets.clone()));
            // ponytail: no trailing send; a change within 500 ms of the last one shows with the
            // next line.
            if now != shown && (now.is_none() || now_ms() >= shown_at.saturating_add(500)) {
                (shown, shown_at) = (now, now_ms());
                if let Some(p) = d.lock().procs.iter_mut().find(|p| p.id == id) {
                    p.progress = progress.as_ref().map(|pr| json!(pr));
                }
                d.changed();
            }
            kept
        } else {
            Some(raw.into())
        };
        // Every line read is output; only a kept one (its text as `progress` kept it) says whether
        // it waits on a lock.
        let blocked = raw.as_deref().map(eco::waits_for_lock);
        let flipped = d.lock().procs.iter_mut().find(|p| p.id == id).is_some_and(|p| {
            p.output_at = Some(now_ms());
            blocked.is_some_and(|b| std::mem::replace(&mut p.blocked, b) != b)
        });
        if flipped {
            d.changed();
        }
        let Some(raw) = raw else { continue };
        let raw = raw.as_ref();
        let joins = block.head.as_ref().is_some_and(|(_, open)| e.continues(open, raw));
        let (starts, done) = block.push(now_ms(), raw, joins);
        if let Some(b) = done {
            emit_block(d, id, log, e, src, b);
        }
        if !starts {
            continue;
        }
        if watch && e.launched(src, raw) {
            watch = false;
            if let Some(p) = d.lock().procs.iter_mut().find(|p| p.id == id) {
                p.stage = Stage::Launched;
            }
            d.changed();
        }
        if let Some(outcome) = e.outcome(raw).filter(|_| src != Source::Build) {
            let counted = d
                .lock()
                .procs
                .iter_mut()
                .find(|p| p.id == id && matches!(p.kind.as_str(), "test" | "exec" | "task"))
                .map(|p| count(&mut p.tests, outcome))
                .is_some();
            // ponytail: each snapshot goes to every subscriber, so counts go out at most every 500
            // ms per stream; the last ones with `finish`'s.
            if counted && now_ms() >= counted_at.saturating_add(500) {
                counted_at = now_ms();
                d.changed();
            }
        }
    }
    if let Some(b) = block.take() {
        emit_block(d, id, log, e, src, b);
    }
    progress
}

/// The step count of the newest Xcode build that succeeded of process `id`'s target in its dir,
/// from history.
fn last_steps(d: &D, id: &str) -> Option<u64> {
    let (target, dir) = d
        .lock()
        .procs
        .iter()
        .find(|p| p.id == id)
        .map(|p| (p.target.clone(), p.dir.clone()))?;
    let _g = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    read_history(&d.dir).iter().rev().find(|r| {
        r["target"] == target.as_str() && r["dir"] == *dir.to_string_lossy() && r["steps"].is_u64()
    })?["steps"]
        .as_u64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::problems::build_problems;
    use crate::daemon::testkit::*;
    use std::path::Path;
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt as _;

    #[test]
    fn a_swift_diagnostic_is_one_record_with_its_excerpt_and_notes() {
        let text = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/swiftc-diagnostic.txt"),
        )
        .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let recs = group(&lines, |h, l| eco::Xcode.continues(h, l));
        assert_eq!(recs.len(), 2, "the warning with its note, then the next warning: {recs:#?}");
        assert!(recs.iter().all(|r| !r.trim().is_empty()), "no blank records");
        let block: Vec<&str> = recs[0].lines().collect();
        assert_eq!(
            block.len(),
            15,
            "header, 6 excerpt lines, the blank between, the note and its 6"
        );
        assert!(
            block[0].ends_with("can not be referenced from a nonisolated autoclosure")
                && block[8].ends_with("note: property declared here")
        );
        // swiftc prints `589 | ` with its space; editors may strip it from the fixture.
        assert_eq!(
            block.last().unwrap().trim_end(),
            "589 |",
            "the blank line after the block is trimmed"
        );
        let levels: Vec<Level> = recs
            .iter()
            .map(|r| eco::Xcode.classify(Source::Build, r.lines().next().unwrap()).0)
            .collect();
        assert_eq!(
            levels,
            [Level::Warn, Level::Warn],
            "by the first line: the `- warning marker doesn't count"
        );
        // Outside a block a blank line is a record, as before; a continuing line with no record
        // open starts one.
        assert_eq!(group(&["a", "", "b"], |h, l| eco::Xcode.continues(h, l)), ["a", "", "b"]);
        assert_eq!(group(&["  12 | x", "b"], |_, _| true), ["  12 | x\nb"]);
        // The cap: a block's 201st line starts a record of its own.
        let long: Vec<&str> =
            std::iter::once("h").chain(std::iter::repeat_n("1 | x", 200)).collect();
        assert_eq!(group(&long, |h, l| eco::Xcode.continues(h, l)).len(), 2);
        // One problem, as the header alone gave; the note is none.
        let rec = |line: &str| {
            (
                "p@0".to_owned(),
                Record {
                    ts: 0,
                    source: Source::Build,
                    level: Level::Warn,
                    line: line.into(),
                },
            )
        };
        let root = std::fs::canonicalize(scratch()).unwrap();
        // Relative, as if in this worktree: an absolute path outside it is dropped.
        let relative = recs[0].replace("/Users/dev/Projects/demo/demo-ios/", "");
        let found = build_problems(&[rec(&relative), rec(&relative)], &root, &root, true, false);
        assert_eq!(found.len(), 1, "{found:#?}");
        let i = &found[0];
        assert_eq!(
            (&i["kind"], &i["path"], &i["line"], &i["col"]),
            (
                &json!("warning"),
                &json!("Packages/StepFlow/Module/Sources/Views/StepContainerView.swift"),
                &json!(85_i32),
                &json!(95_i32)
            )
        );
        assert_eq!(
            i["message"],
            "main actor-isolated property 'isOnInnerDisplay' can not be referenced from a \
            nonisolated autoclosure"
        );
        assert_eq!(
            eco::diagnostic(&recs[0]),
            eco::diagnostic(lines[0]),
            "the same problem as its header line"
        );
    }

    #[tokio::test]
    async fn a_cut_pump_logs_its_open_record_and_the_line_it_had_begun() {
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: tokio::sync::broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        d.lock().procs.push(my_app("APP-1", vec![], &Lease::default(), true));
        let path = scratch().join("cut.log");
        let log = Mutex::new(LogFile::open(&path).unwrap());
        // Still open, as a pipe a leftover process holds.
        let (mut w, rd) = tokio::io::duplex(1024);
        w.write_all(b"first\nsecond\nbegun").await.unwrap();
        let sink = Sink {
            d: &d,
            id: "APP-1",
            log: &log,
            e: &eco::Task,
        };
        let cut = tokio::time::sleep(Duration::from_millis(100));
        drop(pump(sink, rd, Source::Stdout, false, cut).await);
        let (recs, _) = logs::tail(&path, 10, &logs::Filter::default()).unwrap();
        let lines: Vec<&str> = recs.iter().map(|r| r.line.as_str()).collect();
        assert_eq!(lines, ["first", "second", "begun"]);
        assert!(d.lock().procs[0].output_at.is_some(), "its lines count as output");
        drop(w);
    }
}
