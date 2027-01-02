use crate::daemon::coded;
use crate::eco::{Level, Source};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::iter;
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Record {
    /// Unix milliseconds.
    pub ts: u64,
    pub source: Source,
    pub level: Level,
    pub line: String,
}

/// Opaque to clients: `<process id>@<byte offset>`.
pub(crate) fn cursor(process: &str, offset: u64) -> String {
    format!("{process}@{offset}")
}

pub(crate) fn names_log(id: &str) -> bool {
    // The id names a file in the logs dir: no separators, so it can't name one elsewhere.
    !id.is_empty() && !id.contains('/')
}

pub(crate) fn parse_cursor(cursor: &str) -> Result<(String, u64)> {
    let parsed = cursor
        .rsplit_once('@')
        .filter(|(id, _)| names_log(id))
        .and_then(|(id, off)| Some((id.to_owned(), off.parse().ok()?)));
    parsed.ok_or_else(|| {
        let grammar = "expected <process id>@<byte offset>, as --mark or a previous logs call \
                    prints it; logs --all reads a whole run";
        coded("bad_request", format!("malformed cursor {cursor:?}: {grammar}"))
    })
}

pub(crate) struct LogFile {
    file: Option<File>,
    pub(crate) len: u64,
}

impl LogFile {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let file = File::options().create(true).append(true).open(path)?;
        Ok(Self {
            len: file.metadata()?.len(),
            file: Some(file),
        })
    }

    /// Drops what is appended.
    pub(crate) const fn nowhere() -> Self {
        Self { file: None, len: 0 }
    }

    /// Returns the offset just past the written record.
    pub(crate) fn append(&mut self, rec: &Record) -> u64 {
        let Some(file) = &mut self.file else {
            return self.len;
        };
        let mut line = match serde_json::to_vec(rec) {
            Ok(line) => line,
            Err(err) => {
                crate::daemon::elog!("collie: not logging a record ({err}): {}", rec.line);
                return self.len;
            }
        };
        line.push(b'\n');
        if file.write_all(&line).is_ok() {
            self.len = self.len.saturating_add(u64::try_from(line.len()).unwrap_or(u64::MAX));
        }
        // The file is O_APPEND and other handles append too (a remote run's mirror): the end is
        // where this record ended.
        if let Ok(meta) = file.metadata() {
            self.len = meta.len();
        }
        self.len
    }
}

#[derive(Default)]
pub(crate) struct Filter {
    pub level: Option<Level>,
    pub source: Option<Source>,
    /// Matched anywhere in a record's line, which may span several lines.
    pub grep: Option<regex::Regex>,
    /// Only records from then on, Unix ms.
    pub after: Option<u64>,
}

impl Filter {
    pub(crate) fn keep(&self, record: &Record) -> bool {
        self.level.is_none_or(|level| record.level >= level)
            && self.source.is_none_or(|source| record.source == source)
            && self.after.is_none_or(|after| record.ts >= after)
            && self.grep.as_ref().is_none_or(|re| re.is_match(&record.line))
    }
}

/// The complete records from `offset` on that `filter` keeps, and the offset after the last
/// complete one.
pub(crate) fn read(path: &Path, offset: u64, filter: &Filter) -> Result<(Vec<Record>, u64)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    _ = file.seek(SeekFrom::Start(offset))?;
    // What the file held when opened: a concurrent appender can't keep the read going.
    let mut reader = BufReader::new(file.take(len.saturating_sub(offset)));
    let (mut recs, mut end, mut line) = (vec![], offset, vec![]);
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        // The end, or a record still being written.
        if line.last() != Some(&b'\n') {
            return Ok((recs, end));
        }
        end = end.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        if let Ok(record) = serde_json::from_slice(&line)
            && filter.keep(&record)
        {
            recs.push(record);
        }
    }
}

/// Records of a log read one piece at a time, each with the offset after it.
pub(crate) struct Page {
    pub(crate) records: Vec<(Record, u64)>,
    /// Where the page ends, past any lines that hold no record.
    pub(crate) end: u64,
    /// The log goes on after it.
    pub(crate) more: bool,
}

