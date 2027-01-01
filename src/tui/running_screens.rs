use super::recent_tests::{click, drawn, shows};
use super::screens::{HEIGHT, check, empty, run, shop, shop_with, status, with, with_logs};
use super::testkit::{asks, loaded_log, loaded_results};
use super::{Act, App, Focus, RECENT_STEP, Recent, RunSel};
use crate::daemon::At as _;
use ratatui_crossterm::crossterm::event::KeyCode;
use serde_json::{Value, json};

#[test]
fn a_hidden_sidebar() {
    let mut app = with_logs();
    app.sidebar = false;
    app.focus = Focus::Logs;
    check("sidebar_hidden", &mut app, HEIGHT);
    let mut idle = empty();
    idle.sidebar = false;
    check("sidebar_hidden_none", &mut idle, HEIGHT);
}

#[test]
fn the_recent_runs() {
    let idle = with(status(), &json!({"processes": [], "leases": [], "queue": []}));
    let sources = [("recent", status()), ("recent_nothing_live", idle)];
    for (name, status) in sources {
        let mut app = shop_with("core1", &status);
        app.history.extend([
            run(
                "api0",
                "api",
                185,
                30,
                &json!({"dir": "/w/shop-fix", "state": "crashed",
                "signal": 9_i32, "branch": "feature/export"}),
            ),
            run(
                "ios0",
                "ShopApp",
                300,
                2,
                &json!({"kind": "app", "state": "exited",
                "code": 0_i32, "scope": "build-only"}),
            ),
            run("blog0", "site", 1, 2, &json!({"dir": "/w/blog", "state": "exited"})),
            run("e2e0", "e2e", 4000, 2, &json!({"kind": "test", "state": "timed-out"})),
        ]);
        app.focus = Focus::Running;
        app.rebuild_items();
        check(&format!("{name}_folded"), &mut app, HEIGHT + 1);
        app.recent = Recent::Open(6);
        app.rebuild_items();
        check(&format!("{name}_open"), &mut app, HEIGHT + 1);
    }
}

#[test]
fn a_waiting_run_of_another_worktree_says_its_folder_and_what_it_waits_for() {
    let long = "shop.fix-the-export-of-orders";
    let holder = "claude:0b9d6f0e-6c1c-4c53-9a53-3f1f7f0f2d11";
    let waits = "waits for a build slot";
    for (target, folder, start) in [
        ("api", "fix", "fix"),
        ("api", long, "shop.fix-the"),
        ("shop-integration-tests", long, "shop.fix-the"),
    ] {
        let waiting = json!({"holder": holder, "state": "queued", "awaits_slot": true});
        let three = own_nested_and_other(target, folder, &waiting);
        for width in [100, 120] {
            let mut app = shop_with("core1", &with(status(), &three));
            let rows = drawn(&mut app, (width, HEIGHT));
            let name = format!(" {target} [waiting]");
            let at: Vec<usize> = (0..rows.len()).filter(|row| rows[*row].contains(&name)).collect();
            assert_eq!(at.len(), 3, "{width}: {rows:#?}");
            assert!(rows[at[0] + 1].contains(waits), "{width}, own: {rows:#?}");
            for run in &at[1..] {
                assert!(rows[run + 1].contains(folder), "{width}, its folder: {rows:#?}");
                assert!(rows[run + 2].contains(waits), "{width}, what it waits for: {rows:#?}");
            }
            let mut last = vec![String::new(); at[2]];
            last.push(rows[at[2]].clone());
            app.report_data = Some(("other1".into(), loaded_results(json!({}))));
            app.log = Some(loaded_log("other1"));
            click(&mut app, &last, &name);
            assert_eq!(
                app.run.as_deref(),
                Some("other1"),
                "{width}: a click hits the run it shows"
            );
        }
        for width in [60, 99] {
            let mut app = shop_with("core1", &with(status(), &three));
            let rows = drawn(&mut app, (width, HEIGHT));
            let shown = format!(" {target} [waiting] {start}");
            let found = rows.iter().filter(|row| row.contains(&shown)).count();
            assert_eq!(found, 2, "{width}, their folder: {rows:#?}");
        }
    }
}

