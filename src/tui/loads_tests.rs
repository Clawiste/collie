use super::recent_tests::{drawn, shows};
use super::screens::{HEIGHT, check, run, shop, status, with, with_logs};
use super::testkit::{asked, loaded_log, loaded_results, loading_log, loading_results};
use super::{
    App, ContainerTab, Failure, Focus, HistoryLoad, LOADING_AFTER, Land, Log, LogLoad, OnFailure,
    Results, STATUS_WAITS, VIEW_CAP,
};
use crate::daemon::At as _;
use ratatui_crossterm::crossterm::event::KeyCode;
use serde_json::{Value, json};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

const YOUNG: Duration = Duration::from_millis(100);
const OLD: Duration = Duration::from_secs(5);
const WIDE: (u16, u16) = (120, HEIGHT);

/// `shop` with its log on its way, as request 2 of the pane, and its problems too.
fn loading(shown: &str, age: Duration) -> App {
    let mut app = shop(shown);
    app.fetching = true;
    app.log = Some(loading_log(shown, 2, Land::Bottom, age));
    app
}

fn record(line: &str) -> Value {
    json!({"ts": 0_i32, "source": "stdout", "level": "info", "line": line})
}

fn streamed(id: &str, offset: u64, line: &str) -> Value {
    let at = json!({"process": id, "cursor": format!("{id}@{offset}")});
    json!({"event": "log", "data": with(record(line), &at)})
}

fn logs(ask: u64, id: &str, offset: u64, lines: &[&str]) -> Value {
    let records: Vec<Value> = lines.iter().map(|line| record(line)).collect();
    json!({"event": "logs", "ask": ask,
        "data": {"records": records, "cursor": format!("{id}@{offset}")}})
}

fn lines(app: &App) -> Vec<&str> {
    app.view.iter().flatten().map(|shown| &*shown.line).collect()
}

fn failure(why: &str, again: bool) -> Failure {
    Failure { why: why.into(), again }
}

/// Whether `act` asks the daemon for `method`; in a unit test that panics, so `act` ends there.
fn asks(app: &mut App, method: &str, act: impl FnOnce(&mut App)) -> bool {
    catch_unwind(AssertUnwindSafe(|| act(app))).is_err_and(|panicked| {
        panicked
            .downcast_ref::<String>()
            .is_some_and(|said| said.contains(&format!("a unit test sent `{method}`")))
    })
}

/// A log of `count` lines from the record that the person jumped to, as the answer to request 2.
fn jumped(count: usize) -> App {
    let mut app = loading("api1", YOUNG);
    let mut log = loading_log("api1", 2, Land::Record("api1@0".into()), YOUNG);
    log.jumped = true;
    app.log = Some(log);
    let many: Vec<String> = (0..count).map(|nth| format!("line {nth}")).collect();
    app.on_event(&logs(2, "api1", 100, &many.iter().map(|line| &**line).collect::<Vec<_>>()));
    app
}

fn status_without(id: &str) -> Value {
    let mut left = status();
    left.at_mut("processes").as_array_mut().unwrap().retain(|proc| proc["id"] != id);
    json!({"event": "status", "data": left})
}

fn live(app: &App, id: &str) -> bool {
    app.status["processes"]
        .as_array()
        .is_some_and(|all| all.iter().any(|proc| proc["id"] == id))
}

/// `shop` while its history is on its way, with `status_without(left)` received meanwhile.
fn waiting_for_history(shown: &str, left: &str) -> App {
    let mut app = shop(shown);
    app.fetching = true;
    app.history_load = HistoryLoad::Loading {
        since: Instant::now(),
        again: false,
        status: None,
    };
    app.on_event(&status_without(left));
    // The answer below is the one that a request after the status gets.
    if let HistoryLoad::Loading { again, .. } = &mut app.history_load {
        assert!(*again, "a history asked for before the run left may lack it");
        *again = false;
    }
    app
}

fn history_with_lint(app: &App) -> Value {
    let mut runs = app.history.clone();
    let lint = json!({"kind": "exec", "state": "exited", "code": 0_i32});
    runs.push(run("lint1", "lint", 0, 14, &lint));
    json!({"event": "history", "data": {"runs": runs}})
}

#[test]
fn records_around_the_answers_cursor_show_once_and_in_order() {
    let mut app = loading("api1", YOUNG);
    for (offset, line) in [(10, "one"), (20, "two"), (30, "three")] {
        app.on_event(&streamed("api1", offset, line));
    }
    assert!(lines(&app).is_empty(), "records of a log that loads wait for the answer");
    app.on_event(&logs(2, "api1", 20, &["one", "two"]));
    assert_eq!(lines(&app), ["one", "two", "three"], "streamed before the answer");
    for (offset, line) in [(10, "one"), (20, "two"), (40, "four")] {
        app.on_event(&streamed("api1", offset, line));
    }
    assert_eq!(lines(&app), ["one", "two", "three", "four"], "streamed after the answer");
}