/// The complete records in the `max` bytes from `offset` on; a first one longer than that comes
/// whole. None of them when there is no log yet; from the start when the log is shorter than
/// `offset`, so not the one that offset is from.
pub(crate) fn page(path: &Path, offset: u64, max: usize) -> Result<Page> {
    let mut page = Page {
        records: vec![],
        end: offset,
        more: false,
    };
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(page),
        Err(err) => return Err(err.into()),
    };
    let len = file.metadata()?.len();
    if page.end > len {
        page.end = 0;
    }
    let limit = page.end.saturating_add(u64::try_from(max).unwrap_or(u64::MAX));
    _ = file.seek(SeekFrom::Start(page.end))?;
    let mut reader = BufReader::new(file.take(len.saturating_sub(page.end)));
    let mut line = vec![];
    while page.end < limit {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        // The end, or a record still being written.
        if line.last() != Some(&b'\n') {
            return Ok(page);
        }
        page.end = page.end.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        if let Ok(record) = serde_json::from_slice(&line) {
            page.records.push((record, page.end));
        }
    }
    page.more = page.end < len;
    Ok(page)
}

/// Where the last `n` records of a log start; 0 when it holds fewer or doesn't exist.
pub(crate) fn last(path: &Path, n: usize) -> Result<u64> {
    const BLOCK: u64 = 64 * 1024;
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    let mut start = file.metadata()?.len();
    // The newline that ends the last record is one more.
    let mut left = n.saturating_add(1);
    let mut block = vec![];
    while start > 0 {
        let len = start.min(BLOCK);
        start = start.saturating_sub(len);
        _ = file.seek(SeekFrom::Start(start))?;
        block.clear();
        _ = (&mut file).take(len).read_to_end(&mut block)?;
        for (at, _) in block.iter().enumerate().rev().filter(|(_, byte)| **byte == b'\n') {
            left = left.saturating_sub(1);
            if left == 0 {
                let after = u64::try_from(at).unwrap_or(u64::MAX).saturating_add(1);
                return Ok(start.saturating_add(after));
            }
        }
    }
    Ok(0)
}

/// Hands `take` the complete records of a log, each with the offset it starts at, from the newest
/// back until it returns false. The offset after the last complete one.
fn back(path: &Path, mut take: impl FnMut(Record, u64) -> bool) -> Result<u64> {
    const BLOCK: u64 = 64 * 1024;
    let mut file = File::open(path)?;
    let mut start = file.metadata()?.len();
    let mut end = None;
    let mut block = vec![];
    // The line that goes on before `start`, its last piece first: a long one spans many blocks.
    let mut pieces: Vec<Vec<u8>> = vec![];
    while start > 0 {
        let len = start.min(BLOCK);
        start = start.saturating_sub(len);
        _ = file.seek(SeekFrom::Start(start))?;
        block.clear();
        _ = (&mut file).take(len).read_to_end(&mut block)?;
        let mut rest = block.as_slice();
        while let Some(newline) = rest.iter().rposition(|&byte| byte == b'\n') {
            let (before, line) = rest.split_at(newline);
            let after = u64::try_from(newline).unwrap_or(u64::MAX).saturating_add(1);
            let at = start.saturating_add(after);
            rest = before;
            // What follows the last newline is a record still being written.
            let Some(whole) = end else {
                end = Some(at);
                continue;
            };
            pieces.push(line.to_vec());
            pieces.reverse();
            let record = serde_json::from_slice(&pieces.concat());
            pieces.clear();
            if record.is_ok_and(|found| !take(found, at)) {
                return Ok(whole);
            }
        }
        if end.is_some() {
            pieces.push(rest.to_vec());
        }
    }
    pieces.reverse();
    if let Ok(record) = serde_json::from_slice(&pieces.concat()) {
        _ = take(record, 0);
    }
    Ok(end.unwrap_or(0))
}

/// The last `n` records that `filter` keeps, and the offset after the last complete record.
pub(crate) fn tail(path: &Path, n: usize, filter: &Filter) -> Result<(Vec<Record>, u64)> {
    let mut recs = vec![];
    let end = back(path, |record, _| {
        if recs.len() < n && filter.keep(&record) {
            recs.push(record);
        }
        recs.len() < n
    })?;
    recs.reverse();
    Ok((recs, end))
}

/// Where the last `n` records that `filter` keeps start; the end of the log when it keeps none.
pub(crate) fn tail_start(path: &Path, n: usize, filter: &Filter) -> Result<u64> {
    let (mut left, mut start) = (n, None);
    let end = back(path, |record, at| {
        if left > 0 && filter.keep(&record) {
            left = left.saturating_sub(1);
            start = Some(at);
        }
        left > 0
    })?;
    Ok(start.unwrap_or(end))
}