#[test]
fn a_running_run_of_another_worktree_says_its_folder_whoever_holds_it() {
    let long = "shop.fix-the-export-of-orders";
    let uuid = "claude:0b9d6f0e-6c1c-4c53-9a53-3f1f7f0f2d11";
    let uuid_end = "\u{2026}0e-6c1c-4c53-9a53-3f1f7f0f2d11";
    let longer = "shop.fix-the-export-of-orders-by-week";
    for (folder, holder, own, line) in [
        ("fix", "t2:p1", "t2:p1", "fix \u{b7} t2:p1"),
        ("fix", uuid, uuid_end, "fix \u{b7} claude:0b9d6f0e-6c1c-4c5\u{2026}"),
        (long, "t2:p1", "t2:p1", "shop.fix-the-export-of-orders \u{2026}"),
        (long, uuid, uuid_end, "shop.fix-the-export-of-orders \u{2026}"),
        (longer, uuid, uuid_end, "\u{2026}x-the-export-of-orders-by-week"),
    ] {
        for target in ["api", "shop-integration-tests"] {
            let running = json!({"holder": holder, "state": "running"});
            let three = own_nested_and_other(target, folder, &running);
            let name = format!(" {target} [running]");
            for width in [100, 120] {
                let mut app = shop_with("core1", &with(status(), &three));
                let rows: Vec<String> = drawn(&mut app, (width, HEIGHT))
                    .iter()
                    .map(|row| row.chars().skip(1).take(34).collect())
                    .collect();
                let at: Vec<usize> =
                    (0..rows.len()).filter(|row| rows[*row].starts_with(&name)).collect();
                assert_eq!(at.len(), 3, "{width}: {rows:#?}");
                assert_eq!(rows[at[0] + 1].trim_end(), format!("   {own}"), "{width}, own");
                for run in &at[1..] {
                    assert_eq!(rows[run + 1].trim_end(), format!("   {line}"), "{width}");
                    assert_eq!(rows[run + 2].trim_end(), "", "{width}, no third line: {rows:#?}");
                }
            }
            for width in [60, 99] {
                let mut app = shop_with("core1", &with(status(), &three));
                let rows = drawn(&mut app, (width, HEIGHT));
                let start: String = folder.chars().take(12).collect();
                let shown = format!("{name} {start}");
                let found = rows.iter().filter(|row| row.contains(&shown)).count();
                assert_eq!(found, 2, "{width}, their folder: {rows:#?}");
            }
        }
    }
}

/// `processes`: a live `target` of the pane's repo, of its worktree `folder` inside it, and of
/// another project's `folder`, each with `extra`.
fn own_nested_and_other(target: &str, folder: &str, extra: &Value) -> Value {
    let live = |id: &str, worktree: &str, repo: &str| {
        let place = json!({"dir": worktree, "worktree": worktree, "repo": repo, "ended_at": null});
        run(id, target, 1, 0, &with(place, extra))
    };
    json!({"processes": [
        live("own1", "/w/shop", "/w/shop/.git"),
        live("nested1", &format!("/w/shop/.claude/worktrees/{folder}"), "/w/shop/.git"),
        live("other1", &format!("/w/{folder}"), "/w/other/.git"),
    ]})
}

#[test]
fn a_selected_dib() {
    let mut app = shop("api1");
    app.focus = Focus::Running;
    for (name, id) in [("own", 7), ("other_run", 8), ("alone", 9)] {
        app.run_sel = RunSel::Dib(id);
        check(&format!("dib_{name}"), &mut app, HEIGHT);
    }
}

#[test]
fn nothing_running_held_or_ended() {
    let mut app = empty();
    app.fetching = true;
    app.on_event(&json!({"event": "status", "data": {"processes": [], "leases": [], "queue": []}}));
    check("running_none", &mut app, HEIGHT);
}

/// Without the lease `id`, as a `status` event says it.
fn without_dib(app: &mut App, id: u64) {
    let mut status = app.status.clone();
    let leases = status.at_mut("leases").as_array_mut().unwrap();
    leases.retain(|lease| lease["id"] != id);
    app.fetching = true;
    app.on_event(&json!({"event": "status", "data": status}));
}

#[test]
fn four_goes_through_every_dib_and_keeps_what_s_stops() {
    let mut app = shop("api1");
    app.sidebar = false;
    let on_show = |pane: &App| (pane.run.clone(), pane.log_id().map(String::from), pane.current());
    let before = on_show(&app);
    for id in [11, 7, 8, 12, 9, 10, 11] {
        _ = app.key(KeyCode::Char('4'));
        assert_eq!(app.run_sel, RunSel::Dib(id), "the next dib, from the top after the last");
        assert!(app.sidebar && app.focus == Focus::Running, "the list shows and has the keys");
        assert!(on_show(&app) == before, "dib {id} keeps the run on show");
        assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
    }

    let mut ended = shop("web0");
    _ = ended.key(KeyCode::Char('4'));
    _ = ended.key(KeyCode::Char('s'));
    assert_eq!(ended.msg, "this run of web has ended", "s is about the header's run");
}