#[test]
fn only_the_awaited_answer_becomes_the_log() {
    let mut app = loading("api1", YOUNG);
    app.on_event(&logs(1, "web1", 10, &["of the run shown before"]));
    app.on_event(&logs(1, "api1", 10, &["of the same run, asked for before"]));
    assert!(lines(&app).is_empty(), "an earlier request's answer");
    app.on_event(&json!({"event": "logs", "ask": 1_i32, "code": "not_found", "error": "gone"}));
    app.on_event(&json!({"event": "gone"}));
    app.on_event(&logs(1, "api1", 10, &["from before the daemon went"]));
    assert!(lines(&app).is_empty(), "an earlier request's answer while reconnecting");
    app.on_event(&logs(2, "api1", 20, &["whole"]));
    assert_eq!(lines(&app), ["whole"]);
    app.on_event(&logs(1, "api1", 10, &["late"]));
    assert_eq!(lines(&app), ["whole"], "an earlier request's answer after the awaited one");
}

#[test]
fn an_answer_that_misses_records_shows_and_one_more_request_follows() {
    let lagged = json!({"event": "status", "data": status(), "lagged": true});
    let reconnected = [
        json!({"event": "gone"}),
        json!({"event": "status", "data": status()}),
    ];
    for (shown, frames) in [
        ("api1", vec![lagged.clone(), lagged]),
        ("rust1", reconnected.to_vec()),
    ] {
        let mut app = loading(shown, YOUNG);
        for frame in &frames {
            app.on_event(frame);
        }
        let answer = logs(2, shown, 20, &["one", "two"]);
        assert!(
            asks(&mut app, "logs", |pane| pane.on_event(&answer)),
            "{shown}: the records it missed are asked for"
        );
        assert_eq!(lines(&app), ["one", "two"], "{shown}: the answer shows meanwhile");
    }
}

#[test]
fn a_log_loaded_again_keeps_its_lines_and_goes_on() {
    let refused = json!({"event": "logs", "ask": 3_i32, "code": "unavailable", "error": "hung"});
    let whole = logs(3, "api1", 30, &["one", "two", "three"]);
    for (answer, said) in [(whole, ""), (refused, "log not loaded: hung")] {
        let mut app = loading("api1", YOUNG);
        app.on_event(&logs(2, "api1", 20, &["one", "two"]));
        app.log = Some(loading_log("api1", 3, Land::Stay(20), OLD));
        assert!(!app.settle_loads(asked(OLD)), "nothing to draw");
        app.on_event(&streamed("api1", 20, "two"));
        app.on_event(&streamed("api1", 30, "three"));
        assert_eq!(lines(&app), ["one", "two", "three"], "while it loads");
        let rows = drawn(&mut app, WIDE);
        assert!(shows(&rows, "three") && !shows(&rows, "loading"), "{}", rows.join("\n"));
        app.on_event(&answer);
        assert_eq!((lines(&app), &*app.msg), (vec!["one", "two", "three"], said));
        app.on_event(&streamed("api1", 40, "four"));
        assert_eq!(lines(&app), ["one", "two", "three", "four"], "after the answer: {said}");
    }
}

/// `api1`'s log with the first 100 of the 230 `texts`, scrolled up by `scroll` when it is loaded
/// again with those in `answered`, after a gap and then the last three streamed in. Checks that the
/// lines on screen stay where they are.
fn loaded_again_while_read(texts: &[String], scroll: usize, answered: Range<usize>) -> App {
    let part = |ask: u64, offset: u64, range: Range<usize>| {
        let some: Vec<&str> = texts[range].iter().map(|line| &**line).collect();
        logs(ask, "api1", offset, &some)
    };
    let mut app = loading("api1", YOUNG);
    app.on_event(&part(2, 100, 0..100));
    app.log = Some(loading_log("api1", 3, Land::Stay(100), YOUNG));
    for line in &texts[227..] {
        app.on_event(&streamed("api1", 300, line));
    }
    app.scroll = scroll;
    let before = drawn(&mut app, WIDE);
    app.on_event(&part(3, 300, answered));
    let after = drawn(&mut app, WIDE);
    // Below the container's title, which has the count of lines further down.
    assert!(
        before.iter().skip(3).eq(after.iter().skip(3)),
        "{scroll}: the lines moved, from\n{}\nto\n{}",
        before.join("\n"),
        after.join("\n")
    );
    app
}

