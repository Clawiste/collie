use super::fmt::{SEP, text};
use super::loads::answer_event;
use super::{App, Item, LOADING_AFTER, Prompt, RunSel};
use crate::daemon::{At as _, who};
use crate::{holder, request_with, send_with};
use anyhow::{Context as _, Error, Result, anyhow, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::env;
use std::io;
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// A request that a key made, other than a run, which the daemon hasn't answered yet.
pub(super) struct Action {
    /// What its answer is found by.
    pub(super) ask: u64,
    pub(super) method: &'static str,
    /// Of a stop, `id` is the run it is for, when that is known.
    pub(super) params: Value,
    /// What the bottom line says until the answer: "stopping web".
    pub(super) doing: String,
    /// What it says then: "stopped web". Of a `sim.set` only the start; the answer has the rest.
    pub(super) done: String,
    pub(super) since: Instant,
    /// Whether a run of its target was asked for after it. Of a stop: only then is another stop no
    /// repeat, and until then another run isn't one.
    pub(super) run_since: bool,
}

impl Action {
    pub(super) fn asks(&self, method: &str, it: &Item) -> bool {
        self.method == method
            && text(self.params.at("target")) == it.name
            && text(self.params.at("cwd")) == it.dir.to_string_lossy()
    }
}

/// When a request went out on the connection that answers it; None: it still has to be sent, or
/// sent again.
type SentAt = Mutex<Option<Instant>>;

fn lock(sent_at: &SentAt) -> MutexGuard<'_, Option<Instant>> {
    sent_at.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_unsent(sent_at: &SentAt) -> bool {
    lock(sent_at).is_none()
}

/// How long a request goes before the next one without an answer.
const PATIENCE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(20);

/// A run or action that goes before the next one. Its `sent_at` is gone once it is answered.
#[derive(Clone)]
pub(super) struct Turn {
    is_run: bool,
    sent_at: Weak<SentAt>,
}

impl Turn {
    /// Whether the next one may go: this one is answered, or waited for long enough. A run only has
    /// to be sent, since an update may hold it for minutes.
    fn is_over(&self) -> bool {
        self.sent_at.upgrade().is_none_or(|sent_at| {
            lock(&sent_at).is_some_and(|at| self.is_run || at.elapsed() >= PATIENCE)
        })
    }

    /// Whether the next one, sent or tried at `first` and then refused by a daemon that moves to
    /// another build, may be sent again. That daemon refused this one too if it isn't answered, so
    /// it was sent again only if that was after `first`.
    fn is_settled_since(&self, first: Instant) -> bool {
        self.sent_at
            .upgrade()
            .is_none_or(|sent_at| lock(&sent_at).is_some_and(|at| at > first))
    }
}

/// What the daemon gets for an `Action`'s params: a stop names its run, where that is known, in
/// place of the target, which may have a newer run by the time it arrives.
fn wire_params(method: &str, params: &Value) -> Value {
    let mut sent = params.clone();
    if method == "stop" && params.at("id").is_string() {
        *sent.at_mut("target") = params.at("id").clone();
    }
    sent
}

/// What `ask` returns, or an error when it panics: without an event for it, its request would count
/// as unanswered for good.
fn caught<T>(ask: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(ask))
        .unwrap_or_else(|_| Err(anyhow!("a bug in collie ended the request")))
}

impl App {
    /// `act`'s `Run` or `Take` of `it`: sent and answered in the background, since a daemon that
    /// hangs doesn't read it and an update may hold it for long.
    pub(super) fn run_target(&mut self, it: Item, only: Vec<String>, take: bool) {
        self.prompt = None;
        // `run` goes by name, so it would restart the target's live run. `Take` is the answer to a
        // question about that very run.
        if !take && self.hides_live_run(&it) {
            self.msg = format!("this run of {} has ended: a newer one is live", it.name);
            return;
        }
        let env: HashMap<_, _> = env::vars().collect();
        let stopped =
            self.actions.iter().any(|action| action.asks("stop", &it) && !action.run_since);
        if !stopped && self.starting.iter().any(|(other, _)| *other == it) {
            return;
        }
        let params = json!({"env": env, "take": take, "only": only, "target": it.name,
            "cwd": it.dir.to_string_lossy()});
        let about = json!({"name": it.name, "dir": it.dir.to_string_lossy(), "only": only,
            "from": self.picked_of(&it)});
        for action in &mut self.actions {
            action.run_since |= action.asks("stop", &it);
        }
        #[cfg(test)]
        crate::no_daemon_in_tests("run");
        self.starting.push((it, only));
        self.in_turn("run", params, "ran", about);
    }

