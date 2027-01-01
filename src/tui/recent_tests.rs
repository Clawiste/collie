use super::testkit::{loaded_log, loaded_results};
use super::{Act, App, ContainerTab, Focus, Item, RECENT_STEP, Recent, RunSel};
use crate::daemon::At as _;
use ratatui_core::backend::TestBackend;
use ratatui_core::terminal::Terminal;
use ratatui_crossterm::crossterm::event::{
    KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use serde_json::{Value, json};
use std::sync::mpsc;

/// A pane size whose running block has room for eleven rows, and one where it has two.
const ELEVEN_ROWS: (u16, u16) = (120, 14);
const TWO_ROWS: (u16, u16) = (60, 12);

fn run(id: &str, target: &str, ended: Option<u64>) -> Value {
    json!({
        "id": id, "target": target, "dir": "/w", "kind": "binary", "since": 0_i32,
        "holder": crate::holder(), "ended_at": ended,
        "state": if ended.is_some() { "exited" } else { "running" }
    })
}

/// Two live runs, `api` (`l1`) and `web` (`l2`), and eight ended ones of `api`, `e1` the last
/// to end; `shown` is on show.
fn pane_showing(shown: &str) -> App {
    let mut app = App::new(mpsc::channel().0, "/w".into());
    app.status = json!({"processes": [run("l1", "api", None), run("l2", "web", None)]});
    app.history = (1..=8_u64)
        .map(|nth| run(&format!("e{nth}"), "api", Some(100_u64.saturating_sub(nth))))
        .collect();
    app.problems = json!({});
    (app.run, app.focus) = (Some(shown.into()), Focus::Running);
    loaded(&mut app, shown);
    app.rebuild_items();
    app
}

/// `pane_showing` `l1` with ten more live runs, `live3` to `live12`, and the ended ones named
/// `old1` to `old8`.
fn crowded() -> App {
    let mut app = pane_showing("l1");
    let more = (3..=12_u64).map(|nth| run(&format!("l{nth}"), &format!("live{nth}"), None));
    app.status.at_mut("processes").as_array_mut().unwrap().extend(more);
    for (nth, ended) in (1..=8_u64).zip(&mut app.history) {
        *ended.at_mut("target") = json!(format!("old{nth}"));
    }
    app.rebuild_items();
    app
}

/// `id`'s logs and results as loaded, so that showing it asks no daemon for them.
fn loaded(app: &mut App, id: &str) {
    app.log = Some(loaded_log(id));
    app.report_data = Some((id.into(), loaded_results(json!({}))));
}

fn goes_to(app: &mut App, code: KeyCode, id: &str, why: &str) {
    loaded(app, id);
    _ = app.key(code);
    assert_eq!(app.run.as_deref(), Some(id), "{why}");
    assert_eq!(app.msg, "", "{why}: the pane asked the daemon for nothing");
}

pub(super) fn drawn(app: &mut App, (width, height): (u16, u16)) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    _ = terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

pub(super) fn shows(rows: &[String], words: &str) -> bool {
    rows.iter().any(|row| row.contains(words))
}

/// Clicks where `words` first show in the `drawn` rows.
pub(super) fn click(app: &mut App, rows: &[String], words: &str) {
    let (row, column) = rows
        .iter()
        .enumerate()
        .find_map(|(row, line)| Some((row, line.split_once(words)?.0.chars().count())))
        .unwrap_or_else(|| panic!("no \"{words}\" in\n{}", rows.join("\n")));
    app.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: u16::try_from(column).unwrap(),
        row: u16::try_from(row).unwrap(),
        modifiers: KeyModifiers::NONE,
    });
}

#[test]
fn moving_goes_through_the_live_runs_into_an_open_recent_and_back() {
    let mut app = pane_showing("l1");
    goes_to(&mut app, KeyCode::Down, "l2", "down: the next live run");
    goes_to(&mut app, KeyCode::Down, "l2", "down from the last live run, recent folded");
    assert!(app.recent == Recent::Folded, "moving never unfolds");

    app.recent = Recent::Open(RECENT_STEP);
    app.rebuild_running();
    goes_to(&mut app, KeyCode::Down, "e1", "down into an open recent");
    goes_to(&mut app, KeyCode::Up, "l2", "up from the first recent run");
    goes_to(&mut app, KeyCode::Right, "e1", "right: an open recent is a section");
    goes_to(&mut app, KeyCode::Down, "e2", "down in recent");
    goes_to(&mut app, KeyCode::Left, "e1", "left: the first recent run");
    goes_to(&mut app, KeyCode::Left, "l1", "left: the section before recent");
}