#[test]
fn the_lines_being_read_stay_in_place_when_their_log_is_loaded_again() {
    let texts: Vec<String> = (0_i32..230_i32).map(|nth| format!("line {nth}")).collect();
    for (scroll, answered, count, last) in [
        (40, 0..230, 230, "line 229"),
        (40, 30..230, 200, "line 229"),
        (usize::MAX, 0..230, 230, "line 229"),
        // The answer no longer goes back to the lines on show.
        (40, 130..230, 100, "line 99"),
        (2, 130..230, 102, "line 228"),
    ] {
        let goes_back = last == "line 229";
        let mut app = loaded_again_while_read(&texts, scroll, answered);
        assert_eq!((app.view.len(), lines(&app).last()), (count, Some(&last)), "{scroll}");
        let rows = drawn(&mut app, WIDE);
        assert!(shows(&rows, "(G to follow)"), "{}", rows.join("\n"));
        assert_eq!(
            asks(&mut app, "logs", |pane| _ = pane.key(KeyCode::Char('G'))),
            !goes_back,
            "{scroll}: G loads the end when newer lines are missing"
        );
    }
}

#[test]
fn of_several_same_lines_the_one_being_read_stays_in_place() {
    let ticks: Vec<String> = (0_i32..230_i32)
        .map(|nth| {
            if nth.rem_euclid(5) == 4_i32 {
                format!("line {nth}")
            } else {
                "tick".into()
            }
        })
        .collect();
    for (scroll, answered) in [(usize::MAX, 0..230), (61, 10..230), (62, 10..230)] {
        let count = answered.len();
        let app = loaded_again_while_read(&ticks, scroll, answered);
        assert_eq!(app.view.len(), count, "{scroll}: the answer is on show");
    }
}

#[test]
fn the_lines_being_read_stay_in_place_when_an_answer_lacks_the_newest_of_them() {
    let texts: Vec<String> = (0_i32..105_i32).map(|nth| format!("line {nth}")).collect();
    let lagged = json!({"event": "status", "data": status(), "lagged": true});
    let answer = |ask: u64, offset: u64, count: usize| {
        let some: Vec<&str> = texts[..count].iter().map(|line| &**line).collect();
        logs(ask, "api1", offset, &some)
    };
    for (again, lacks) in [
        (answer(3, 100, 100), true),
        (answer(3, 103, 103), true),
        (answer(3, 104, 104), false),
    ] {
        let mut app = loading("api1", YOUNG);
        app.on_event(&answer(2, 100, 100));
        app.log = Some(loading_log("api1", 3, Land::Stay(100), YOUNG));
        app.on_event(&lagged);
        for (offset, line) in (101..).zip(&texts[100..]) {
            app.on_event(&streamed("api1", offset, line));
        }
        app.scroll = 2;
        let before = drawn(&mut app, WIDE);
        let asks_again = asks(&mut app, "logs", |pane| pane.on_event(&again));
        let after = drawn(&mut app, WIDE);
        assert!(before.iter().skip(3).eq(after.iter().skip(3)), "{}", after.join("\n"));
        assert_eq!(lines(&app).last(), Some(&"line 103"), "what is below may lack lines");
        assert_eq!(asks_again, !lacks, "lines on show are asked for again only as a whole");
        assert!(shows(&after, "(G to follow)"), "{}", after.join("\n"));
        if !lacks {
            app.log = Some(loading_log("api1", 4, Land::Stay(104), YOUNG));
            app.on_event(&answer(4, 105, 105));
            let whole = drawn(&mut app, WIDE);
            assert!(before.iter().skip(3).eq(whole.iter().skip(3)), "{}", whole.join("\n"));
        }
        assert_eq!(
            asks(&mut app, "logs", |pane| _ = pane.key(KeyCode::Char('G'))),
            lacks,
            "G loads the end when newer lines are missing"
        );
    }
}

#[test]
fn a_log_jumped_to_is_an_ordinary_one_after_g() {
    let mut app = jumped(VIEW_CAP);
    app.focus = Focus::Logs;
    assert!(shows(&drawn(&mut app, WIDE), "line 0 "), "it starts at the jump");
    _ = app.key(KeyCode::Char('G'));
    app.on_event(&streamed("api1", 200, "followed"));
    let rows = drawn(&mut app, WIDE);
    assert!(
        shows(&rows, "followed") && !shows(&rows, "(G to follow)"),
        "{}",
        rows.join("\n")
    );
    app.scroll = 10;
    drop(drawn(&mut app, WIDE));
    app.on_event(&streamed("api1", 300, "while scrolled up"));
    assert_eq!(lines(&app).last(), Some(&"while scrolled up"), "new lines keep coming");
    let lagged = json!({"event": "status", "data": status(), "lagged": true});
    assert!(
        asks(&mut app, "logs", |pane| pane.on_event(&lagged)),
        "lines missed meanwhile are loaded"
    );
}