    /// Sends `method` in the background once each `Turn` before it is over. Its answer comes as
    /// `event`, with what is in `about`.
    fn in_turn(
        &mut self,
        method: &'static str,
        params: Value,
        event: &'static str,
        mut about: Value,
    ) {
        self.sending.retain(|turn| turn.sent_at.strong_count() > 0);
        let (tx, before) = (self.tx.clone(), self.sending.clone());
        let waits = self.status.is_null() || !before.iter().all(Turn::is_over);
        // A daemon started meanwhile may have given a dib's number to another one.
        let numbered_by =
            (waits && method.starts_with("lease.")).then(|| self.last_status().at("pid").clone());
        let sent_at: Arc<SentAt> = Arc::default();
        let turn = Turn {
            is_run: method == "run",
            sent_at: Arc::downgrade(&sent_at),
        };
        *about.at_mut("unsent") = true.into();
        let not_asked = about.clone();
        let ask = move || {
            while !before.iter().all(Turn::is_over) {
                thread::sleep(POLL);
            }
            let (noted, tried) = (Arc::clone(&sent_at), Instant::now());
            let on_sent = move |out: bool| {
                let now = Instant::now();
                let sent = mem::replace(&mut *lock(&noted), out.then_some(now));
                let first = sent.unwrap_or(tried);
                let goes_first = |earlier: &Turn| !earlier.is_settled_since(first);
                while !out && before.iter().any(goes_first) && now.elapsed() < PATIENCE {
                    thread::sleep(POLL);
                }
            };
            let unsent = |err: Error| {
                if err.is::<io::Error>() {
                    anyhow!("the daemon stopped before this was sent")
                } else {
                    err
                }
            };
            let answer = caught(|| {
                if let Some(pid) = numbered_by {
                    let status = request_with("status", json!({}), false).map_err(unsent)?;
                    ensure!(
                        *status.at("pid") == pid,
                        "not sent, since the daemon was restarted; pick the dib again"
                    );
                }
                let mut frames = send_with(method, params, false, None, on_sent).map_err(unsent)?;
                let frame = frames.next().context("daemon closed the connection")??;
                Ok(frame.at("result").clone())
            });
            *about.at_mut("unsent") = is_unsent(&sent_at).into();
            drop(tx.send(answer_event(event, about, answer)));
        };
        if let Err(err) = thread::Builder::new().spawn(ask) {
            let why = Err(anyhow!("no thread could be started for it: {err}"));
            drop(self.tx.send(answer_event(event, not_asked, why)));
            return;
        }
        self.sending.push(turn);
    }

    /// Sends `method` in its turn; `on_acted` gets its answer. The same request again, while the
    /// first is on its way, is ignored. `doing` and `done` are the bottom line's words for it.
    pub(super) fn send_action(
        &mut self,
        method: &'static str,
        params: Value,
        doing: String,
        done: String,
    ) {
        let of = |asked: &Value| ["target", "cwd", "id"].map(|key| asked.at(key).clone());
        let alike = |action: &&Action| action.method == method && of(&action.params) == of(&params);
        if let Some(newest) = self.actions.iter().rfind(alike)
            && newest.params == params
            && !newest.run_since
        {
            return;
        }
        #[cfg(test)]
        crate::no_daemon_in_tests(method);
        let ask = self.actions.last().map_or(0, |action| action.ask.wrapping_add(1));
        let sent = wire_params(method, &params);
        self.actions.push(Action {
            ask,
            method,
            params,
            doing,
            done,
            since: Instant::now(),
            run_since: false,
        });
        self.in_turn(method, sent, "acted", json!({"ask": ask}));
    }

