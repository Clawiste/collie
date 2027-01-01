use crate::daemon::coded;
use crate::eco::{Level, Source};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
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

/// Complete records from `offset` on, and the offset after the last complete one.
pub(crate) fn read(path: &Path, offset: u64) -> Result<(Vec<Record>, u64)> {
    let mut file = File::open(path)?;
    let end = file.metadata()?.len();
    _ = file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![];
    // What the file held when opened: a concurrent appender can't keep the read going.
    _ = file.take(end.saturating_sub(offset)).read_to_end(&mut buf)?;
    // A record being appended concurrently may be half-written; stop at the last newline.
    let complete = buf.iter().rposition(|&byte| byte == b'\n').map_or(0, |i| i.saturating_add(1));
    buf.truncate(complete);
    let recs = buf
        .split(|&byte| byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    Ok((recs, offset.saturating_add(u64::try_from(complete).unwrap_or(u64::MAX))))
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

// ponytail: reads the whole file to take the tail; seek backwards if logs grow past a few MB
pub(crate) fn tail(path: &Path, n: usize, filter: &Filter) -> Result<(Vec<Record>, u64)> {
    let (mut recs, end) = read(path, 0)?;
    recs.retain(|record| filter.keep(record));
    Ok((recs.split_off(recs.len().saturating_sub(n)), end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Coded;
    use std::fs;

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
        let (recs, end) = read(&path, off).unwrap();
        assert_eq!(
            recs.iter().map(|record| record.line.as_str()).collect::<Vec<_>>(),
            ["new 0", "new 1", "new 2"]
        );
        assert_eq!(end, log.len);
        assert_eq!(read(&path, end).unwrap().0.len(), 0);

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
