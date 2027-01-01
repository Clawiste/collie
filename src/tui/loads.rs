use super::fmt::text;
use super::{
    App, Expanded, Failure, Focus, HistoryLoad, LOADING_AFTER, Land, Log, LogLoad, Results,
    STATUS_WAITS, VIEW_CAP,
};
use crate::daemon::{At as _, Coded};
use crate::logs::{self, Record};
use crate::request_with;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::mem;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

/// Asks the daemon for each log that `asked` names, one at a time and of those that queued up only
/// the newest, until the pane is gone.
pub(super) fn load_logs(asked: &mpsc::Receiver<(u64, Value)>, tx: &mpsc::Sender<Value>) {
    while let Ok(first) = asked.recv() {
        let (ask, params) = asked.try_iter().last().unwrap_or(first);
        let answer = request_with("logs", params, false);
        if tx.send(answer_event("logs", json!({"ask": ask}), answer)).is_err() {
            return;
        }
    }
}

pub(super) fn answer_event(event: &str, mut about: Value, answer: Result<Value>) -> Value {
    *about.at_mut("event") = event.into();
    match answer {
        Ok(reply) => *about.at_mut("data") = reply,
        Err(err) => {
            *about.at_mut("code") = err.downcast_ref::<Coded>().map(|coded| &*coded.0).into();
            *about.at_mut("error") = format!("{err:#}").replace('\n', " ").into();
        }
    }
    about
}

pub(super) fn failure_of(frame: &Value) -> Option<Failure> {
    let why = frame.at("error").as_str()?.to_owned();
    let again = matches!(frame.at("code").as_str(), None | Some("unavailable"));
    Some(Failure { why, again })
}

/// Where `records`, of the same log, have the one at `at` in `view`: of several alike, the one with
/// the most of the same records right around it.
fn find_again(view: &[Option<Record>], at: usize, records: &[Record]) -> Option<usize> {
    let alike = |nth: usize| {
        let above = view.iter().take(at.saturating_add(1)).rev().flatten();
        let below = view.iter().skip(at).flatten();
        let same_above = above.zip(records.iter().take(nth.saturating_add(1)).rev());
        let same_below = below.zip(records.iter().skip(nth));
        let before = same_above.take_while(|(one, other)| one == other).count();
        before.saturating_add(same_below.take_while(|(one, other)| one == other).count())
    };
    (0..records.len()).max_by_key(|nth| alike(*nth)).filter(|nth| alike(*nth) > 0)
}

impl App {
    /// Asks for the log of run `id`, to show it at `land`. The lines on show stay until the answer,
    /// those of another log or place at most for `LOADING_AFTER`.
    pub(super) fn load_log(&mut self, id: String, land: Land) {
        #[cfg(test)]
        crate::no_daemon_in_tests("logs");
        let params = match &land {
            Land::Record(cursor) => json!({"since": cursor}),
            Land::Bottom | Land::Stay(_) => json!({"process": id}),
        };
        self.asked_logs = self.asked_logs.saturating_add(1);
        drop(self.loader.send((self.asked_logs, params)));
        self.log = Some(Log {
            jumped: self.log.as_ref().is_some_and(|log| log.jumped && log.id == id),
            id,
            load: LogLoad::Loading {
                ask: self.asked_logs,
                since: self.lines_wait().unwrap_or_else(Instant::now),
                land,
                held: VecDeque::new(),
                again: false,
            },
        });
    }

    /// Since when the lines on show have been waiting to be replaced by a log's.
    fn lines_wait(&self) -> Option<Instant> {
        match &self.log.as_ref()?.load {
            LogLoad::Loading {
                since,
                land: Land::Bottom | Land::Record(_),
                ..
            } => Some(*since),
            LogLoad::Loading { .. }
            | LogLoad::Loaded { .. }
            | LogLoad::Cut
            | LogLoad::Failed { .. } => None,
        }
    }

    /// Records of the log on show were missed: loads it again and keeps the person's place.
    pub(super) fn reload_log(&mut self) {
        let still = self.still();
        let Some(log) = &mut self.log else {
            return;
        };
        match &mut log.load {
            LogLoad::Loading { again, .. } => *again = true,
            LogLoad::Loaded { .. } if log.jumped && still => log.load = LogLoad::Cut,
            LogLoad::Loaded { end, .. } => {
                let (id, land) = (log.id.clone(), Land::Stay(*end));
                self.load_log(id, land);
            }
            LogLoad::Cut | LogLoad::Failed { .. } => {}
        }
    }