#[test]
fn g_goes_to_the_real_end_of_a_log_that_shows_only_the_records_from_a_jump_on() {
    let cut = jumped(VIEW_CAP.saturating_add(1));
    let still_loads = || {
        let mut app = loading("api1", YOUNG);
        let mut log = loading_log("api1", 2, Land::Record("api1@0".into()), YOUNG);
        log.jumped = true;
        app.log = Some(log);
        app
    };
    let mut failed = still_loads();
    let hung = json!({"event": "logs", "ask": 2_i32, "code": "unavailable", "error": "hung"});
    failed.on_event(&hung);
    for (mut app, when) in [
        (cut, "cut off"),
        (still_loads(), "while the jump loads"),
        (failed, "when the jump did not load"),
    ] {
        assert!(
            asks(&mut app, "logs", |pane| _ = pane.key(KeyCode::Char('G'))),
            "{when}: G loads the end"
        );
        let over = app.log.as_ref().is_some_and(|shown| !shown.jumped);
        assert!(over, "{when}: the jump is over");
    }
}

#[test]
fn a_jump_into_a_long_log_keeps_its_line_until_the_person_goes_to_the_end() {
    for count in [VIEW_CAP, VIEW_CAP.saturating_add(1)] {
        let mut app = jumped(count);
        app.on_event(&streamed("api1", 200, "new"));
        app.on_event(&json!({"event": "status", "data": status(), "lagged": true}));
        app.on_event(&streamed("api1", 300, "newer"));
        assert_eq!(app.view.len(), VIEW_CAP, "{count}: the view is full");
        let rows = drawn(&mut app, WIDE);
        assert!(shows(&rows, "line 0 "), "{count}:\n{}", rows.join("\n"));
        assert!(shows(&rows, "(G to follow)"), "{count}:\n{}", rows.join("\n"));
        assert!(
            asks(&mut app, "logs", |pane| _ = pane.key(KeyCode::Char('G'))),
            "{count}: G loads the end"
        );
    }
}

#[test]
fn a_jump_that_missed_records_shows_only_those_before_them() {
    let mut app = loading("api1", YOUNG);
    app.log = Some(loading_log("api1", 2, Land::Record("api1@0".into()), YOUNG));
    app.on_event(&json!({"event": "status", "data": status(), "lagged": true}));
    app.on_event(&streamed("api1", 90, "after a gap"));
    app.on_event(&logs(2, "api1", 20, &["one", "two"]));
    app.on_event(&streamed("api1", 100, "later"));
    assert_eq!(lines(&app), ["one", "two"]);
    let rows = drawn(&mut app, WIDE);
    assert!(shows(&rows, "(G to follow)"), "{}", rows.join("\n"));
}

#[test]
fn clearing_a_log_that_was_cut_shows_new_records_again() {
    let mut app = jumped(VIEW_CAP.saturating_add(1));
    _ = app.key(KeyCode::Char('c'));
    app.on_event(&streamed("api1", 200, "new"));
    assert_eq!(lines(&app), ["new"]);
}

#[test]
#[should_panic(expected = "a unit test sent `logs` to the collie daemon")]
fn a_log_that_the_daemon_did_not_answer_is_asked_for_again_with_the_next_status() {
    let mut app = loading("api1", YOUNG);
    app.on_event(&json!({"event": "logs", "ask": 2_i32, "code": "unavailable", "error": "hung"}));
    app.on_event(&json!({"event": "status", "data": status()}));
}

#[test]
fn a_log_that_is_no_longer_kept_is_not_asked_for_again() {
    let mut app = loading("api1", YOUNG);
    app.log = Some(loading_log("api1", 2, Land::Record("api1@10".into()), YOUNG));
    app.on_event(&json!({"event": "logs", "ask": 2_i32, "code": "not_found", "error": "pruned"}));
    assert_eq!(app.msg, "log no longer kept", "the jump says so");
    app.on_event(&json!({"event": "status", "data": status()}));
    let rows = drawn(&mut app, WIDE);
    assert!(shows(&rows, "log not loaded: pruned"), "{}", rows.join("\n"));
}