/// The records of `log`, each with its cursor, read one at a time; the last one also when no
/// newline ends it. None when there is no log.
pub(crate) fn records(log: &Path) -> impl Iterator<Item = (String, Record)> + use<> {
    let id = log.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let mut reader = File::open(log).ok().map(BufReader::new);
    let (mut line, mut next) = (vec![], 0_u64);
    iter::from_fn(move || {
        loop {
            line.clear();
            let read = reader.as_mut()?.read_until(b'\n', &mut line).ok()?;
            if read == 0 {
                return None;
            }
            let start = next;
            next = next.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            if let Ok(record) = serde_json::from_slice(&line) {
                return Some((cursor(&id, start), record));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Coded;
    use std::fs;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn since_mark_returns_only_new_records() {
        let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/tmp/logs-test"));
        fs::create_dir_all(dir).unwrap();
        let path = dir.join("p.log");
        drop(fs::remove_file(&path));
        let mut log = LogFile::open(&path).unwrap();
        let rec = |level, line: &str| Record {
            ts: 0,
            source: Source::Stdout,
            level,
            line: line.into(),
        };
        for i in 0_i32..5_i32 {
            _ = log.append(&rec(Level::Info, &format!("old {i}")));
        }
        let mark = cursor("p", log.len);
        _ = log.append(&rec(Level::Info, "new 0"));
        _ = log.append(&rec(Level::Warn, "new 1"));
        _ = log.append(&rec(Level::Error, "new 2"));

        let (_, off) = parse_cursor(&mark).unwrap();
        let all = Filter::default();
        let (recs, end) = read(&path, off, &all).unwrap();
        assert_eq!(
            recs.iter().map(|record| record.line.as_str()).collect::<Vec<_>>(),
            ["new 0", "new 1", "new 2"]
        );
        assert_eq!(end, log.len);
        assert_eq!(read(&path, end, &all).unwrap().0.len(), 0);

        let warn = Filter {
            level: Some(Level::Warn),
            ..Filter::default()
        };
        assert_eq!(tail(&path, 200, &warn).unwrap().0.len(), 2);
        let grep = Filter {
            grep: Some(regex::Regex::new("^(old 4|new 2)$").unwrap()),
            ..Filter::default()
        };
        assert_eq!(tail(&path, 200, &grep).unwrap().0.len(), 2, "a match anywhere in the run");
        assert_eq!(tail(&path, 1, &grep).unwrap().0[0].line, "new 2", "the tail of the matches");
        let later = Filter { after: Some(1), ..Filter::default() };
        assert!(tail(&path, 200, &later).unwrap().0.is_empty(), "every record is from ts 0");
    }

    #[test]
    fn a_log_read_from_its_end_gives_what_reading_all_of_it_gives() {
        let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/tmp/logs-back-test"));
        fs::create_dir_all(dir).unwrap();
        let path = dir.join("p.log");
        let line = |level, text: &str| {
            let record = Record {
                ts: 0,
                source: Source::Stdout,
                level,
                line: text.into(),
            };
            format!("{}\n", serde_json::to_string(&record).unwrap()).into_bytes()
        };
        let short: Vec<u8> = (0_i32..3_000_i32)
            .flat_map(|n| line(Level::Info, &format!("line {n}")))
            .collect();
        // Longer than three of the pieces it is read in.
        let long = line(Level::Error, &"\u{e9}x".repeat(70_000));
        let broken = b"{\"ts\":0,\"source\":\"stdout\",\"level\":\"error\",\"line\":\"\xff\"}\n";
        let warned = line(Level::Warn, "warned");
        let half = long.strip_suffix(b"\n").unwrap();
        let logs = [
            vec![],
            b"\n".to_vec(),
            half.to_vec(),
            long.clone(),
            short.clone(),
            [
                &warned,
                short.as_slice(),
                &long,
                broken,
                b"\n\nno record\n",
                &warned,
            ]
            .concat(),
            [&long, &long, short.as_slice(), &warned, half].concat(),
            [&warned, broken.as_slice(), b"{\"ts\":0"].concat(),
        ];
        let filters = [
            Filter::default(),
            Filter {
                level: Some(Level::Warn),
                ..Filter::default()
            },
            Filter {
                grep: Some(regex::Regex::new("^line 1[0-9]*$").unwrap()),
                ..Filter::default()
            },
            Filter { after: Some(1), ..Filter::default() },
        ];
        for (log, bytes) in logs.iter().enumerate() {
            fs::write(&path, bytes).unwrap();
            let complete = bytes.iter().rposition(|&byte| byte == b'\n').map_or(0, |at| at + 1);
            let mut at = 0;
            let mut with_cursors = vec![];
            for row in bytes.split(|&byte| byte == b'\n') {
                if let Ok(record) = serde_json::from_slice::<Record>(row) {
                    with_cursors.push((format!("p@{at}"), record));
                }
                at += row.len() + 1;
            }
            assert!(records(&path).eq(with_cursors), "log {log}, each record with its cursor");
            for (which, filter) in filters.iter().enumerate() {
                let kept: Vec<Record> = bytes[..complete]
                    .split(|&byte| byte == b'\n')
                    .filter_map(|row| serde_json::from_slice(row).ok())
                    .filter(|record| filter.keep(record))
                    .collect();
                let end = u64::try_from(complete).unwrap();
                let about = format!("log {log}, filter {which}");
                assert!(read(&path, 0, filter).unwrap() == (kept.clone(), end), "{about}");
                for n in [0, 1, 2, 200, usize::MAX] {
                    let last = &kept[kept.len().saturating_sub(n)..];
                    let (recs, tail_end) = tail(&path, n, filter).unwrap();
                    assert!(recs == last && tail_end == end, "the last {n} of {about}");
                    let start = tail_start(&path, n, filter).unwrap();
                    let (from, _) = read(&path, start, filter).unwrap();
                    assert!(from == last, "read from where the last {n} start, {about}");
                }
            }
        }
        fs::remove_file(&path).unwrap();
        for missing in [
            read(&path, 0, &filters[0]).is_err(),
            tail(&path, 1, &filters[0]).is_err(),
            tail_start(&path, 1, &filters[0]).is_err(),
        ] {
            assert!(missing, "no log is an error");
        }
    }

    #[test]
    fn the_last_lines_of_a_big_log_are_read_without_the_rest_of_it() {
        let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/tmp/logs-big-test"));
        fs::create_dir_all(dir).unwrap();
        let path = dir.join("p.log");
        // Takes no room on the disk, but as long to read as if it did.
        File::create(&path).unwrap().set_len(64 * 1024 * 1024).unwrap();
        File::options().append(true).open(&path).unwrap().write_all(b"\n").unwrap();
        let mut log = LogFile::open(&path).unwrap();
        for text in ["one", "two"] {
            _ = log.append(&Record {
                ts: 0,
                source: Source::Stdout,
                level: Level::Info,
                line: text.into(),
            });
        }
        let filter = Filter::default();
        // A busy machine can stall either read, so the best of several counts.
        let fast = (0_i32..20_i32).any(|_| {
            let all = Instant::now();
            drop(read(&path, 0, &filter).unwrap());
            let whole = all.elapsed();
            let some = Instant::now();
            let (recs, _) = tail(&path, 1, &filter).unwrap();
            let start = tail_start(&path, 1, &filter).unwrap();
            let (_, mark) = tail(&path, 0, &filter).unwrap();
            let took = some.elapsed();
            assert_eq!(recs[0].line, "two");
            assert!(start < mark && mark == log.len, "{start} {mark}");
            took * 10 < whole
        });
        fs::remove_file(&path).unwrap();
        assert!(fast, "the last line takes as long as the whole log");
    }

    #[test]
    fn a_logs_first_record_comes_before_the_rest_of_it_is_read() {
        let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/tmp/logs-pipe-test"));
        fs::create_dir_all(dir).unwrap();
        let path = dir.join("p.log");
        drop(fs::remove_file(&path));
        let made = Command::new("mkfifo").arg(&path).status();
        assert!(made.expect("this test needs mkfifo").success());
        // Reading it ends only when nobody has it open to write.
        let mut pipe = File::options().read(true).write(true).open(&path).unwrap();
        pipe.write_all(b"{\"ts\":0,\"source\":\"stdout\",\"level\":\"info\",\"line\":\"one\"}\n")
            .unwrap();
        let (found, first) = mpsc::channel();
        let reading = path.clone();
        drop(thread::spawn(move || found.send(records(&reading).next())));
        let one = first.recv_timeout(Duration::from_secs(20));
        drop(pipe);
        fs::remove_file(&path).unwrap();
        let (at, record) = one.expect("the first record waits for the whole log").unwrap();
        assert_eq!((at.as_str(), record.line.as_str()), ("p@0", "one"));
    }

    #[test]
    fn a_cursor_names_a_log_in_the_logs_dir_only() {
        for cursor in ["../x@0", "a/b@0", "@0", "p", "p@x"] {
            let err = parse_cursor(cursor).unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "bad_request", "{cursor}");
        }
        for id in ["cargo test-17", "._build.sh-1"] {
            assert_eq!(parse_cursor(&cursor(id, 42)).unwrap(), (id.to_owned(), 42));
        }
    }
}