#[test]
fn a_dib_that_vanished_is_neither_released_nor_renewed_and_no_other_is_selected() {
    for key in ['x', 'n'] {
        let mut app = shop("api1");
        app.act(Act::Lease(8));
        without_dib(&mut app, 8);
        assert_eq!(app.run_sel, RunSel::Dib(8), "the selection doesn't slide to another dib");
        _ = app.key(KeyCode::Char(key));
        assert_eq!(app.msg, "that dib is already gone", "{key}");
        assert_eq!(app.run_sel, RunSel::Shown, "{key}: the selection is dropped");
        app.msg.clear();
        _ = app.key(KeyCode::Char('x'));
        assert_eq!(app.msg, "", "x without a selected dib does nothing");
    }
}

#[test]
fn a_selected_dib_stays_selected_when_the_rows_above_it_go() {
    let mut app = shop("api1");
    app.act(Act::Lease(9));
    without_dib(&mut app, 11);
    without_dib(&mut app, 8);
    let selected = app.sel_row().and_then(|row| app.running[row].dib());
    assert_eq!(selected, Some(9), "the row follows the dib");
}

#[test]
fn the_bottom_line_says_what_x_stops_and_deletes_before_it_is_pressed() {
    for (id, keys) in [
        (7, "x release, stops api, deletes the database"),
        (8, "x release, stops ShopApp, deletes the simulator"),
        (9, "x release  n renew 2h"),
        (10, "x release  n renew 2h"),
        (12, "x release, stops web  n renew 2h"),
    ] {
        for size in [(120, HEIGHT), (60, HEIGHT)] {
            let mut app = shop("api1");
            app.act(Act::Lease(id));
            let rows = drawn(&mut app, size);
            assert!(rows.last().unwrap().contains(keys), "{size:?}, dib {id}: {rows:#?}");
        }
    }
}

#[test]
fn what_a_release_did_names_a_live_run_only() {
    let mut app = shop("api1");
    let said = |pane: &App| pane.release_also(pane.lease(8).unwrap(), "stopped", "deleted");
    assert_eq!(said(&app), ", stopped ShopApp, deleted the simulator");
    for proc in app.status.at_mut("processes").as_array_mut().unwrap() {
        *proc.at_mut("ended_at") = json!(1_i32);
    }
    assert_eq!(said(&app), ", deleted the simulator", "an ended run isn't stopped again");
}

#[test]
fn a_click_on_the_keys_of_a_selected_dib_presses_them() {
    for keys in ["x release", "n renew"] {
        for size in [(120, HEIGHT), (60, HEIGHT)] {
            let mut app = shop("api1");
            app.act(Act::Lease(12));
            let rows = drawn(&mut app, size);
            assert!(rows.last().unwrap().contains(keys), "the bottom line has it: {rows:#?}");
            app.status = Value::Null;
            for (at, line) in rows.iter().enumerate().filter(|(_, line)| line.contains(keys)) {
                let mut only = vec![String::new(); at];
                only.push(line.clone());
                app.msg.clear();
                click(&mut app, &only, keys);
                assert_eq!(app.msg, "that dib is already gone", "{size:?}: {line}");
            }
        }
    }
}

#[test]
fn what_x_stops_and_deletes_stands_before_a_notice() {
    let mut app = shop("api1");
    app.act(Act::Lease(8));
    app.msg = "renewed iPhone 17 \u{b7} 26.1 for 2h".into();
    let narrow = drawn(&mut app, (60, HEIGHT));
    let release = "x release, stops ShopApp, deletes the simulator";
    assert!(narrow.last().unwrap().starts_with(release), "{narrow:#?}");
    let wide = drawn(&mut app, (120, HEIGHT));
    let all = format!("{release}  \u{2502}  {}  \u{2502}  n renew 2h", app.msg);
    assert!(wide.last().unwrap().starts_with(&all), "{wide:#?}");
}

#[test]
fn the_bottom_line_offers_no_moves_when_no_run_is_listed() {
    let mut app = shop_with("core1", &with(status(), &json!({"processes": []})));
    app.act(Act::Lease(9));
    let selected = drawn(&mut app, (120, HEIGHT));
    assert!(selected.last().unwrap().contains("4 next dib"), "{selected:#?}");
    _ = app.key(KeyCode::Esc);
    let dropped = drawn(&mut app, (120, HEIGHT));
    assert!(dropped.last().unwrap().contains("tab next"), "{dropped:#?}");
    for rows in [selected, dropped] {
        let line = rows.last().unwrap();
        assert!(!line.contains('\u{2191}') && !line.contains('\u{2190}'), "{line}");
    }
}