    /// Whether new records leave the lines on show in place: scrolled up, or with the cursor off
    /// the last line.
    fn still(&self) -> bool {
        self.scroll > 0 || self.focus == Focus::Logs && self.cursor > 0
    }

    pub(super) fn clear_lines(&mut self) {
        self.view.clear();
        self.rows_built = None;
        self.expanded.fold_rows();
        (self.scroll, self.cursor) = (0, 0);
    }

    /// `on_event` for the answer to `load_log`.
    pub(super) fn on_logs(&mut self, frame: &Value) {
        let still = self.still();
        let Some(log) = &mut self.log else {
            return;
        };
        let LogLoad::Loading { ask, land, held, again, .. } = &mut log.load else {
            return;
        };
        if frame.at("ask") != *ask {
            return;
        }
        let (landed, streamed, missed) = (land.clone(), mem::take(held), *again);
        let place = match landed {
            Land::Bottom => (0, 0),
            Land::Stay(_) => (self.scroll, self.cursor),
            Land::Record(_) => (usize::MAX, usize::MAX),
        };
        if let Some(failure) = failure_of(frame) {
            if missed && failure.again {
                let id = log.id.clone();
                return self.load_log(id, landed);
            }
            let stays = matches!(landed, Land::Stay(_));
            if stays {
                self.msg = format!("log not loaded: {}", failure.why);
            } else if matches!(landed, Land::Record(_)) && !failure.again {
                self.msg = "log no longer kept".into();
            }
            log.load = LogLoad::Failed { land: landed, failure };
            if !stays {
                self.clear_lines();
            }
            return self.load_report();
        }
        let reply = frame.at("data");
        let end = logs::parse_cursor(text(reply.at("cursor"))).map_or(0, |(_, offset)| offset);
        let mut records =
            serde_json::from_value::<Vec<Record>>(reply.at("records").clone()).unwrap_or_default();
        let from_record = matches!(landed, Land::Record(_));
        let after_gap = match landed {
            Land::Stay(from) if still => {
                Some(streamed.iter().filter(|(offset, _)| *offset > from).count())
            }
            Land::Stay(_) | Land::Bottom | Land::Record(_) => None,
        };
        if !(missed && (from_record || after_gap.is_some())) {
            let newer = streamed.into_iter().filter(|(offset, _)| *offset > end);
            records.extend(newer.map(|(_, record)| record));
        }
        let excess = records.len().saturating_sub(VIEW_CAP);
        log.load = if from_record && (missed || excess > 0) {
            records.truncate(VIEW_CAP);
            LogLoad::Cut
        } else {
            drop(records.drain(..excess));
            LogLoad::Loaded {
                end,
                silent: end == 0 && records.is_empty(),
            }
        };
        if let Some(count) = after_gap {
            self.keep_lines(records, count);
        } else {
            self.clear_lines();
            self.view = records.into_iter().map(Some).collect();
            (self.scroll, self.cursor) = place;
        }
        if missed {
            self.reload_log();
        }
        self.load_report();
    }