#[test]
fn the_view_lands_where_the_request_wanted_it() {
    let many: Vec<String> = (0_i32..100_i32).map(|nth| format!("line {nth}")).collect();
    let answer = logs(2, "api1", 100, &many.iter().map(|line| &**line).collect::<Vec<_>>());
    for (land, seen, unseen) in [
        (Land::Bottom, "line 99", "line 0 "),
        (Land::Stay(0), "line 59", "line 99"),
        (Land::Record("api1@0".into()), "line 0 ", "line 99"),
    ] {
        let mut app = shop("api1");
        app.log = Some(loading_log("api1", 2, land, YOUNG));
        // Scrolled while it loads.
        (app.scroll, app.cursor) = (40, 40);
        app.on_event(&answer);
        let rows = drawn(&mut app, WIDE);
        assert!(shows(&rows, seen) && !shows(&rows, unseen), "{seen}:\n{}", rows.join("\n"));
    }
}

#[test]
fn results_that_come_late_are_only_their_own_runs() {
    let mut app = shop("rust1");
    app.report_data = Some(("rust1".into(), loading_results(YOUNG)));
    let failed = json!({"tests": [{"id": "a", "name": "a", "path": ["a"], "status": "failed"}]});
    let answer = |id: &str| json!({"event": "tests", "run": id, "data": failed});
    app.on_event(&answer("web0"));
    let own = |pane: &App| pane.report_data.as_ref().unwrap().1.shown().cloned();
    assert_eq!(own(&app), None, "another run's results");
    app.on_event(&answer("rust1"));
    assert_eq!(own(&app).as_deref(), Some(&failed), "its own");
}

#[test]
fn late_failures_open_the_tests_only_over_the_logs_of_their_run() {
    let failed = json!({"tests": [{"id": "a", "name": "a", "path": ["a"], "status": "failed"}]});
    let answer = json!({"event": "tests", "run": "rust1", "data": failed});
    let problems = ContainerTab::Problems { from_tests: false };
    let (logs_tab, tests_tab) = (ContainerTab::Logs, ContainerTab::Tests);
    let (opens, stays) = (OnFailure::OpenTests, OnFailure::StayOnLogs);
    for (shown, before, on_failure, after, why) in [
        ("rust1", logs_tab, opens, tests_tab, "its logs are on show"),
        ("fmt1", logs_tab, opens, logs_tab, "another run that failed tests is on show"),
        ("rust1", logs_tab, stays, logs_tab, "the person chose the logs"),
        ("rust1", problems, opens, problems, "the problems are on show"),
    ] {
        let mut app = shop(shown);
        for run in &mut app.history {
            *run.at_mut("tests") = json!({"failed": 1_i32});
        }
        app.rebuild_items();
        app.report_data = Some(("rust1".into(), loading_results(YOUNG)));
        (app.container, app.on_failure) = (before, on_failure);
        app.on_event(&answer);
        assert!(app.container == after, "{why}");
    }
}

#[test]
fn results_never_open_over_the_log_the_person_jumped_to() {
    let mut app = shop("rust1");
    for run in &mut app.history {
        *run.at_mut("tests") = json!({"failed": 1_i32});
    }
    app.rebuild_items();
    app.report_data = Some(("rust1".into(), loading_results(YOUNG)));
    app.show_record("rust1".into(), None);
    let refused =
        json!({"event": "tests", "run": "rust1", "code": "unavailable", "error": "no answer"});
    app.on_event(&refused);
    app.report_data = Some(("rust1".into(), loading_results(YOUNG)));
    app.on_event(&json!({"event": "tests", "run": "rust1", "data": {"tests": []}}));
    assert!(app.container == ContainerTab::Logs, "the error jumped to stays on show");
}

#[test]
fn a_run_that_leaves_the_status_stays_picked_until_the_history_has_it() {
    let mut app = waiting_for_history("lint1", "lint1");
    app.on_event(&streamed("lint1", 10, "its last line"));
    assert!(live(&app, "lint1"), "the status waits for the history");
    assert_eq!((app.run.as_deref(), lines(&app)), (Some("lint1"), vec!["its last line"]));
    let history = history_with_lint(&app);
    app.on_event(&history);
    assert!(!live(&app, "lint1"), "the status applies with the history");
    assert_eq!((app.run.as_deref(), lines(&app)), (Some("lint1"), vec!["its last line"]));
    assert!(
        app.shown().is_some_and(|proc| proc["state"] == "exited"),
        "shown from the history"
    );
}

#[test]
fn a_status_applies_without_a_history_that_failed() {
    let mut app = waiting_for_history("api1", "web1");
    assert!(live(&app, "web1"), "the status waits for the history");
    let runs = app.history.len();
    app.on_event(&json!({"event": "history", "code": "unavailable", "error": "no answer"}));
    assert!(!live(&app, "web1"), "it applies all the same");
    assert_eq!(app.history.len(), runs.saturating_add(1), "the old list stays, with web1");
    assert_eq!(app.msg, "recent runs not loaded: no answer");
}