#[test]
fn while_the_daemon_is_gone_keys_act_on_the_dib_and_the_run_that_were_picked() {
    let gone = || {
        let mut app = shop("api1");
        app.act(Act::Lease(8));
        app.on_event(&json!({"event": "gone"}));
        assert_eq!(app.run_sel, RunSel::Dib(8), "the dib stays selected");
        app
    };
    for (key, method) in [('x', "lease.release"), ('n', "lease.renew")] {
        let press = |pane: &mut App| _ = pane.key(KeyCode::Char(key));
        assert!(asks(&mut gone(), method, press), "{key} is sent");
    }
    let three = own_nested_and_other("api", "fix", &json!({"state": "running"}));
    let mut other = shop_with("other1", &with(status(), &three));
    let picked = other.current();
    other.on_event(&json!({"event": "gone"}));
    assert!(other.current() == picked, "s and r are about the picked run, not the target");
    assert!(other.r_restarts(), "which ran when the daemon went");
    assert_eq!(other.shown().unwrap()["id"], "other1", "s stops that run");
}

#[test]
fn a_dib_stays_selected_when_the_same_daemon_is_back_but_not_with_another_one() {
    for (pid, selected) in [(1_i32, RunSel::Dib(8)), (2_i32, RunSel::Shown)] {
        let mut app = shop("api1");
        app.fetching = true;
        *app.status.at_mut("pid") = json!(1_i32);
        let mut back = app.status.clone();
        *back.at_mut("pid") = json!(pid);
        app.act(Act::Lease(8));
        app.on_event(&json!({"event": "gone"}));
        let applies = |pane: &mut App| pane.on_event(&json!({"event": "status", "data": back}));
        assert!(asks(&mut app, "logs", applies), "the log may have missed records");
        assert!(app.lease(8).is_some(), "it has a dib of that number");
        assert_eq!(app.run_sel, selected, "the daemon's pid was 1 and is {pid}");
    }
}

#[test]
fn a_pane_with_one_line_of_the_list_selects_no_dib_and_keeps_the_setting() {
    let mut app = shop("web0");
    app.act(Act::Lease(8));
    let rows = drawn(&mut app, (60, 10));
    assert!(shows(&rows, "\u{25b8} running"), "one line of the list: {rows:#?}");
    assert_eq!(app.run_sel, RunSel::Shown, "a dib out of sight isn't selected");
    for key in ['4', 'z'] {
        app.msg.clear();
        _ = app.key(KeyCode::Char(key));
        assert_eq!(app.msg, "the pane is too short for the running list", "{key}");
        assert_eq!(app.run_sel, RunSel::Shown, "{key} selects nothing");
        assert!(app.sidebar, "{key} keeps the setting");
    }
    _ = app.key(KeyCode::Char('s'));
    assert_eq!(app.msg, "this run of web has ended", "s is about the header's run");
}

#[test]
fn a_pane_with_one_line_of_the_list_leaves_recent_as_it_is() {
    for kept in [Recent::Folded, Recent::Open(RECENT_STEP)] {
        let mut app = shop("web0");
        app.recent = kept;
        app.focus = Focus::Logs;
        drop(drawn(&mut app, (60, 10)));
        _ = app.key(KeyCode::Char('3'));
        assert_eq!(app.msg, "the pane is too short for the running list");
        assert!(app.recent == kept, "what tui.json remembers stays");
        assert!(app.focus == Focus::Logs, "the focus stays");
    }
}

#[test]
fn a_very_short_pane_leaves_the_list_out() {
    let mut app = shop("api1");
    let rows = drawn(&mut app, (60, 8));
    assert!(!shows(&rows, "\u{25b8} running"), "the rows are the content's: {rows:#?}");
}

#[test]
fn moving_and_esc_leave_the_dibs_out() {
    let mut app = shop("api1");
    app.act(Act::Lease(8));
    _ = app.key(KeyCode::Esc);
    assert_eq!(app.run_sel, RunSel::Shown, "esc goes back to the run on show");
    app.act(Act::Lease(8));
    app.report_data = Some(("web1".into(), loaded_results(json!({}))));
    app.log = Some(loaded_log("web1"));
    _ = app.key(KeyCode::Down);
    assert_eq!(app.run.as_deref(), Some("web1"), "down from a dib: the next run");
    assert_eq!(app.run_sel, RunSel::Shown, "which is selected instead of the dib");
}