    /// Shows the `records` that the log on show was loaded with again, with the top line where it
    /// is. When they no longer go back to it, or have too few rows below it to stay scrolled up,
    /// the lines on show stay, cut off from newer ones: of the last `after_gap`, which streamed in
    /// after the missed ones, only those in the window.
    fn keep_lines(&mut self, records: Vec<Record>, after_gap: usize) {
        let width = self.logs_width();
        let entries: Vec<usize> = self.rows(width).iter().map(|(_, entry)| *entry).collect();
        let window = self.scroll.saturating_add(self.page.max(1));
        let top = entries
            .iter()
            .skip(entries.len().saturating_sub(window))
            .copied()
            .find(|entry| self.view.get(*entry).is_some_and(Option::is_some));
        let before = top.map_or(0, |at| entries.iter().filter(|entry| **entry >= at).count());
        let found = top.map_or(Some(records.len()), |at| find_again(&self.view, at, &records));
        let expanded = self.expanded.clone();
        if let Expanded::Rows(open) = &mut self.expanded {
            *open = open.iter().filter_map(|i| find_again(&self.view, *i, &records)).collect();
        }
        let view = mem::replace(&mut self.view, records.into_iter().map(Some).collect());
        self.rows_built = None;
        let rows_from =
            |app: &mut Self, at| app.rows(width).iter().filter(|(_, entry)| *entry >= at).count();
        let least = before.saturating_add(self.scroll.min(1));
        let enough = found
            .map(|at| rows_from(self, at))
            .filter(|after| self.scroll.saturating_add(*after) >= least);
        let after = enough.unwrap_or_else(|| {
            (self.view, self.expanded) = (view, expanded);
            let bottom = entries.iter().rev().nth(self.scroll).copied().unwrap_or_default();
            let kept = self.view.len().saturating_sub(after_gap);
            self.view.truncate(kept.max(bottom.saturating_add(1)));
            if let Some(log) = &mut self.log {
                log.load = LogLoad::Cut;
            }
            self.rows_built = None;
            rows_from(self, top.unwrap_or_default())
        });
        self.scroll = self.scroll.saturating_add(after).saturating_sub(before);
        self.cursor = self.cursor.saturating_add(after).saturating_sub(before);
    }

    /// `on_event` for a streamed record of the log on show, which a log that loads holds back.
    pub(super) fn on_log(&mut self, data: &Value) {
        let Ok(record) = serde_json::from_value::<Record>(data.clone()) else {
            return;
        };
        let offset = logs::parse_cursor(text(data.at("cursor"))).map_or(u64::MAX, |(_, at)| at);
        let still = self.still();
        let Some(log) = &mut self.log else {
            return;
        };
        match &mut log.load {
            LogLoad::Loaded { end, silent } if offset > *end => *silent = false,
            LogLoad::Loading { land, held, again, .. } => {
                if held.len() < VIEW_CAP {
                    held.push_back((offset, record.clone()));
                } else if matches!(land, Land::Record(_)) {
                    *again = true;
                } else {
                    drop(held.pop_front());
                    held.push_back((offset, record.clone()));
                }
                if !matches!(land, Land::Stay(end) if offset > *end) {
                    return;
                }
            }
            LogLoad::Failed { land: Land::Stay(end), .. } if offset > *end => {}
            LogLoad::Loaded { .. } | LogLoad::Cut | LogLoad::Failed { .. } => return,
        }
        if log.jumped && still && self.view.len() >= VIEW_CAP {
            log.load = LogLoad::Cut;
            return;
        }
        // `scroll` and `cursor` count rows from the bottom, so while scrolled up, or
        // with the cursor off the last line, they grow by the rows this record adds to
        // `rows()` (0 when filtered out, one fewer when it takes over the metadata row
        // of the record above) to keep the visible lines and the cursor's line still.
        let width = self.logs_width();
        let rows_before = still.then(|| self.rows(width).len());
        self.view.push(Some(record));
        if let Some(before) = rows_before {
            let added = self.rows(width).len().saturating_sub(before);
            self.scroll = self.scroll.saturating_add(added);
            self.cursor = self.cursor.saturating_add(added);
        }
        let excess = self.view.len().saturating_sub(VIEW_CAP);
        if excess > 0 {
            drop(self.view.drain(..excess));
            self.expanded.fold_rows();
            if let Some((_, covered)) = &mut self.rows_built {
                let gone = self.rows_cache.partition_point(|(_, i)| *i < excess);
                drop(self.rows_cache.drain(..gone));
                for (_, i) in &mut self.rows_cache {
                    *i = i.saturating_sub(excess);
                }
                *covered = covered.saturating_sub(excess);
            }
        }
    }

    /// Since when each load and action that is out has been, except of a log whose lines are on
    /// show.
    pub(super) fn loads(&self) -> impl Iterator<Item = Instant> {
        let history = match &self.history_load {
            HistoryLoad::Loading { since, .. } => Some(*since),
            HistoryLoad::Done | HistoryLoad::Failed(_) => None,
        };
        let report = self.report_data.iter().map(|(_, results)| results);
        let tests = report.chain(self.results.values().map(|(_, results)| results));
        let waits = self.lines_wait().into_iter();
        let actions = self.actions.iter().map(|action| action.since);
        waits
            .chain(history)
            .chain(actions)
            .chain(tests.filter_map(|results| match results {
                Results::Loading { since, .. } => Some(*since),
                Results::Loaded(_) | Results::Failed { .. } => None,
            }))
    }