#[test]
fn a_status_waits_only_so_long_for_the_history_and_keeps_the_picked_run() {
    let mut app = waiting_for_history("web1", "web1");
    let without = json!({"event": "history", "data": {"runs": app.history}});
    app.on_event(&streamed("web1", 10, "its last line"));
    assert!(!app.settle_loads(Instant::now()) && live(&app, "web1"), "it waits at first");
    if let HistoryLoad::Loading { status: Some((since, _)), .. } = &mut app.history_load {
        *since = asked(STATUS_WAITS);
    }
    assert!(app.settle_loads(Instant::now()), "the pane draws the status that waited");
    assert!(!live(&app, "web1"), "it applies without the history");
    let stopped = |pane: &App| {
        assert_eq!((pane.log_id(), lines(pane)), (Some("web1"), vec!["its last line"]));
        pane.shown().is_some_and(|proc| proc["state"] == "stopped")
    };
    assert!(stopped(&app), "no longer live, still picked");
    if let HistoryLoad::Loading { again, .. } = &mut app.history_load {
        *again = true;
    }
    assert!(
        asks(&mut app, "history", |pane| pane.on_event(&without)),
        "an answer that may lack the run is followed by one more"
    );
    app.rebuild_items();
    assert!(stopped(&app), "kept until that one");
}

#[test]
fn a_run_shows_when_it_ended_only_once_the_history_says_so() {
    let mut app = waiting_for_history("web1", "web1");
    if let HistoryLoad::Loading { status: Some((since, _)), .. } = &mut app.history_load {
        *since = asked(STATUS_WAITS);
    }
    assert!(app.settle_loads(Instant::now()), "the status applies without the history");
    // Tall enough for the recent runs below the live ones.
    let tall = (120, 60);
    let recent = |rows: &[String]| {
        let row = rows.iter().find(|row| row.contains("\u{25b8} recent")).expect("recent runs");
        let (_, age) = row.split_once("stopped").expect("web1 is the last run to end");
        age.split('\u{2502}').next().unwrap_or_default().trim().to_owned()
    };
    let without = drawn(&mut app, tall);
    assert!(without[0].contains("[stopped :5173]"), "{}", without[0]);
    for time in [" took ", " up "] {
        assert!(!without[0].contains(time), "{}", without[0]);
    }
    assert_eq!(recent(&without), "", "no age");
    let mut runs = app.history.clone();
    runs.retain(|past| past["id"] != "web1");
    let ended = json!({"dir": "/w/shop-fix", "state": "stopped"});
    runs.push(run("web1", "web", 5, 90, &ended));
    app.on_event(&json!({"event": "history", "data": {"runs": runs}}));
    let known = drawn(&mut app, tall);
    assert!(known[0].contains(" took 1h30m"), "{}", known[0]);
    assert_eq!(recent(&known), "5m");
}

#[test]
fn a_run_that_ended_while_the_daemon_was_gone_stays_picked_without_the_history() {
    let refused = json!({"event": "history", "code": "unavailable", "error": "no answer"});
    for history_fails in [false, true] {
        let mut app = shop("web1");
        app.fetching = true;
        app.on_event(&json!({"event": "gone"}));
        app.history_load = HistoryLoad::Loading {
            since: Instant::now(),
            again: false,
            status: None,
        };
        app.on_event(&status_without("web1"));
        assert!(app.status.is_null(), "the first status waits for the history");
        let applies = |pane: &mut App| {
            if history_fails {
                return pane.on_event(&refused);
            }
            if let HistoryLoad::Loading { status: Some((since, _)), .. } = &mut pane.history_load {
                *since = asked(STATUS_WAITS);
            }
            _ = pane.settle_loads(Instant::now());
        };
        assert!(asks(&mut app, "logs", applies), "the log may have missed records");
        assert!(!app.status.is_null() && !live(&app, "web1"), "the status applies");
        let shown = app.shown().map(|proc| (proc["id"].clone(), proc["state"].clone()));
        assert_eq!(shown, Some(("web1".into(), "stopped".into())), "still picked");
    }
}

#[test]
fn a_status_that_waited_when_the_daemon_went_never_applies() {
    let mut app = waiting_for_history("api1", "lint1");
    app.on_event(&json!({"event": "gone"}));
    let history = history_with_lint(&app);
    app.on_event(&history);
    assert!(app.status.is_null(), "it was the old daemon's");
}

#[test]
fn a_reconnect_keeps_the_picked_run_and_its_log() {
    let mut app = shop("web1");
    app.fetching = true;
    app.on_event(&streamed("web1", 10, "a line"));
    app.on_event(&json!({"event": "gone"}));
    app.history_load = HistoryLoad::Loading {
        since: Instant::now(),
        again: false,
        status: None,
    };
    app.on_event(&json!({"event": "targets", "data": []}));
    assert_eq!((app.run.as_deref(), lines(&app)), (Some("web1"), vec!["a line"]), "the targets");
    app.history_load = HistoryLoad::Loading {
        since: Instant::now(),
        again: false,
        status: None,
    };
    let runs = json!({"runs": app.history});
    app.on_event(&json!({"event": "history", "data": runs}));
    assert_eq!((app.run.as_deref(), lines(&app)), (Some("web1"), vec!["a line"]), "the history");
}