    /// For a pane that is closing: waits at most 6 s until what was asked for is sent, and says
    /// what won't happen and what failed. `rx` has the answers that came since the last event.
    pub(super) fn lost_by_quitting(&mut self, rx: &mpsc::Receiver<Value>) -> Vec<String> {
        let asked = mem::take(&mut self.sending);
        let any = |waits: fn(&SentAt) -> bool| {
            asked
                .iter()
                .filter_map(|turn| turn.sent_at.upgrade())
                .any(|sent_at| waits(&sent_at))
        };
        let quit = Instant::now();
        // A daemon that is moving to another build refuses at once what it was just sent, which is
        // then sent again.
        let settling =
            |sent_at: &SentAt| lock(sent_at).is_none_or(|at| at.elapsed() < Duration::from_secs(1));
        while any(settling) && quit.elapsed() < Duration::from_secs(6) {
            thread::sleep(POLL);
        }
        let late = any(is_unsent);
        let mut unsent = late;
        for frame in rx.try_iter() {
            let failed = self.failed.len();
            match frame.at("event").as_str() {
                Some("ran") => {
                    self.on_ran(&frame);
                    if frame.at("code") == "held" {
                        let (name, err) = (text(frame.at("name")), text(frame.at("error")));
                        self.failed.push((format!("starting {name}: {err}"), None));
                    }
                }
                Some("acted") => self.on_acted(&frame),
                Some("status") => self.status = frame.at("data").clone(),
                Some("gone") => self.status = Value::Null,
                _ => {}
            }
            if frame.at("unsent") == true {
                unsent = true;
                self.failed.truncate(failed);
            }
        }
        let in_time = if late { " in time" } else { "" };
        let not_sent =
            unsent.then(|| format!("something you asked for was not sent{in_time}; do it again"));
        let held = self.held_runs();
        let cancelled = held.map(|runs| format!("{runs}, which quitting cancels; run it again"));
        let failed = mem::take(&mut self.failed).into_iter().map(|(why, _)| why);
        not_sent.into_iter().chain(cancelled).chain(failed).collect()
    }

    /// What has been on its way to the daemon for `LOADING_AFTER`, as the bottom line says it.
    pub(super) fn slow_actions(&self) -> Option<String> {
        let slow = self.actions.iter().filter(|action| action.since.elapsed() >= LOADING_AFTER);
        let doing: Vec<&str> = slow.map(|action| &*action.doing).collect();
        (!doing.is_empty()).then(|| format!("{}\u{2026}", doing.join(", ")))
    }

    /// `on_event` for the answer to one of `actions`, which needn't be the oldest.
    pub(super) fn on_acted(&mut self, frame: &Value) {
        let mut actions = self.actions.iter();
        let Some(at) = actions.position(|action| *frame.at("ask") == action.ask) else {
            return;
        };
        let action = self.actions.remove(at);
        if let Some(err) = frame.at("error").as_str() {
            let why = if frame.at("code") == "unknown_method" && action.method == "pin.set" {
                // The bottom line cuts it at its end, after its warning of an older daemon.
                "restart it to pin: stops every process it runs (`collie daemon stop`)".into()
            } else {
                format!("{}: {err}", action.doing)
            };
            self.failed.push((why, None));
            return;
        }
        let Action { method, params, done, .. } = action;
        let it = Item {
            name: text(params.at("target")).into(),
            dir: text(params.at("cwd")).into(),
            local: true,
        };
        self.msg = match method {
            "sim.set" => {
                let sim = frame.at("data").at("sim").clone();
                let later = self.applies_later(&it);
                let head = match (params.at("head").as_bool(), params.at("slim").as_str()) {
                    (Some(on), _) => format!("{SEP}head {}", if on { "on" } else { "off" }),
                    (_, Some(categories)) => format!("{SEP}slim {categories}"),
                    _ => String::new(),
                };
                let ph = sim.at("physical");
                let to = if ph.is_object() {
                    format!(
                        "{}{SEP}{}{SEP}{}",
                        text(&ph["name"]),
                        text(&ph["model"]),
                        text(&ph["os"])
                    )
                } else {
                    format!("{}{SEP}{}", text(sim.at("device_name")), text(sim.at("runtime_name")))
                };
                drop(self.sim.insert(it.name, sim));
                format!("{done}{to}{head}{later}")
            }
            "pin.set" => {
                // A `targets` event may have brought the new pin before this answer.
                self.pins.retain(|pin| *pin != it);
                if params.at("pinned") == true {
                    self.pins.push(it);
                }
                self.rebuild_items();
                done
            }
            "lease.release" => {
                if matches!(self.run_sel, RunSel::Dib(id) if *params.at("id") == id) {
                    self.run_sel = RunSel::Shown;
                }
                done
            }
            _ => done,
        };
    }

    /// The runs an update holds, as the bottom line says it; None: it holds none.
    pub(super) fn held_runs(&self) -> Option<String> {
        let update = self.status.at("update");
        if self.starting.is_empty() || update.at("holds_runs") != true {
            return None;
        }
        // Those asked for before it held any are being started, and it waits for them.
        let mine = |work: &&Value| {
            work.at("id").is_null()
                && work.at("target") == "run"
                && work.at("holder") == holder().as_str()
        };
        let started = update.at("for").as_array().into_iter().flatten().filter(mine).count();
        let held = self.starting.iter().skip(started).map(|(it, _)| it.name.as_str());
        let names: Vec<&str> = held.collect();
        let verb = if names.len() == 1 { "waits" } else { "wait" };
        (!names.is_empty())
            .then(|| format!("{} {verb} for a collie daemon update", names.join(", ")))
    }