#[test]
fn down_past_the_last_recent_run_shows_older_ones_until_none_are_left() {
    let mut app = pane_showing("e6");
    app.recent = Recent::Open(RECENT_STEP);
    app.rebuild_running();
    goes_to(&mut app, KeyCode::Down, "e7", "down past the sixth");
    assert!(app.recent == Recent::Open(12), "six more show");
    goes_to(&mut app, KeyCode::Down, "e8", "down to the oldest");
    goes_to(&mut app, KeyCode::Down, "e8", "down from the oldest");
    assert!(app.recent == Recent::Open(12), "there are no more to show");
}

#[test]
fn folding_recent_keeps_the_run_on_show_and_moving_starts_from_the_live_runs() {
    for code in [KeyCode::Up, KeyCode::Down] {
        let mut app = pane_showing("e2");
        app.recent = Recent::Open(RECENT_STEP);
        app.rebuild_running();
        goes_to(&mut app, KeyCode::Char('3'), "e2", "folding");
        assert!(app.recent == Recent::Folded && app.run_row().is_none(), "folded");
        goes_to(&mut app, code, "l2", "the nearest live run");
    }
}

#[test]
fn opening_and_folding_things_keeps_the_run_on_show() {
    let mut app = pane_showing("e2");
    *app.status.at_mut("leases") = json!([{"id": 1_i32, "resource": "port", "port": 3000_i32}]);
    app.rebuild_running();
    for key in ['3', '3', '4', 'z', 'z', '1'] {
        _ = app.key(KeyCode::Char(key));
        assert_eq!(app.run.as_deref(), Some("e2"), "{key}");
        assert_eq!(app.msg, "", "{key}");
    }
}

#[test]
fn three_shows_a_hidden_list_with_recent_open() {
    for recent in [Recent::Folded, Recent::Open(12)] {
        let mut app = pane_showing("l1");
        (app.sidebar, app.recent, app.focus) = (false, recent, Focus::Logs);
        _ = app.key(KeyCode::Char('3'));
        assert!(app.sidebar && app.focus == Focus::Running, "{recent:?}: the list shows");
        assert!(app.recent != Recent::Folded, "{recent:?}: with recent open");
    }
}

#[test]
fn the_selection_stays_on_its_run_when_the_rows_change() {
    let mut app = pane_showing("e2");
    app.recent = Recent::Open(RECENT_STEP);
    app.rebuild_running();
    let before = app.run_row();
    for nth in 1..=6_u64 {
        let mut newer = app.history[0].clone();
        *newer.at_mut("id") = json!(format!("n{nth}"));
        *newer.at_mut("ended_at") = json!(200 + nth);
        app.history.push(newer);
    }
    app.rebuild_items();
    assert_eq!(app.run.as_deref(), Some("e2"));
    assert_eq!(app.run_row(), before.map(|row| row + 6), "its row is still listed");
    goes_to(&mut app, KeyCode::Up, "e1", "up goes from the run, not from its old row");
}

#[test]
fn moving_from_a_live_run_that_ended_starts_from_its_recent_row_or_the_nearest_live_run() {
    for (recent, code, next) in [
        (Recent::Open(RECENT_STEP), KeyCode::Down, "e1"),
        (Recent::Open(RECENT_STEP), KeyCode::Up, "l2"),
        (Recent::Folded, KeyCode::Down, "l2"),
        (Recent::Folded, KeyCode::Up, "l2"),
    ] {
        let mut app = pane_showing("l1");
        app.recent = recent;
        let ending = app.status.pointer_mut("/processes/0").unwrap();
        *ending.at_mut("ended_at") = json!(200_i32);
        *ending.at_mut("state") = json!("exited");
        app.rebuild_items();
        assert_eq!(app.run.as_deref(), Some("l1"), "{recent:?}: it stays on show");
        goes_to(&mut app, code, next, &format!("{recent:?}, {code:?}"));
    }
}

#[test]
fn opening_recent_scrolls_to_it_until_the_next_move() {
    for size in [ELEVEN_ROWS, TWO_ROWS] {
        for (code, next) in [(KeyCode::Up, "l1"), (KeyCode::Down, "l2")] {
            let mut app = crowded();
            assert!(!shows(&drawn(&mut app, size), "recent"), "{size:?}: it starts out of view");
            _ = app.key(KeyCode::Char('3'));
            let rows = drawn(&mut app, size);
            assert!(shows(&rows, "\u{25be} recent") && shows(&rows, "old1"), "{rows:#?}");
            assert_eq!(app.run.as_deref(), Some("l1"), "{size:?}: opening selects nothing");

            goes_to(&mut app, code, next, "the move after opening");
            let moved = drawn(&mut app, size);
            assert!(shows(&moved, "\u{203a}") && !shows(&moved, "old1"), "{moved:#?}");
        }
    }
}