#[test]
fn further_statuses_ask_for_no_more_history_and_keep_that_records_were_skipped() {
    let mut app = waiting_for_history("api1", "lint1");
    app.on_event(&with(status_without("lint1"), &json!({"lagged": true})));
    app.on_event(&status_without("lint1"));
    let HistoryLoad::Loading { again, status: Some((_, waiting)), .. } = &app.history_load else {
        panic!("the newest status waits");
    };
    assert!(!again, "no run left since the last status");
    assert_eq!(waiting["lagged"], true, "the log is still to be loaded again");
}

#[test]
fn lines_of_another_log_stay_only_while_a_load_is_quick() {
    let mut app = with_logs();
    app.log = Some(loading_log("web1", 2, Land::Bottom, YOUNG));
    assert!(!app.settle_loads(Instant::now()), "nothing to draw yet");
    let quick = drawn(&mut app, WIDE);
    assert!(
        shows(&quick, "GET /cart 200") && !shows(&quick, "loading"),
        "{}",
        quick.join("\n")
    );
    app.log = Some(loading_log("web1", 2, Land::Bottom, LOADING_AFTER));
    assert!(app.settle_loads(asked(YOUNG)), "the pane draws \"loading\" at once");
    assert!(app.view.is_empty(), "no key acts on lines that aren't on screen");
    assert!(!app.settle_loads(Instant::now()), "and only once");
}

#[test]
fn a_loading_log_shows_nothing_until_it_takes_long() {
    let mut app = loading("api1", YOUNG);
    let rows = drawn(&mut app, WIDE);
    assert!(!shows(&rows, "loading") && !shows(&rows, "no output"), "{}", rows.join("\n"));
    app = loading("api1", OLD);
    check("logs_loading", &mut app, HEIGHT);
}

#[test]
fn a_log_without_output_says_so() {
    for (shown, name) in [("api1", "logs_no_output_yet"), ("fmt1", "logs_no_output")] {
        let mut app = loading(shown, YOUNG);
        app.on_event(&logs(2, shown, 0, &[]));
        check(name, &mut app, HEIGHT);
    }
}

#[test]
fn a_log_that_did_not_load_says_why() {
    let mut app = shop("api1");
    app.log = Some(Log {
        id: "api1".into(),
        jumped: false,
        load: LogLoad::Failed {
            land: Land::Bottom,
            failure: failure("the collie daemon did not answer", true),
        },
    });
    check("logs_not_loaded", &mut app, HEIGHT);
}

/// `shop` on the tests tab of its ended test run, whose results are `own` and whose target's are
/// `newest`.
fn tests_tab(own: Results, newest: Results) -> App {
    let mut app = shop("rust1");
    app.report_data = Some(("rust1".into(), own));
    drop(app.results.insert("shop-tests".into(), ("rust1".into(), newest)));
    app.container = ContainerTab::Tests;
    app
}

#[test]
fn the_tests_tab_says_that_results_load_once_they_take_long() {
    let mut app = tests_tab(loading_results(YOUNG), loading_results(YOUNG));
    let rows = drawn(&mut app, WIDE);
    assert!(!shows(&rows, "loading") && !shows(&rows, "not run"), "{}", rows.join("\n"));
    check(
        "tests_loading",
        &mut tests_tab(loading_results(OLD), loading_results(OLD)),
        HEIGHT,
    );
}

#[test]
fn the_tests_tab_says_why_results_did_not_load() {
    let failed = || Results::Failed {
        failure: failure("the collie daemon did not answer", true),
        former: None,
    };
    check("tests_not_loaded", &mut tests_tab(failed(), failed()), HEIGHT);
}