    /// `on_event` for what became of a `run_target`.
    pub(super) fn on_ran(&mut self, frame: &Value) {
        let (name, dir) = (text(frame.at("name")), text(frame.at("dir")));
        let mut starting = self.starting.iter();
        let Some(at) = starting.position(|(it, only)| {
            it.name == name && it.dir.to_string_lossy() == dir && json!(only) == *frame.at("only")
        }) else {
            return;
        };
        let (it, only) = self.starting.remove(at);
        if frame.at("code") == "held" {
            let by = self
                .proc_of(&it)
                .map_or(String::new(), |proc| who(text(&proc["holder"]), proc["agent"].as_str()));
            self.asked.push(Prompt::Take(it, by, only));
            return;
        }
        if let Some(err) = frame.at("error").as_str() {
            self.failed.push((format!("starting {name}: {err}"), None));
            return;
        }
        let what = if only.is_empty() {
            String::new()
        } else {
            format!(" ({} of its tests)", only.len())
        };
        if self.marks.len() == only.len()
            && self
                .marks
                .iter()
                .all(|mark| only.iter().any(|id| *mark == format!("{name}\t{id}")))
        {
            self.marks.clear();
        }
        self.msg = format!("started {name}{what}");
        // Unpicked rather than picking the new id: `status` may not have it yet, and
        // `rebuild_items` drops a picked run it can't find.
        if let Some(from) = frame.at("from").as_str()
            && self.run.as_deref() == Some(from)
        {
            (self.sel, self.run) = (Some(it), None);
            self.sync();
        }
    }

    /// `act`'s `Stop` of `it`, unless the run on show is one that ended.
    pub(super) fn stop_target(&mut self, it: &Item) {
        let shown = self.shown();
        if shown.is_some_and(|proc| !proc["ended_at"].is_null()) {
            self.msg = format!("this run of {} has ended", it.name);
            return;
        }
        let covers = |action: &Action| {
            action.asks("stop", it) && !action.run_since && action.params.at("id").is_null()
        };
        if self.actions.iter().any(covers) {
            return;
        }
        // The id of a run that is being started isn't known yet.
        let starts = self.starting.iter().any(|(other, _)| other == it);
        let id = shown.filter(|_| !starts).map(|proc| proc["id"].clone());
        let (doing, done) = (format!("stopping {}", it.name), format!("stopped {}", it.name));
        self.send_action("stop", Self::params_of(it, json!({"id": id})), doing, done);
    }
}

#[cfg(test)]
mod tests {
    use super::super::recent_tests::drawn;
    use super::super::testkit::{action, asked, asks};
    use super::super::{Act, HistoryLoad, Input};
    use super::*;
    use ratatui_core::backend::TestBackend;
    use ratatui_core::terminal::Terminal;
    use ratatui_crossterm::crossterm::event::KeyCode;
    use std::process::Command;

    fn item(name: &str) -> Item {
        Item {
            name: name.into(),
            dir: "/w".into(),
            local: true,
        }
    }