#[test]
fn choosing_a_problem_after_opening_recent_scrolls_back_to_its_run() {
    for size in [ELEVEN_ROWS, TWO_ROWS] {
        let mut app = crowded();
        app.problems = json!({"items": [{
            "path": "src/a.rs", "line": 1_i32, "kind": "error", "message": "no",
            "sources": [{"process": "l1", "target": "api"}]
        }]});
        _ = app.key(KeyCode::Char('3'));
        assert!(shows(&drawn(&mut app, size), "old1"), "{size:?}: recent is in view");
        app.run_sel = RunSel::Dib(7);
        app.act(Act::Problem(1));
        assert_eq!(app.run_sel, RunSel::Shown, "{size:?}: its run is selected, not a dib");
        assert_eq!(app.msg, "", "{size:?}: the pane asked the daemon for nothing");
        let rows = drawn(&mut app, size);
        assert!(shows(&rows, "\u{203a}api") && !shows(&rows, "old1"), "{rows:#?}");
    }
}

#[test]
fn a_click_on_more_scrolls_to_the_added_runs_and_a_click_on_one_shows_it() {
    for size in [ELEVEN_ROWS, TWO_ROWS] {
        let mut app = crowded();
        _ = app.key(KeyCode::Char('3'));
        let opened = drawn(&mut app, size);
        assert!(!shows(&opened, "old7"), "{opened:#?}");
        click(&mut app, &opened, "\u{2193} more");
        let rows = drawn(&mut app, size);
        assert!(shows(&rows, "old7") && shows(&rows, "old8"), "{rows:#?}");
        assert_eq!(app.run.as_deref(), Some("l1"), "{size:?}: showing more selects nothing");

        loaded(&mut app, "e8");
        click(&mut app, &rows, "old8");
        assert_eq!(app.run.as_deref(), Some("e8"), "{size:?}: the row under the mouse");
        assert_eq!(app.msg, "", "{size:?}");
        let picked = drawn(&mut app, size);
        assert!(shows(&picked, "\u{203a}old8"), "{picked:#?}");
    }
}

#[test]
fn opening_recent_or_showing_more_of_it_drops_a_selected_dib() {
    let mut app = crowded();
    for act in [Act::Recent, Act::Older, Act::Recent] {
        app.run_sel = RunSel::Dib(7);
        app.act(act);
        assert_eq!(app.run_sel, RunSel::Shown, "a dib out of view isn't selected");
        assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
    }
}

#[test]
fn the_wheel_moves_over_the_list_but_not_over_its_single_line() {
    for (size, run) in [(TWO_ROWS, "l2"), ((60, 10), "l1")] {
        let mut app = crowded();
        loaded(&mut app, "l2");
        drop(drawn(&mut app, size));
        app.mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: size.1 - 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.run.as_deref(), Some(run), "{size:?}");
        assert_eq!(app.msg, "", "{size:?}: the pane asked the daemon for nothing");
    }
}

#[test]
fn a_click_on_the_line_of_recent_opens_and_folds_it() {
    let mut app = pane_showing("l1");
    let folded = drawn(&mut app, ELEVEN_ROWS);
    click(&mut app, &folded, "\u{25b8} recent");
    assert!(app.recent == Recent::Open(RECENT_STEP), "a click opens it");
    let opened = drawn(&mut app, ELEVEN_ROWS);
    click(&mut app, &opened, "\u{25be} recent");
    assert!(app.recent == Recent::Folded, "a click folds it");
    assert_eq!(app.run.as_deref(), Some("l1"), "neither changes the run on show");
}

/// `pane_showing` `shown`, with a failed test, and its target marked as being started, so that a
/// start that isn't refused ends there and sends the daemon nothing.
fn starting(shown: &str) -> App {
    let mut app = pane_showing(shown);
    let results = json!({"tests": [{"id": "a", "name": "a", "status": "failed"}]});
    app.report_data = Some((shown.into(), loaded_results(results)));
    let it = app.current().unwrap();
    app.starting.push((it, vec![]));
    app
}

#[test]
fn r_and_f_on_an_ended_run_leave_the_live_run_of_the_same_target_alone() {
    let refused = "this run of api has ended: a newer one is live";
    for state in ["running", "building", "queued"] {
        for key in ['r', 'F'] {
            let mut app = starting("e1");
            *app.status.pointer_mut("/processes/0/state").unwrap() = json!(state);
            _ = app.key(KeyCode::Char(key));
            assert_eq!(app.msg, refused, "{state}: {key}");
        }
    }
}