    /// Clears the lines on show once their log has been loading for `LOADING_AFTER`, so that no key
    /// acts on another log's, and applies a status that waited for `STATUS_WAITS`. Whether that
    /// did, or a load got that old since the pane was `drawn`.
    pub(super) fn settle_loads(&mut self, drawn: Instant) -> bool {
        if self.lines_wait().is_some_and(|since| since.elapsed() >= LOADING_AFTER)
            && !self.view.is_empty()
        {
            self.clear_lines();
        }
        if let HistoryLoad::Loading { status, .. } = &mut self.history_load
            && let Some((_, late)) = status.take_if(|(since, _)| since.elapsed() >= STATUS_WAITS)
        {
            self.apply_alone(&late);
            return true;
        }
        self.loads().any(|since| {
            since.elapsed() >= LOADING_AFTER
                && drawn.saturating_duration_since(since) < LOADING_AFTER
        })
    }

    /// Sends `method` to the daemon in the background; its answer comes as an `answer_event`.
    pub(super) fn ask(&self, method: &'static str, params: Value, about: Value) {
        #[cfg(test)]
        crate::no_daemon_in_tests(method);
        let tx = self.tx.clone();
        drop(thread::spawn(move || {
            drop(tx.send(answer_event(method, about, request_with(method, params, false))));
        }));
    }

    /// Asks for the history, or, while a request is out, for one more after it.
    pub(super) fn load_history(&mut self) {
        if let HistoryLoad::Loading { again, .. } = &mut self.history_load {
            *again = true;
            return;
        }
        self.ask("history", json!({}), json!({}));
        self.history_load = HistoryLoad::Loading {
            since: Instant::now(),
            again: false,
            status: None,
        };
    }

    /// `on_event` for the answer to `load_history`: the new history, then the status that waited.
    pub(super) fn on_history(&mut self, frame: &Value) {
        let HistoryLoad::Loading { again, status: waited, .. } = &mut self.history_load else {
            return;
        };
        let (once_more, waiting) = (*again, waited.take());
        if let Some(failure) = failure_of(frame) {
            self.msg = format!("recent runs not loaded: {}", failure.why);
            self.history_load = HistoryLoad::Failed(failure);
            if let Some((_, newest)) = waiting {
                return self.apply_alone(&newest);
            }
        } else {
            let runs = frame.at("data").at("runs").as_array().cloned().unwrap_or_default();
            let before = mem::replace(&mut self.history, runs);
            self.history_load = HistoryLoad::Done;
            if once_more {
                // The next answer has the runs that this one may lack: see `apply_alone`.
                self.keep_runs(before);
                self.load_history();
                if let HistoryLoad::Loading { status, .. } = &mut self.history_load
                    && waiting.is_some()
                {
                    *status = waiting;
                    return;
                }
            }
            if let Some((_, newest)) = waiting {
                return self.apply_status(&newest);
            }
        }
        self.rebuild_items();
        self.refresh_tests();
        self.refresh_problems();
        if !self.status.is_null() {
            self.sync();
        }
    }

    /// Applies a status without the history with the runs that left it, also while the daemon was
    /// gone. They stay as last seen, and as stopped if they looked live, since only a stop or a
    /// rerun drops a live run: in neither, the picked one would be unpicked. When such a run ended,
    /// only the history knows.
    fn apply_alone(&mut self, frame: &Value) {
        let mut left = self.last_status()["processes"].as_array().cloned().unwrap_or_default();
        let now = frame.at("data")["processes"].as_array();
        left.retain(|proc| !now.is_some_and(|all| all.iter().any(|its| its["id"] == proc["id"])));
        for proc in left.iter_mut().filter(|proc| proc["ended_at"].is_null()) {
            *proc.at_mut("state") = "stopped".into();
            *proc.at_mut("ended_at") = "unknown".into();
        }
        self.keep_runs(left);
        self.apply_status(frame);
    }

    fn keep_runs(&mut self, mut runs: Vec<Value>) {
        let known: HashSet<&str> = self.history.iter().map(|run| text(&run["id"])).collect();
        runs.retain(|run| !known.contains(text(&run["id"])));
        self.history.append(&mut runs);
    }
}