    #[test]
    fn an_answer_changes_only_what_it_was_asked_about() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.sel = Some(item("web"));
        let about = |rest: Value| App::params_of(&item("api"), rest);
        app.actions = vec![
            action(1, "lease.release", json!({"id": 1_i32}), Duration::ZERO),
            action(2, "pin.set", about(json!({"pinned": true})), Duration::ZERO),
            action(3, "sim.set", about(json!({"head": true})), Duration::ZERO),
            action(4, "lease.release", json!({"id": 2_i32}), Duration::ZERO),
        ];
        app.run_sel = RunSel::Dib(2);
        let answer = |ask: u64, data: Value| json!({"event": "acted", "ask": ask, "data": data});
        app.on_event(&answer(1, json!({})));
        assert!(matches!(app.run_sel, RunSel::Dib(2)), "another dib was released");
        app.on_event(&answer(2, json!({})));
        assert!(app.pins == [item("api")], "api is pinned, not web, which is on show");
        app.on_event(&answer(3, json!({"sim": {"device_name": "iPhone 17"}})));
        assert!(app.sim.contains_key("api") && !app.sim.contains_key("web"), "{}", app.msg);
        assert!(!app.msg.contains("r to restart"), "`r` is about web: {}", app.msg);
        app.on_event(&answer(4, json!({})));
        assert!(matches!(app.run_sel, RunSel::Shown), "the selected dib was released");
        assert!(app.sel == Some(item("web")), "web stays on show");
    }

    #[test]
    fn a_failed_action_is_still_said_after_the_next_answer() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.actions = [(1, "stop"), (2, "lease.renew")]
            .map(|(ask, method)| action(ask, method, json!({}), Duration::ZERO))
            .into();
        app.on_event(&json!({"event": "acted", "ask": 1_i32, "error": "no such target"}));
        app.on_event(&json!({"event": "acted", "ask": 2_i32, "data": {}}));
        let failed: Vec<&str> = app.failed.iter().map(|(why, _)| &**why).collect();
        assert_eq!(failed, ["stop going: no such target"], "it names what failed");
        assert_eq!(app.msg, "lease.renew done", "the next one went on");
    }

    #[test]
    fn an_answer_that_comes_before_an_older_actions_leaves_that_one_on_its_way() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.actions = [(1, "stop"), (2, "lease.renew")]
            .map(|(ask, method)| action(ask, method, json!({}), PATIENCE))
            .into();
        app.on_event(&json!({"event": "acted", "ask": 2_i32, "data": {}}));
        assert_eq!(app.msg, "lease.renew done");
        assert_eq!(app.slow_actions().unwrap(), "stop going\u{2026}");
        app.on_event(&json!({"event": "acted", "ask": 1_i32, "data": {}}));
        assert_eq!(app.msg, "stop done", "its late answer is taken");
        assert!(app.actions.is_empty(), "nothing is on its way");
    }

    #[test]
    fn the_next_one_waits_for_an_answer_for_30_s_but_for_a_run_only_until_it_is_sent() {
        for (is_run, sent, over, why) in [
            (false, None, false, "the action isn't sent yet"),
            (false, Some(25), false, "the action isn't answered yet"),
            (false, Some(31), true, "the action has had no answer for 30 s"),
            (true, None, false, "the run isn't sent yet, or refused"),
            (true, Some(0), true, "the run is sent, and may be held for minutes"),
        ] {
            let at = sent.map(|secs| asked(Duration::from_secs(secs)));
            let sent_at = Arc::new(Mutex::new(at));
            let turn = Turn {
                is_run,
                sent_at: Arc::downgrade(&sent_at),
            };
            assert_eq!(turn.is_over(), over, "{why}");
            drop(sent_at);
            assert!(turn.is_over(), "it is answered, after: {why}");
        }
    }

    #[test]
    fn a_refused_request_lets_the_one_before_it_be_sent_again_first() {
        let first = asked(Duration::from_secs(2));
        for (secs, settled, why) in [
            (Some(3), false, "it was sent before, so its refusal wasn't read yet"),
            (None, false, "it was refused, and isn't sent again yet"),
            (Some(1), true, "it was sent again"),
        ] {
            let at = secs.map(|age| asked(Duration::from_secs(age)));
            let sent_at = Arc::new(Mutex::new(at));
            let turn = Turn {
                is_run: true,
                sent_at: Arc::downgrade(&sent_at),
            };
            assert_eq!(turn.is_settled_since(first), settled, "{why}");
            drop(sent_at);
            assert!(turn.is_settled_since(first), "it is answered, after: {why}");
        }
    }

    #[test]
    fn a_stop_waits_for_a_refused_run_though_an_action_between_them_is_answered() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(tx, "/w".into());
        let sent_at: Arc<SentAt> = Arc::default();
        let run = Turn {
            is_run: true,
            sent_at: Arc::downgrade(&sent_at),
        };
        let unanswered: Arc<SentAt> = Arc::new(Mutex::new(Some(Instant::now())));
        let action = Turn {
            is_run: false,
            sent_at: Arc::downgrade(&unanswered),
        };
        app.sending = vec![run, action];
        app.in_turn("stop", json!({}), "acted", json!({"ask": 1_i32}));
        drop(unanswered);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "the run isn't sent again");
        *lock(&sent_at) = Some(Instant::now());
        // Sending panics in a unit test, which is answered too.
        assert!(rx.recv_timeout(Duration::from_secs(20)).is_ok(), "the run is sent again");
    }

    #[test]
    fn a_run_or_action_that_gets_no_thread_fails_and_says_so() {
        let in_its_own_process = "COLLIE_TEST_NO_THREAD";
        if env::var_os(in_its_own_process).is_none() {
            let name = "tui::sends::tests::a_run_or_action_that_gets_no_thread_fails_and_says_so";
            // Room for a few dozen stacks. macOS 27.0 ignores `ulimit -v` but takes stacks of 4 TB,
            // of which an address space holds no more; Linux 7.0 refuses one larger than the
            // memory. With a heap per thread, glibc 2.36 gives room back after a spawn has failed.
            let stack = if cfg!(target_os = "macos") {
                "4398046511104"
            } else {
                "67108864"
            };
            let output = Command::new("sh")
                .args(["-c", "ulimit -v 4000000 2>/dev/null; exec \"$0\" \"$@\""])
                .arg(env::current_exe().unwrap())
                .args(["--exact", name, "--test-threads=1"])
                .env(in_its_own_process, "1")
                .env("RUST_MIN_STACK", stack)
                .env("MALLOC_ARENA_MAX", "1")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(tx, "/w".into());
        let idle = || thread::sleep(Duration::from_secs(600));
        while thread::Builder::new().spawn(idle).is_ok() {}
        app.starting.push((item("api"), vec![]));
        app.in_turn("run", json!({}), "ran", json!({"name": "api", "dir": "/w", "only": []}));
        app.on_event(&rx.try_recv().unwrap());
        assert!(app.starting.is_empty(), "api isn't starting");
        let (why, _) = app.failed.remove(0);
        assert!(why.starts_with("starting api: no thread could be started for it: "), "{why}");
        app.actions.push(action(1, "stop", json!({}), Duration::ZERO));
        app.in_turn("stop", json!({}), "acted", json!({"ask": 1_i32}));
        app.on_event(&rx.try_recv().unwrap());
        assert!(app.actions.is_empty(), "the stop isn't on its way");
        assert!(
            app.failed[0].0.starts_with("stop going: no thread could"),
            "{}",
            app.failed[0].0
        );
    }

    #[test]
    fn a_stop_names_the_run_it_is_for() {
        let params = App::params_of(&item("api"), json!({"id": "api-1"}));
        assert_eq!(wire_params("stop", &params).at("target"), "api-1", "not a newer one of api");
        let unknown = App::params_of(&item("api"), json!({"id": null}));
        assert_eq!(wire_params("stop", &unknown).at("target"), "api", "its id isn't known yet");

        let stops = |out: Value, starts: bool| {
            let mut app = App::new(mpsc::channel().0, "/w".into());
            app.sel = Some(item("api"));
            app.status = json!({"processes": [{"id": "api-2", "target": "api", "dir": "/w"}]});
            app.actions
                .push(action(1, "stop", App::params_of(&item("api"), out), Duration::ZERO));
            if starts {
                app.starting.push((item("api"), vec![]));
                app.actions[0].run_since = true;
            }
            asks(&mut app, "stop", |pane| pane.stop_target(&item("api")))
        };
        assert!(!stops(json!({"id": "api-2"}), false), "the same run's stop is out");
        assert!(stops(json!({"id": "api-1"}), false), "only an older run's stop is out");
        assert!(!stops(json!({"id": null}), false), "a stop of whatever runs is out");
        assert!(stops(json!({"id": "api-2"}), true), "another run was asked for since");
    }

    #[test]
    fn an_action_is_said_to_be_on_its_way_only_when_that_takes_a_while() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.actions = vec![
            action(1, "stop", json!({}), Duration::from_secs(5)),
            action(2, "lease.renew", json!({}), Duration::from_millis(50)),
        ];
        assert_eq!(app.slow_actions().unwrap(), "stop going\u{2026}");
        drop(app.actions.remove(0));
        assert_eq!(app.slow_actions(), None, "most answers come at once");
    }

    #[test]
    fn only_the_same_key_again_is_ignored_while_its_action_is_on_its_way() {
        let (stop, head) = ("stop", "sim.set");
        let about = |rest: Value| App::params_of(&item("api"), rest);
        let sends = |app: &mut App, method: &'static str, params: Value| {
            asks(app, method, |pane| {
                pane.send_action(method, params, String::new(), String::new());
            })
        };
        let mut app = App::new(mpsc::channel().0, "/w".into());
        assert!(sends(&mut app, stop, about(json!({}))), "nothing is on its way");
        app.actions = vec![
            action(1, stop, about(json!({})), Duration::ZERO),
            action(2, head, about(json!({"head": true})), Duration::ZERO),
        ];
        assert!(!sends(&mut app, stop, about(json!({}))), "the same stop");
        assert!(sends(&mut app, stop, App::params_of(&item("web"), json!({}))), "another target");
        assert!(!sends(&mut app, head, about(json!({"head": true}))), "the same choice");
        assert!(sends(&mut app, head, about(json!({"head": false}))), "another choice");
        app.actions.push(action(3, head, about(json!({"head": false})), Duration::ZERO));
        assert!(sends(&mut app, head, about(json!({"head": true}))), "on again, after off");
    }

    #[test]
    fn a_run_a_stop_and_a_run_again_are_each_sent_while_none_is_answered() {
        let runs = |app: &mut App, name: &str| {
            asks(app, "run", |pane| pane.run_target(item(name), vec![], false))
        };
        let stops = |app: &mut App| {
            asks(app, "stop", |pane| {
                let params = App::params_of(&item("api"), json!({}));
                pane.send_action("stop", params, String::new(), String::new());
            })
        };
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.starting.push((item("api"), vec![]));
        assert!(!runs(&mut app, "api"), "the same run");
        let stop = App::params_of(&item("api"), json!({}));
        app.actions.push(action(1, "stop", stop, Duration::ZERO));
        assert!(runs(&mut app, "web"), "another target");
        assert!(!stops(&mut app), "the same stop, with no run of api since");
        assert!(runs(&mut app, "api"), "a run after the stop");
        assert!(!runs(&mut app, "api"), "that run again");
        assert!(stops(&mut app), "a stop of the run asked for since");
    }

    #[test]
    fn an_answer_ends_the_run_with_its_tests_when_two_of_a_target_are_out() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.starting = vec![(item("api"), vec!["one".into()]), (item("api"), vec![])];
        app.on_ran(&json!({"event": "ran", "name": "api", "dir": "/w", "only": []}));
        assert!(app.starting == [(item("api"), vec!["one".into()])], "`one` is still out");
    }

    #[test]
    fn a_request_that_panics_is_answered_with_an_error() {
        assert!(
            caught(|| -> Result<()> { panic!("a bug") }).is_err(),
            "it isn't left unanswered"
        );
    }

    #[test]
    fn quitting_says_what_failed_since_the_last_draw() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(tx.clone(), "/w".into());
        app.actions = vec![action(1, "stop", json!({}), Duration::ZERO)];
        app.starting.push((item("api"), vec![]));
        app.failed.push(("pinning web: no answer".into(), None));
        for frame in [
            json!({"event": "acted", "ask": 1_i32, "error": "nothing to stop"}),
            json!({"event": "ran", "name": "api", "dir": "/w", "only": [], "code": "failed",
                "error": "no such target"}),
        ] {
            tx.send(frame).unwrap();
        }
        assert_eq!(
            app.lost_by_quitting(&rx),
            [
                "pinning web: no answer",
                "stop going: nothing to stop",
                "starting api: no such target"
            ]
        );
    }

    #[test]
    fn quitting_says_a_run_is_cancelled_only_by_what_the_daemon_said_last() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(tx.clone(), "/w".into());
        let held = json!({"update": {"holds_runs": true, "for": []}});
        app.starting.push((item("api"), vec![]));
        tx.send(json!({"event": "status", "data": held})).unwrap();
        let cancelled =
            "api waits for a collie daemon update, which quitting cancels; run it again";
        assert_eq!(app.lost_by_quitting(&rx), [cancelled]);
        tx.send(json!({"event": "gone"})).unwrap();
        assert!(app.lost_by_quitting(&rx).is_empty(), "the update went through");
    }

    #[test]
    fn quitting_says_that_a_run_is_held_by_another() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(tx.clone(), "/w".into());
        app.starting.push((item("api"), vec![]));
        tx.send(json!({"event": "ran", "name": "api", "dir": "/w", "only": [], "code": "held",
            "error": "api is held by t:p2"}))
            .unwrap();
        assert_eq!(app.lost_by_quitting(&rx), ["starting api: api is held by t:p2"]);
    }

    #[test]
    fn why_a_run_did_not_start_stays_when_the_recent_runs_do_not_load() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.status = json!({"processes": [], "leases": []});
        app.starting.push((item("api"), vec![]));
        app.history_load = HistoryLoad::Loading {
            since: Instant::now(),
            again: false,
            status: None,
        };
        app.on_event(&json!({"event": "ran", "name": "api", "dir": "/w", "only": [],
            "error": "the daemon stopped before this was sent"}));
        app.on_event(&json!({"event": "history", "error": "No such file or directory"}));
        let rows = drawn(&mut app, (160, 20));
        for words in [
            "starting api: the daemon stopped before this was sent",
            "recent runs not loaded: No such file or directory",
        ] {
            assert!(rows.last().unwrap().contains(words), "{words}: {rows:#?}");
        }
    }

    #[test]
    fn a_failure_counts_its_time_from_when_it_first_shows() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.failed.push(("stopping web: no answer".into(), None));
        app.prompt = Some(Prompt::Take(item("api"), String::new(), vec![]));
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        _ = terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.failed[0].1.is_none(), "the question hides it");
        app.prompt = None;
        _ = terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.failed[0].1.is_some(), "it shows now");
        app.failed[0].1 = Some(asked(Duration::from_secs(5)));
        _ = terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.failed.is_empty(), "it showed for long enough");
    }

    #[test]
    fn a_run_someone_else_holds_asks_to_take_it_over_with_the_same_tests() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let it = Item {
            name: "tests".into(),
            dir: "/w".into(),
            local: true,
        };
        app.starting.push((it, vec!["one".into()]));
        app.on_ran(&json!({"event": "ran", "name": "tests", "dir": "/w", "only": ["one"],
            "code": "held", "error": "tests is held by t:p2"}));
        app.settle_msg(String::new());
        assert!(
            matches!(&app.prompt, Some(Prompt::Take(_, _, only)) if *only == ["one"]),
            "{}",
            app.msg
        );
        assert!(app.starting.is_empty(), "it can be started again");
    }

    #[test]
    fn a_started_run_clears_its_own_marks_whatever_is_selected() {
        let item = |name: &str| Item {
            name: name.into(),
            dir: "/w".into(),
            local: true,
        };
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.sel = Some(item("web-tests"));
        for (marked, sent, left) in [
            (&["api-tests\tone"][..], &["one"][..], 0),
            (&["web-tests\tone"], &["one"], 1),
            (&["api-tests\tone", "api-tests\ttwo"], &["one", "one"], 2),
        ] {
            app.marks = marked.iter().map(|&mark| mark.to_owned()).collect();
            app.starting
                .push((item("api-tests"), sent.iter().map(|&id| id.to_owned()).collect()));
            app.on_ran(&json!({"event": "ran", "name": "api-tests", "dir": "/w", "only": sent}));
            assert_eq!(app.marks.len(), left, "{marked:?}: api-tests was started with {sent:?}");
        }
    }

    #[test]
    fn a_take_over_question_waits_until_nothing_else_is_open() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let held = |pane: &mut App| {
            let it = Item {
                name: "dev".into(),
                dir: "/w".into(),
                local: true,
            };
            pane.starting.push((it, vec![]));
            pane.on_ran(&json!({"event": "ran", "name": "dev", "dir": "/w", "only": [],
                "code": "held"}));
            pane.settle_msg(String::new());
        };
        let take =
            |pane: &App| matches!(&pane.prompt, Some(Prompt::Take(it, ..)) if it.name == "dev");
        app.act(Act::Edit(Input::Search));
        held(&mut app);
        assert!(app.prompt.is_none() && app.input == Some(Input::Search), "still typing");
        _ = app.key(KeyCode::Esc);
        app.settle_msg(String::new());
        assert!(take(&app), "asked once the search is closed");
        _ = app.key(KeyCode::Char('n'));
        app.settle_msg(String::new());
        assert!(app.prompt.is_none(), "asked once");

        let api = Item {
            name: "api".into(),
            dir: "/w".into(),
            local: true,
        };
        app.prompt = Some(Prompt::Take(api, String::new(), vec![]));
        held(&mut app);
        assert!(app.prompt.is_some() && !take(&app), "the other question stays");
        _ = app.key(KeyCode::Esc);
        app.settle_msg(String::new());
        assert!(take(&app), "asked after the other question");
    }

    #[test]
    fn a_run_is_said_to_wait_while_an_update_holds_it() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let press = |pane: &mut App, name: &str| {
            let it = Item {
                name: name.into(),
                dir: "/w".into(),
                local: true,
            };
            pane.starting.push((it, vec![]));
        };
        let update =
            |holds: bool, work: Value| json!({"update": {"holds_runs": holds, "for": [work]}});
        let test = json!({"id": "t1", "target": "test", "holder": holder()});
        app.status = update(true, test.clone());
        assert_eq!(app.held_runs(), None, "nothing was asked for");
        press(&mut app, "dev");
        assert_eq!(app.held_runs().unwrap(), "dev waits for a collie daemon update");
        press(&mut app, "api");
        assert_eq!(app.held_runs().unwrap(), "dev, api wait for a collie daemon update");
        app.status = update(false, test);
        assert_eq!(app.held_runs(), None, "new runs start as normal");
        app.status = json!({});
        assert_eq!(app.held_runs(), None, "no update waits");

        let run = |by: &str| json!({"id": null, "target": "run", "holder": by});
        app.status = update(true, run(&holder()));
        assert_eq!(
            app.held_runs().unwrap(),
            "api waits for a collie daemon update",
            "the update waits for dev, which is being started"
        );
        app.status = update(true, run("w9:p9"));
        assert_eq!(app.held_runs().unwrap(), "dev, api wait for a collie daemon update");
        app.on_ran(&json!({"event": "ran", "name": "dev", "dir": "/w", "only": []}));
        assert_eq!(app.held_runs().unwrap(), "api waits for a collie daemon update");
    }
}