#[test]
fn an_ended_run_with_a_newer_one_live_offers_neither_r_nor_f() {
    for width in [60, 100, 160] {
        for (focus, container) in [
            (Focus::Running, ContainerTab::Logs),
            (Focus::Logs, ContainerTab::Logs),
            (Focus::Logs, ContainerTab::Tests),
        ] {
            let mut app = starting("e1");
            (app.focus, app.container) = (focus, container);
            let rows = drawn(&mut app, (width, 14));
            let screen = rows.join("\n");
            assert!(
                !app.hits.iter().any(|(_, act)| matches!(act, Act::Run(_))),
                "no button starts anything at {width}:\n{screen}"
            );
            for words in ["(r)", "(F)", "r run", "F rerun"] {
                assert!(!shows(&rows, words), "{words} at {width}:\n{screen}");
            }
        }
    }
}

#[test]
fn r_and_f_start_as_before_unless_an_ended_run_hides_a_live_one() {
    for key in ['r', 'F'] {
        for (shown, field, value, why) in [
            ("l1", "state", "running", "the live run itself is on show"),
            ("e1", "state", "exited", "no run of the target is live"),
            ("e1", "dir", "/other", "the live run is of another folder's target"),
            ("e1", "scope", "build-only", "the live run only builds"),
        ] {
            let mut app = starting(shown);
            let first = app.status.pointer_mut("/processes/0").unwrap();
            *first.at_mut(field) = json!(value);
            if value == "exited" {
                *first.at_mut("ended_at") = json!(200_i32);
            }
            _ = app.key(KeyCode::Char(key));
            let said = if shown == "l1" && key == 'F' {
                "this run isn't over: F reruns the failed tests once it is"
            } else {
                ""
            };
            assert_eq!(app.msg, said, "{key}: {why}");
        }
    }
}

#[test]
fn taking_over_the_live_run_is_not_refused_with_an_ended_one_on_show() {
    let mut app = starting("e1");
    let it = app.current().unwrap();
    app.act(Act::Take(it, vec![]));
    assert_eq!(app.msg, "", "the person was asked about the live run and said yes");
}

#[test]
fn a_simulator_choice_names_r_only_when_r_restarts_the_live_run() {
    let restart = " \u{2014} applies on next run (r to restart)";
    let later = " \u{2014} applies on next run";
    let refused = "this run of api has ended: a newer one is live";
    let exec = "api is a `collie exec` command: rerun it with collie exec";
    for (shown, field, value, hint, said, why) in [
        ("l1", "state", "running", restart, "", "the live run is on show"),
        ("e1", "state", "running", later, refused, "a finished one is, a newer is live"),
        ("e1", "state", "exited", "", "", "a finished one is, none is live"),
        ("l1", "scope", "build-only", later, "", "r starts a run beside a build-only one"),
        ("l1", "kind", "exec", later, exec, "a command named like the target is on show"),
    ] {
        let mut app = starting(shown);
        let first = app.status.pointer_mut("/processes/0").unwrap();
        *first.at_mut(field) = json!(value);
        if value == "exited" {
            *first.at_mut("ended_at") = json!(200_i32);
        }
        assert_eq!(app.applies_later(&app.current().unwrap()), hint, "{why}");
        _ = app.key(KeyCode::Char('r'));
        assert_eq!(app.msg, said, "{why}: what r does");
    }
}

#[test]
fn r_is_called_restart_only_when_it_restarts_a_live_run() {
    for (scope, more, button, line, why) in [
        (
            "full",
            None,
            "\u{27f3} restart (r)",
            "r restart  ",
            "the live run is a full one",
        ),
        ("build-only", None, "\u{25b6} run (r)", "r run  ", "r starts a run beside it"),
        (
            "build-only",
            Some("l3"),
            "\u{27f3} restart (r)",
            "r restart  ",
            "a full one is live too",
        ),
    ] {
        let mut app = starting("l1");
        *app.status.pointer_mut("/processes/0").unwrap().at_mut("scope") = json!(scope);
        let procs = app.status.at_mut("processes").as_array_mut().unwrap();
        procs.extend(more.map(|id| run(id, "api", None)));
        let rows = drawn(&mut app, (120, 14));
        assert!(shows(&rows, button), "the button, {why}:\n{}", rows.join("\n"));
        assert!(shows(&rows, line), "the bottom line, {why}:\n{}", rows.join("\n"));
        assert!(shows(&rows, "stop (s)"), "the run on show is live, {why}");
        _ = app.key(KeyCode::Char('r'));
        assert_eq!(app.msg, "", "{why}: r is not refused");
    }
}