#[test]
fn why_results_did_not_load_stays_on_show_until_the_next_answer() {
    let failed = || Results::Failed {
        failure: failure("no answer", true),
        former: None,
    };
    let none = || loaded_results(Value::Null);
    let of_the_run = json!({"event": "tests", "run": "rust1", "data": {"tests": [
        {"id": "a", "name": "arrived", "path": ["arrived"], "status": "failed"}
    ]}});
    let of_the_target = with(of_the_run.clone(), &json!({"target": "shop-tests"}));
    for (mut app, answer, whose) in [
        (tests_tab(failed(), none()), of_the_run, "the shown run's"),
        (tests_tab(none(), failed()), of_the_target, "the target's"),
    ] {
        app.fetching = true;
        let statuses = json!({"event": "status", "data": status()});
        assert!(
            asks(&mut app, "tests", |pane| pane.on_event(&statuses)),
            "{whose} are asked for again"
        );
        let meanwhile = drawn(&mut app, WIDE);
        assert!(
            shows(&meanwhile, "results not loaded: no answer"),
            "{whose}:\n{}",
            meanwhile.join("\n")
        );
        app.on_event(&answer);
        let after = drawn(&mut app, WIDE);
        assert!(
            shows(&after, "arrived") && !shows(&after, "not loaded"),
            "{whose}:\n{}",
            after.join("\n")
        );
    }
}

#[test]
fn a_newer_runs_results_load_without_the_reason_the_older_ones_failed() {
    let mut app = tests_tab(loaded_results(Value::Null), loaded_results(Value::Null));
    let older = Results::Failed {
        failure: failure("no answer", true),
        former: None,
    };
    drop(app.results.insert("shop-tests".into(), ("older1".into(), older)));
    let statuses = json!({"event": "status", "data": status()});
    assert!(asks(&mut app, "tests", |pane| pane.on_event(&statuses)), "the newer run's");
    let rows = drawn(&mut app, WIDE);
    assert!(!shows(&rows, "not loaded"), "{}", rows.join("\n"));
}

#[test]
fn a_newer_run_that_did_not_load_says_nothing_over_the_shown_runs_own_results() {
    let own = loaded_results(json!({"tests": [
        {"id": "a", "name": "own", "path": ["own"], "status": "failed"}
    ]}));
    let newest = Results::Failed {
        failure: failure("the collie daemon did not answer", true),
        former: None,
    };
    let rows = drawn(&mut tests_tab(own, newest), WIDE);
    assert!(shows(&rows, "own") && !shows(&rows, "not loaded"), "{}", rows.join("\n"));
}

#[test]
fn a_jump_to_a_run_the_pane_does_not_have_keeps_what_is_on_show_and_says_why() {
    let loading = HistoryLoad::Loading {
        since: Instant::now(),
        again: false,
        status: None,
    };
    let failed = HistoryLoad::Failed(failure("no answer", true));
    for (history, said) in [
        (loading, "still loading"),
        (failed, "recent runs not loaded: no answer"),
        (HistoryLoad::Done, "log no longer kept"),
    ] {
        let mut app = shop("web1");
        app.on_event(&streamed("web1", 10, "a line"));
        app.history_load = history;
        let picked = app.run.clone();
        app.show_record("gone1".into(), Some("gone1@5"));
        assert_eq!(app.msg, said);
        assert_eq!((app.log_id(), lines(&app)), (Some("web1"), vec!["a line"]), "{said}");
        assert_eq!(app.run, picked, "{said}");
    }
}

#[test]
fn a_jump_within_the_shown_log_keeps_it_while_the_daemon_is_gone() {
    let mut app = shop("fmt1");
    app.on_event(&json!({"event": "gone"}));
    app.run = None;
    app.show_record("fmt1".into(), None);
    assert_eq!(app.log_id(), Some("fmt1"));
}

#[test]
fn older_results_stay_on_show_while_a_newer_runs_load_and_when_they_fail() {
    let former = loaded_results(json!({"tests": [
        {"id": "a", "name": "older", "path": ["older"], "status": "failed"}
    ]}));
    let newest = Results::Loading {
        since: asked(OLD),
        former: former.shown().cloned(),
        why: None,
    };
    let mut app = tests_tab(loading_results(OLD), newest);
    let while_loading = drawn(&mut app, WIDE);
    assert!(shows(&while_loading, "older"), "{}", while_loading.join("\n"));
    app.on_event(&json!({"event": "tests", "run": "rust1", "target": "shop-tests",
        "code": "unavailable", "error": "no answer"}));
    let after = drawn(&mut app, WIDE);
    assert!(
        shows(&after, "older") && shows(&after, "results not loaded: no answer"),
        "{}",
        after.join("\n")
    );
}

#[test]
fn the_recent_runs_key_says_that_they_load_while_there_are_none() {
    let mut app = shop("api1");
    app.history = vec![];
    app.log = Some(loaded_log("api1"));
    app.rebuild_items();
    drop(drawn(&mut app, WIDE));
    _ = app.key(KeyCode::Char('3'));
    assert_eq!(app.msg, "no finished runs in this repository");
    app.history_load = HistoryLoad::Loading {
        since: Instant::now(),
        again: false,
        status: None,
    };
    _ = app.key(KeyCode::Char('3'));
    assert_eq!(app.msg, "still loading");
}