/// The daemon's answer to the start that `starting` marked, made from what `app` shows now.
fn answer(app: &App, code: Option<&str>) -> Value {
    let it = app.current().unwrap();
    json!({"event": "ran", "name": it.name, "dir": it.dir.to_string_lossy(), "only": [],
        "code": code, "error": code, "from": app.picked_of(&it)})
}

#[test]
fn r_on_a_picked_run_shows_the_new_run_so_that_the_next_r_is_not_refused() {
    let mut app = starting("l1");
    let mut old = "l1";
    for new in ["l3", "l4", "l5"] {
        let ran = answer(&app, None);
        app.on_ran(&ran);
        assert_eq!(app.run, None, "{new}: nothing is picked");
        assert_eq!(app.current().unwrap().name, "api", "{new}: before `status` has the new run");

        app.status = json!({"processes": [run("l2", "web", None), run(new, "api", None)]});
        app.history.insert(0, run(old, "api", Some(200)));
        app.rebuild_items();
        assert_eq!(app.shown().unwrap()["id"], new);
        loaded(&mut app, new);
        app.starting.push((app.current().unwrap(), vec![]));
        app.msg.clear();
        _ = app.key(KeyCode::Char('r'));
        assert_eq!(app.msg, "", "{new}: r is not refused");
        old = new;
    }
}

#[test]
fn a_start_leaves_alone_what_the_person_moved_to_before_the_answer() {
    let mut app = starting("l1");
    let ran = answer(&app, None);
    app.run = Some("l2".into());
    app.on_ran(&ran);
    assert_eq!(app.run.as_deref(), Some("l2"), "another run was picked meanwhile");
    assert!(app.starting.is_empty(), "the start was answered");

    let mut chosen = starting("l1");
    let answered = answer(&chosen, None);
    let web = Item {
        name: "web".into(),
        dir: "/w".into(),
        local: false,
    };
    (chosen.sel, chosen.run) = (Some(web), None);
    chosen.on_ran(&answered);
    assert_eq!(chosen.current().unwrap().name, "web", "another target was chosen meanwhile");

    let api = Item {
        name: "api".into(),
        dir: "/w".into(),
        local: false,
    };
    assert_eq!(app.picked_of(&api), None, "a yes to take over, with another target on show");
}

#[test]
fn a_start_that_fails_or_is_held_moves_nothing() {
    for code in ["failed", "held"] {
        let mut app = starting("l1");
        let ran = answer(&app, Some(code));
        app.on_ran(&ran);
        assert_eq!(app.run.as_deref(), Some("l1"), "{code}");
    }
}

#[test]
fn a_start_from_a_finished_run_with_nothing_live_shows_the_new_run() {
    let mut app = starting("e1");
    app.status = json!({"processes": [run("l2", "web", None)]});
    app.rebuild_items();
    let ran = answer(&app, None);
    app.on_ran(&ran);
    app.rebuild_items();
    assert_eq!(app.run, None);
    assert_eq!(app.current().unwrap().name, "api", "before `status` has the new run");
    app.status = json!({"processes": [run("l2", "web", None), run("l3", "api", None)]});
    app.rebuild_items();
    assert_eq!(app.shown().unwrap()["id"], "l3");
}

#[test]
fn a_start_of_another_folders_target_shows_its_new_run() {
    let mut app = pane_showing("e1");
    *app.history[0].at_mut("dir") = json!("/other");
    app.rebuild_items();
    app.starting.push((app.current().unwrap(), vec![]));
    let ran = answer(&app, None);
    app.on_ran(&ran);
    let mut theirs = run("o1", "api", None);
    *theirs.at_mut("dir") = json!("/other");
    app.status.at_mut("processes").as_array_mut().unwrap().push(theirs);
    app.rebuild_items();
    assert_eq!(app.shown().unwrap()["id"], "o1", "not `l1`, this folder's `api`");
}

#[test]
fn s_on_an_ended_run_leaves_the_live_run_of_the_same_target_alone() {
    for (focus, container) in [
        (Focus::Running, ContainerTab::Logs),
        (Focus::Logs, ContainerTab::Logs),
        (Focus::Logs, ContainerTab::Tests),
        (Focus::Logs, ContainerTab::Problems { from_tests: false }),
    ] {
        let mut app = pane_showing("e1");
        (app.focus, app.container) = (focus, container);
        _ = app.key(KeyCode::Char('s'));
        assert_eq!(app.msg, "this run of api has ended");
    }
}
