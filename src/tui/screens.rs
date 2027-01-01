use super::sidebar::no_targets;
use super::testkit::{action, loaded_log, loaded_results};
use super::{Act, App, ContainerTab, Expanded, Focus, Input, Item, Meta, Prompt, Results, TestRow};
use crate::STALE;
use crate::daemon::{At as _, now_ms};
use crate::eco::Level;
use insta::assert_snapshot;
use ratatui_core::backend::TestBackend;
use ratatui_core::layout::Position;
use ratatui_core::terminal::Terminal;
use ratatui_crossterm::crossterm::event::KeyCode;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::env;
use std::mem;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{LazyLock, mpsc};
use std::time::Duration;

const ROOT: &str = "/w/shop";
pub(super) const HEIGHT: u16 = 34;
const LOG_START: u64 = 45_240_000;
static STARTED: LazyLock<u64> = LazyLock::new(now_ms);

pub(super) fn check(name: &str, app: &mut App, height: u16) {
    for (size, width) in [("wide", 120), ("narrow", 60)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        _ = terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_snapshot!(format!("{name}_{size}"), terminal.backend());
    }
}

fn screen(app: &mut App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(120, HEIGHT)).unwrap();
    _ = terminal.draw(|frame| app.draw(frame)).unwrap();
    terminal.backend().to_string()
}

fn ago(minutes: u64) -> u64 {
    let into_the_minute = 1000;
    STARTED.saturating_sub(minutes.saturating_mul(60_000).saturating_add(into_the_minute))
}

fn target(name: &str, ecosystem: &str, kind: &str) -> Value {
    json!({"name": name, "ecosystem": ecosystem, "dir": ROOT, "kind": kind, "package": null,
        "needs_port": false, "port": null, "target_dir": null})
}

pub(super) fn with(mut base: Value, extra: &Value) -> Value {
    base.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
    base
}

fn proc(id: &str, name: &str, minutes: u64, extra: &Value) -> Value {
    let base = json!({"id": id, "target": name, "dir": ROOT, "kind": "binary", "pid": 4242_i32,
        "holder": "t1:p1", "agent": null, "state": "running", "since": ago(minutes),
        "ended_at": null});
    with(base, extra)
}

pub(super) fn run(id: &str, name: &str, minutes: u64, took: u64, extra: &Value) -> Value {
    let ended = json!({"ended_at": ago(minutes)});
    with(proc(id, name, minutes.saturating_add(took), &ended), extra)
}

pub(super) fn status() -> Value {
    json!({
        "processes": [
            proc("api1", "api", 12, &json!({"port": 3001_i32, "leases": [11_i32, 7_i32]})),
            proc("ios1", "ShopApp", 2, &json!({
                "kind": "app", "holder": "t1:p2", "agent": "claude", "state": "building",
                "leases": [8_i32],
                "progress": {"done": 42_i32, "total": 130_i32, "unit": "files",
                    "targets": {"started": 3_i32, "total": 7_i32}},
                "simulator": {"name": "collie-1", "device": "iPhone 17", "runtime": "iOS 26.1"}
            })),
            proc("lint1", "lint", 14, &json!({"kind": "exec", "output_at": ago(7)})),
            proc("web1", "web", 95, &json!({
                "dir": "/w/shop-fix", "holder": "t2:p1", "agent": "codex", "port": 5173_i32,
                "leases": [12_i32]
            })),
            proc("site1", "site-tests", 1, &json!({
                "dir": "/w/blog", "kind": "test", "holder": "claude:s1", "state": "queued",
                "awaits_slot": true
            })),
        ],
        "leases": [
            {"id": 7_i32, "resource": "postgres", "port": 54320_i32, "holder": "t1:p1",
                "agent": null, "acquired_at": ago(20), "service": {"url": "postgres://"}},
            {"id": 8_i32, "resource": "simulator", "holder": "t1:p2", "agent": "claude",
                "acquired_at": ago(2),
                "simulator": {"name": "collie-1", "device": "iPhone 17", "runtime": "iOS 26.1"}},
            {"id": 9_i32, "resource": "port", "port": 3002_i32, "holder": "t2:p1",
                "agent": "codex", "acquired_at": ago(61)},
            {"id": 10_i32, "resource": "build", "name": "release", "holder": "t1:p2",
                "agent": "claude", "acquired_at": ago(2)},
            {"id": 11_i32, "resource": "port", "port": 3001_i32, "holder": "t1:p1",
                "agent": null, "acquired_at": ago(12)},
            {"id": 12_i32, "resource": "port", "port": 5173_i32, "holder": "t2:p1",
                "agent": "codex", "acquired_at": ago(95)},
        ],
        "queue": [
            {"holder": "claude:s1", "agent": null, "resource": "build", "name": "site-tests",
                "process": "site1"},
            {"holder": "t2:p1", "agent": "codex", "resource": "port", "preferred": 3001_i32},
        ],
        "builds": {"cap": 3_i32, "running": ["ios1", "lint1", "dibs:10"], "short_of": "memory",
            "remote": {"host": "macmini", "cap": 2_i32, "running": 1_i32, "queued": 0_i32}},
    })
}

fn history() -> Vec<Value> {
    vec![
        run("web0", "web", 3000, 45, &json!({"dir": "/w/shop-fix", "state": "stopped"})),
        run(
            "core1",
            "Core",
            180,
            3,
            &json!({"kind": "build", "state": "failed", "code": 65_i32, "scope": "build-only"}),
        ),
        run(
            "rust1",
            "shop-tests",
            35,
            2,
            &json!({"kind": "test", "state": "failed", "code": 101_i32, "scope": "some-tests",
                "tests": {"passed": 3_i32, "failed": 2_i32, "skipped": 1_i32,
                    "duration_ms": 1840_i32}}),
        ),
        run("fmt1", "fmt", 9, 0, &json!({"kind": "exec", "state": "exited", "code": 0_i32})),
    ]
}

fn results() -> Value {
    json!({"sep": "::", "tests": [
        {"id": "cart::totals::adds_tax", "name": "adds_tax",
            "path": ["cart", "totals", "adds_tax"], "status": "failed", "duration_ms": 320_i32,
            "process": "rust1", "failure": {
                "message": "assertion `left == right` failed\n  left: 119\n right: 121",
                "file": "/w/shop/src/cart.rs", "line": 88_i32, "cursor": "rust1@10"}},
        {"id": "cart::totals::rounds_half_up", "name": "rounds_half_up",
            "path": ["cart", "totals", "rounds_half_up"],
            "status": "passed", "duration_ms": 12_i32, "process": "rust1"},
        {"id": "cart::empties", "name": "empties", "path": ["cart", "empties"],
            "status": "passed", "duration_ms": 4_i32, "process": "rust1"},
        {"id": "login::rejects_an_expired_token", "name": "rejects_an_expired_token",
            "path": ["login", "rejects_an_expired_token"],
            "status": "failed", "duration_ms": 1500_i32, "process": "rust1",
            "failure": {"message": "called `Option::unwrap()` on a `None` value"}},
        {"id": "login::accepts", "name": "accepts", "path": ["login", "accepts"],
            "status": "passed", "process": "rust1"},
        {"id": "money::parses", "name": "parses", "path": ["money", "parses"],
            "status": "skipped", "process": "rust1"},
    ]})
}

fn problems() -> Value {
    json!({
        "totals": {"error": 1_i32, "warning": 2_i32, "lint": 1_i32, "todo": 1_i32},
        "new_totals": {"error": 1_i32, "warning": 1_i32},
        "scan": {"scanned_at": ago(4)},
        "base": {"ref": "origin/main", "builds": {
            "Core": null,
            "ShopApp": {"ended_at": ago(300), "added": {"error": 1_i32, "warning": 1_i32},
                "fixed": {"warning": 3_i32}}
        }},
        "items": [
            {"path": "Sources/Cart/CartView.swift", "line": 41_i32, "kind": "error", "new": true,
                "message": "cannot find 'total' in scope",
                "sources": [{"target": "Core", "ended_at": ago(6)}]},
            {"path": "Sources/Cart/CartView.swift", "line": 12_i32, "kind": "warning",
                "new": true, "message": "variable 'cart' was never mutated",
                "sources": [{"target": "Core", "ended_at": ago(6)}]},
            {"path": "src/money.rs", "line": 7_i32, "kind": "warning", "new": false,
                "message": "unused variable: `currency`",
                "sources": [{"target": "lint", "ended_at": ago(50)}]},
            {"path": "src/money.rs", "line": 90_i32, "kind": "lint", "new": false,
                "rule": "clippy::float_cmp", "message": "strict comparison of `f32` or `f64`",
                "sources": [{"target": "lint", "ended_at": ago(50)}]},
            {"path": "src/cart.rs", "line": 3_i32, "kind": "todo", "tag": "TODO", "new": false,
                "message": "read the tax rate from the config", "sources": [{}]},
        ],
    })
}

pub(super) fn shop_with(shown: &str, status: &Value) -> App {
    let mut app = empty();
    app.local = [
        target("api", "cargo", "binary"),
        target("web", "node", "script"),
        target("ShopApp", "xcode", "app"),
        target("shop-tests", "cargo", "test"),
        target("e2e", "node", "test"),
        target("Core", "xcode", "build"),
    ]
    .into_iter()
    .map(|target| serde_json::from_value(target).unwrap())
    .collect();
    let git = |dir: &str| Some(PathBuf::from(dir).join(".git"));
    app.repos.borrow_mut().extend([
        (ROOT.into(), git(ROOT)),
        ("/w/shop-fix".into(), git(ROOT)),
        ("/w/blog".into(), git("/w/blog")),
    ]);
    app.history = history();
    let newest = ("rust1".into(), loaded_results(results()));
    drop(app.results.insert("shop-tests".into(), newest));
    let own = if shown == "rust1" { results() } else { Value::Null };
    app.report_data = Some((shown.into(), loaded_results(own)));
    app.problems = problems();
    app.fetching = true;
    app.log = Some(loaded_log(shown));
    // Not the first status since a reconnect, which asks for the log again.
    app.status = status.clone();
    app.run = (shown != "api1").then(|| shown.into());
    app.no_targets = String::new();
    app.on_event(&json!({"event": "status", "data": status}));
    app.fetching = false;
    assert_eq!(app.log_id(), Some(shown), "the pane shows the process it was given");
    assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
    app
}

pub(super) fn shop(shown: &str) -> App {
    shop_with(shown, &status())
}

fn shop_showing(proc: &Value) -> App {
    let one = with(status(), &json!({"processes": [proc]}));
    shop_with(proc["id"].as_str().unwrap(), &one)
}

pub(super) fn empty() -> App {
    let mut app = App::new(mpsc::channel().0, ROOT.into());
    app.meta = Meta::default();
    app.sidebar = true;
    app.utc_offset = 0;
    app.no_targets = no_targets(Path::new(ROOT), "");
    app
}

fn log(app: &mut App, second: u64, source: &str, level: &str, line: &str) {
    let ts = LOG_START.saturating_add(second.saturating_mul(1000));
    let data = json!({"process": app.log_id(), "ts": ts, "source": source, "level": level,
        "line": line});
    app.on_event(&json!({"event": "log", "data": data}));
}

pub(super) fn with_logs() -> App {
    let mut app = shop("api1");
    log(&mut app, 0, "build", "info", "   Compiling shop v0.4.0 (/w/shop)");
    let unused = "warning: unused variable: `currency`\n --> src/money.rs:7:9\n  |\n\
        7 |     let currency = 1;";
    log(&mut app, 1, "build", "warn", unused);
    log(&mut app, 3, "stdout", "info", "listening on 127.0.0.1:3001");
    log(&mut app, 5, "stdout", "info", "GET /cart 200 in 4 ms");
    app.view.push(None);
    log(&mut app, 8, "stdout", "info", "POST /cart/checkout 500 in 31 ms");
    let failed = "checkout failed: the payment provider at \
        https://payments.example.com/v2/charges answered 503 Service Unavailable, giving up after \
        3 tries";
    log(&mut app, 8, "stderr", "error", failed);
    app
}

fn with_sim(choice: Value) -> App {
    let mut app = shop("ios1");
    app.runtimes = Some(vec![
        json!({"id": "r26", "name": "iOS 26.1", "devices": [
            {"id": "d1", "name": "iPhone 17"}, {"id": "d2", "name": "iPhone 17 Pro"},
            {"id": "d3", "name": "iPad Air 11-inch"}
        ]}),
        json!({"id": "r18", "name": "iOS 18.6", "devices": []}),
    ]);
    app.physical = vec![
        json!({"udid": "u1", "name": "Test iPhone", "os": "iOS 26.1", "state": "connected"}),
        json!({"udid": "u2", "name": "Old iPad", "os": "iOS 18.6", "state": "unavailable"}),
    ];
    app.sel = app.items.get(2).cloned();
    drop(app.sim.insert("ShopApp".into(), choice));
    app
}

fn iphone() -> Value {
    json!({"runtime": "r26", "runtime_name": "iOS 26.1", "device": "d1",
        "device_name": "iPhone 17", "default": true, "head": false, "slim": ["maps"]})
}

#[test]
fn the_target_list() {
    let mut app = shop("api1");
    app.pins = ["ShopApp", "api"]
        .map(|name| Item {
            name: name.into(),
            dir: ROOT.into(),
            local: true,
        })
        .into();
    app.rebuild_items();
    _ = app.key(KeyCode::Char('1'));
    check("target_list", &mut app, HEIGHT);
    for ch in "op".chars() {
        _ = app.key(KeyCode::Char(ch));
    }
    check("target_list_filtered", &mut app, HEIGHT);
    _ = app.key(KeyCode::Char('j'));
    check("target_list_no_match", &mut app, HEIGHT);
}

#[test]
fn the_target_list_without_targets() {
    let mut app = empty();
    _ = app.key(KeyCode::Char('1'));
    check("target_list_none", &mut app, HEIGHT);
    app.no_targets = "Project.swift found, run `tuist generate`".into();
    check("target_list_none_tuist", &mut app, HEIGHT);
    _ = app.key(KeyCode::Enter);
    assert_eq!(app.msg, app.no_targets, "enter gives the reason the list shows");
}

#[test]
fn only_a_chosen_target_replaces_the_run_on_show() {
    let mut app = shop("web0");
    let shown = |pane: &App| (pane.run.clone(), pane.current().unwrap().name);
    let before = shown(&app);
    for code in [
        KeyCode::Char('1'),
        KeyCode::Char('e'),
        KeyCode::Down,
        KeyCode::Esc,
    ] {
        _ = app.key(code);
        assert_eq!(shown(&app), before, "{code:?} keeps the run on show");
    }
    assert!(app.input.is_none(), "esc closes the list");
    for digit in ['2', '3', '4'] {
        _ = app.key(KeyCode::Char(digit));
        assert_eq!(shown(&app), before, "{digit} keeps the run on show");
    }
    assert_eq!(mem::take(&mut app.msg), "web has no tests", "2 says why it opens nothing");

    for ch in "1E2E".chars() {
        _ = app.key(KeyCode::Char(ch));
    }
    _ = app.key(KeyCode::Enter);
    assert_eq!(shown(&app), (None, "e2e".into()), "enter shows the target");
    assert!(app.input.is_none(), "enter closes the list");
    assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
}

#[test]
fn the_highlight_stays_on_its_target_when_the_list_is_read_again() {
    let mut app = shop("api1");
    _ = app.key(KeyCode::Char('1'));
    _ = app.key(KeyCode::Down);
    let highlighted = |pane: &App| match &pane.input {
        Some(Input::Targets { rows, pick: Some(pick), .. }) => (*pick, rows[*pick].0.name.clone()),
        _ => panic!("no highlighted target"),
    };
    assert_eq!(highlighted(&app), (1, "web".into()));
    app.pins = vec![Item {
        name: "ShopApp".into(),
        dir: ROOT.into(),
        local: true,
    }];
    app.rebuild_items();
    assert_eq!(highlighted(&app), (2, "web".into()), "a pin moved a row above it");
}

#[test]
fn enter_chooses_nothing_once_the_highlighted_target_is_gone() {
    let mut app = shop("api1");
    _ = app.key(KeyCode::Char('1'));
    _ = app.key(KeyCode::Down);
    app.local.retain(|target| target.name != "web");
    app.rebuild_items();
    assert_eq!(app.highlighted(), None, "not the row that took its place");
    _ = app.key(KeyCode::Enter);
    assert!(app.list_open(), "enter leaves the list open");
    assert_eq!(app.current().unwrap().name, "api", "enter chose nothing");
    assert!(app.msg.contains("is gone"), "enter says why: {}", app.msg);
    _ = app.key(KeyCode::Down);
    assert_eq!(app.highlighted(), Some(0), "moving highlights a row again");
}

#[test]
fn enter_says_no_match_once_the_only_match_is_gone() {
    let mut app = shop("api1");
    for ch in "1web".chars() {
        _ = app.key(KeyCode::Char(ch));
    }
    app.local.retain(|target| target.name != "web");
    app.rebuild_items();
    _ = app.key(KeyCode::Enter);
    assert!(app.list_open(), "enter leaves the list open");
    assert_eq!(app.msg, "no target matching \"web\"");
}

#[test]
fn choosing_a_target_leaves_the_test_of_another() {
    let mut app = shop("rust1");
    for code in [KeyCode::Char('2'), KeyCode::Down] {
        _ = app.key(code);
    }
    assert_eq!(app.r_runs().unwrap().1, ["cart::totals::adds_tax"]);
    for ch in "1web".chars() {
        _ = app.key(KeyCode::Char(ch));
    }
    _ = app.key(KeyCode::Enter);
    assert_eq!(app.current().unwrap().name, "web");
    assert!(app.container == ContainerTab::Logs, "web has no tests");
    let only = app.r_runs().unwrap().1;
    assert_eq!(only, Vec::<String>::new(), "r would run the test of shop-tests on web");
    assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
}

#[test]
fn r_runs_the_marked_tests_else_the_selected_failure_else_the_whole_target() {
    let failed = json!({"kind": "test", "state": "failed", "code": 101_i32,
        "tests": {"passed": 3_i32, "failed": 2_i32}});
    let mut app = shop_showing(&run("rust1", "shop-tests", 35, 2, &failed));
    for code in [KeyCode::Char('2'), KeyCode::Down, KeyCode::Down] {
        _ = app.key(code);
    }
    let selected = screen(&mut app);
    assert!(selected.contains(" rerun it (r) "), "the button reruns the failure: {selected}");
    assert!(selected.contains("r rerun it  t logs"), "so does the bottom line: {selected}");
    for ch in "1shop-t".chars() {
        _ = app.key(KeyCode::Char(ch));
    }
    _ = app.key(KeyCode::Enter);
    assert!(app.container == ContainerTab::Tests, "its results open");
    assert_eq!(app.r_runs(), Some(("run".into(), vec![])), "r runs the whole target");
    let whole = screen(&mut app);
    assert!(whole.contains(" run (r) "), "the button says so: {whole}");
    assert!(
        whole.contains("r run  F rerun failed  t logs"),
        "so does the bottom line: {whole}"
    );
    let mark = "login::rejects_an_expired_token";
    _ = app.marks.insert(format!("shop-tests\t{mark}"));
    for on_test in [false, true] {
        let marked = screen(&mut app);
        assert_eq!(app.r_runs().unwrap().1, [mark], "a failure selected: {on_test}");
        assert!(marked.contains(" run 1 marked (r) "), "the button says so: {marked}");
        assert!(marked.contains("r run 1 marked  "), "the bottom line says so: {marked}");
        _ = app.key(KeyCode::Down);
    }
    assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
}

#[test]
fn a_live_run_is_restarted_by_r_and_left_alone_by_shift_f() {
    let mut app = shop_showing(&proc("rust2", "shop-tests", 1, &json!({"kind": "test"})));
    _ = app.key(KeyCode::Char('2'));
    for (key, words) in [
        (KeyCode::Null, "restart"),
        (KeyCode::Down, "restart with it"),
        (KeyCode::Char(' '), "restart with 1 marked"),
    ] {
        _ = app.key(key);
        let shown = screen(&mut app);
        assert!(shown.contains(&format!(" {words} (r) ")), "the button, {words}: {shown}");
        assert!(shown.contains(&format!("  r {words}  ")), "the bottom line, {words}: {shown}");
        assert!(!shown.contains("(F)") && !shown.contains("F rerun"), "no F: {shown}");
        assert!(!shown.contains("enter open"), "the failures are of another run: {shown}");
    }
    _ = app.key(KeyCode::Char('F'));
    assert_eq!(app.msg, "this run isn't over: F reruns the failed tests once it is");
}

#[test]
fn the_tests_of_a_collie_exec_command_offer_no_rerun() {
    let failed = json!({"kind": "exec", "state": "failed", "code": 101_i32,
        "tests": {"passed": 3_i32, "failed": 2_i32}});
    let mut app = shop_showing(&run("one1", "one", 5, 1, &failed));
    app.report_data = Some(("one1".into(), loaded_results(results())));
    for code in [KeyCode::Char('2'), KeyCode::Down] {
        _ = app.key(code);
    }
    let shown = screen(&mut app);
    assert!(shown.contains("space mark  t logs"), "a failure is selected: {shown}");
    assert!(!shown.contains("(r)") && !shown.contains("(F)"), "no button reruns: {shown}");
}

#[test]
fn the_bottom_line_offers_enter_only_where_it_opens_something() {
    let mut app = shop("rust1");
    _ = app.key(KeyCode::Char('2'));
    _ = app.key(KeyCode::Char(' '));
    assert_eq!(mem::take(&mut app.msg), "no test selected to mark", "space says why");
    _ = app.open.insert("shop-tests\tcart".into());
    let failure = TestRow::Failure("shop-tests\tcart::totals::adds_tax".into(), 1);
    for (row, offered) in [
        (failure, "  enter open in logs"),
        (TestRow::Group("shop-tests\tcart".into()), "  enter fold"),
        (TestRow::Test("shop-tests\tcart::empties".into(), 1), ""),
    ] {
        app.test_sel = Some(row);
        let shown = screen(&mut app);
        assert!(shown.contains(&format!(" test{offered}  space mark")), "{offered}: {shown}");
    }
}

#[test]
fn an_empty_list_of_targets_keeps_the_tests_tab() {
    let mut app = shop("api1");
    for ch in "1e2e".chars() {
        _ = app.key(KeyCode::Char(ch));
    }
    for code in [KeyCode::Enter, KeyCode::Char('2')] {
        _ = app.key(code);
    }
    app.local.clear();
    app.rebuild_items();
    app.sync();
    assert!(app.container == ContainerTab::Tests, "the tab stays open");
    for code in [KeyCode::Char('t'), KeyCode::Char('2')] {
        _ = app.key(code);
    }
    assert!(app.container == ContainerTab::Tests, "2 opens it again");
    assert_eq!(app.msg, "", "and doesn't say that e2e has no tests");
}

#[test]
fn moving_through_the_whole_test_tree_keeps_the_header_and_what_s_stops() {
    let mut app = shop_showing(&proc("rust2", "shop-tests", 1, &json!({"kind": "test"})));
    let on_show = |pane: &mut App| {
        let header = screen(pane).lines().next().map(String::from);
        let log = pane.log_id().map(String::from);
        (header, pane.run.clone(), log, pane.current().unwrap().name)
    };
    let before = on_show(&mut app);
    _ = app.key(KeyCode::Char('2'));
    let mut rows = 0_usize;
    loop {
        let last = app.test_sel.clone();
        _ = app.key(KeyCode::Down);
        if app.test_sel == last {
            break;
        }
        rows = rows.saturating_add(1);
        _ = app.key(KeyCode::Right);
        assert_eq!(on_show(&mut app), before, "row {rows} keeps the run on show");
    }
    assert_eq!(rows, 12, "two failures, four groups and six tests");
}

#[test]
fn a_failure_of_another_run_leaves_the_run_on_show() {
    let mut app = shop_showing(&proc("rust2", "shop-tests", 1, &json!({"kind": "test"})));
    for code in [KeyCode::Char('2'), KeyCode::Down, KeyCode::Enter] {
        _ = app.key(code);
    }
    assert_eq!(app.log_id(), Some("rust2"), "the live run stays");
    assert!(app.container == ContainerTab::Tests, "the tests stay");
    assert!(app.msg.contains("another run"), "enter says why: {}", app.msg);
}

#[test]
fn marks_and_rerun_failed_are_of_the_target_on_show() {
    let mut app = shop("rust1");
    let other = json!({"sep": "/", "tests": [{"id": "logs_in", "name": "logs_in",
        "path": ["logs_in"], "status": "failed", "process": "e2e1"}]});
    drop(app.results.insert("e2e".into(), ("e2e1".into(), loaded_results(other))));
    _ = app.marks.insert("e2e\tlogs_in".into());
    assert_eq!(app.marked(), Vec::<String>::new(), "a mark of e2e isn't one of shop-tests");
    let failed = ["cart::totals::adds_tax", "login::rejects_an_expired_token"];
    assert_eq!(app.failed_ids(), failed, "F reruns the failed tests of shop-tests");
    for code in [KeyCode::Char('2'), KeyCode::Down, KeyCode::Char(' ')] {
        _ = app.key(code);
    }
    assert_eq!(app.marked(), ["cart::totals::adds_tax"], "space marks the selected failure");
    _ = app.key(KeyCode::Esc);
    assert_eq!(app.marked(), Vec::<String>::new(), "esc unmarks it");
    assert!(app.focus == Focus::Logs, "and stays on the tests");
}

#[test]
fn a_target_without_tests_keeps_its_logs_on_2_and_t() {
    for key in ['2', 't'] {
        let mut app = shop("api1");
        _ = app.key(KeyCode::Char(key));
        assert!(app.container == ContainerTab::Logs, "{key} stays on the logs");
        assert_eq!(app.msg, "api has no tests", "{key} says why");
    }
}

#[test]
fn a_pin_read_again_fetches_nothing_else() {
    let mut app = shop("api1");
    let mut targets = serde_json::to_value(&app.local).unwrap();
    *targets[0].at_mut("pinned") = json!(true);
    app.on_event(&json!({"event": "targets", "data": targets}));
    assert!(app.pins.iter().any(|it| it.name == "api"), "the pin shows");
    assert!(!app.fetching, "the problems aren't fetched again");
    assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
}

#[test]
fn a_star_is_a_click_area_of_its_own() {
    let mut app = shop("api1");
    _ = app.key(KeyCode::Char('1'));
    let mut terminal = Terminal::new(TestBackend::new(120, HEIGHT)).unwrap();
    _ = terminal.draw(|frame| app.draw(frame)).unwrap();
    let row = app.hits.iter().find(|(_, act)| matches!(act, Act::Pick(1))).unwrap().0;
    let clicked = |x: u16| {
        let at = Position::new(x, row.y);
        app.hits.iter().rev().find(|(rect, _)| rect.contains(at)).map(|(_, act)| act)
    };
    assert!(matches!(clicked(row.x), Some(Act::Pin(it)) if it.name == "web"), "the star");
    assert!(matches!(clicked(row.x + 4), Some(Act::Pick(1))), "the name");
}

#[test]
fn the_tests_tab() {
    let mut app = shop("rust1");
    for code in [KeyCode::Char('2'), KeyCode::Down] {
        _ = app.key(code);
    }
    check("tests", &mut app, HEIGHT);
    let keys = ["cart", "cart::totals", "login"];
    app.open.extend(keys.map(|key| format!("shop-tests\t{key}")));
    app.test_sel = Some(TestRow::Group("shop-tests\tcart::totals".into()));
    check("tests_open", &mut app, HEIGHT);
    _ = app.marks.insert("shop-tests\tcart::totals::adds_tax".into());
    check("tests_marked", &mut app, HEIGHT);
}

/// The keys of the test rows stored by a draw, which may be older than what `test_rows` gives.
fn drawn_rows(app: &mut App) -> Vec<String> {
    drop(screen(app));
    let built = app.tests_built.borrow();
    let rows = &built.as_ref().expect("a draw stores its rows").rows;
    rows.iter().map(|(_, row)| row.key.replace('\t', " ")).collect()
}

fn one_test(name: &str) -> Value {
    json!({"sep": "::", "tests": [{"id": name, "name": name, "path": [name],
        "status": "passed", "process": "rust1"}]})
}

#[test]
fn the_test_rows_follow_each_of_their_inputs_on_the_next_draw() {
    let mut app = shop("rust1");
    _ = app.key(KeyCode::Char('2'));
    let folded = [
        "shop-tests cart::totals::adds_tax",
        "shop-tests login::rejects_an_expired_token",
        "shop-tests cart",
        "shop-tests login",
        "shop-tests money",
    ];
    assert_eq!(drawn_rows(&mut app), folded);
    app.act(Act::Test(TestRow::Group("shop-tests\tlogin".into())));
    _ = app.key(KeyCode::Enter);
    let mut unfolded = folded.to_vec();
    drop(unfolded.splice(4..4, [folded[1], "shop-tests login::accepts"]));
    assert_eq!(drawn_rows(&mut app), unfolded, "enter opens a group");
    _ = app.key(KeyCode::Left);
    assert_eq!(drawn_rows(&mut app), folded, "left folds it");

    app.report_data = Some(("rust1".into(), loaded_results(one_test("again"))));
    assert_eq!(drawn_rows(&mut app), ["shop-tests again"], "the same run, fetched again");

    let shared: Rc<Value> = one_test("newest").into();
    for name in ["shop-tests", "e2e"] {
        let newest = ("rust1".into(), Results::Loaded(Rc::clone(&shared)));
        drop(app.results.insert(name.into(), newest));
    }
    assert_eq!(drawn_rows(&mut app), ["shop-tests again"], "the shown run keeps its own");
    (app.run, app.log) = (None, None);
    for name in ["shop-tests", "e2e"] {
        app.sel = app.items.iter().find(|it| it.name == name).cloned();
        assert_eq!(drawn_rows(&mut app), [format!("{name} newest")], "{name} on show");
    }
    assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
}

#[test]
fn a_live_run_and_its_log_leave_the_test_rows_as_built_until_it_ends() {
    let showing = |extra: &Value| {
        let shown = proc("rust2", "shop-tests", 1, &with(json!({"kind": "test"}), extra));
        json!({"event": "status", "data": with(status(), &json!({"processes": [shown]}))})
    };
    let mut app = shop_showing(&proc("rust2", "shop-tests", 1, &json!({"kind": "test"})));
    _ = app.key(KeyCode::Char('2'));
    _ = app.key(KeyCode::Down);
    let before = drawn_rows(&mut app);
    let built = app.test_rows();
    log(&mut app, 1, "stdout", "info", "test cart::empties ... ok");
    drop(screen(&mut app));
    assert_eq!(app.view.len(), 1, "the line is of the run on show");
    assert!(Rc::ptr_eq(&built, &app.test_rows()), "a log line builds no rows");
    app.fetching = true;
    app.on_event(&showing(&json!({"tests": {"passed": 1_i32, "failed": 0_i32}})));
    assert!(screen(&mut app).contains("1 done"), "the counts are live");
    assert!(Rc::ptr_eq(&built, &app.test_rows()), "live counts build no rows");

    // Stored as `load_report` and `refresh_tests` do, so the end below asks no daemon for them.
    let ended: Rc<Value> = one_test("empties").into();
    app.report_data = Some(("rust2".into(), Results::Loaded(Rc::clone(&ended))));
    drop(
        app.results
            .insert("shop-tests".into(), ("rust2".into(), Results::Loaded(ended))),
    );
    app.on_event(&showing(&json!({"ended_at": ago(0), "state": "exited", "code": 0_i32,
        "tests": {"passed": 1_i32, "failed": 0_i32}})));
    let after = drawn_rows(&mut app);
    assert!(before != after && after == ["shop-tests empties"], "its results: {after:?}");
    assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
}

#[test]
fn the_tests_tab_while_a_target_runs_again() {
    let counts = json!({"kind": "test", "tests": {"passed": 2_i32, "failed": 1_i32}});
    let mut app = shop_showing(&proc("rust2", "shop-tests", 1, &counts));
    _ = app.key(KeyCode::Char('2'));
    check("tests_running", &mut app, HEIGHT);
}

#[test]
fn the_tests_tab_without_results() {
    let mut app = shop("api1");
    for ch in "1e2e".chars() {
        _ = app.key(KeyCode::Char(ch));
    }
    for code in [KeyCode::Enter, KeyCode::Char('2')] {
        _ = app.key(code);
    }
    check("tests_not_run", &mut app, HEIGHT);
    let failed = json!({"kind": "test", "state": "failed", "code": 101_i32, "ended_at": ago(5)});
    for (name, shown) in [
        ("unbuilt", with(failed.clone(), &json!({"stage": "unbuilt"}))),
        ("no_results", failed),
    ] {
        let mut ended = shop_showing(&proc("one1", "one-tests", 6, &shown));
        _ = ended.key(KeyCode::Char('2'));
        check(&format!("tests_{name}"), &mut ended, HEIGHT);
    }
}

#[test]
fn the_logs() {
    let mut app = with_logs();
    app.focus = Focus::Logs;
    check("logs", &mut app, HEIGHT);
    app.expanded = Expanded::Rows(HashSet::from([1]));
    check("logs_expanded", &mut app, HEIGHT);
    app.input = Some(Input::Meta);
    check("logs_metadata", &mut app, HEIGHT);
}

#[test]
fn the_logs_filtered_and_searched() {
    let mut app = with_logs();
    app.focus = Focus::Logs;
    app.input = Some(Input::Filter);
    app.filter = "level=info cart".into();
    check("logs_filter", &mut app, HEIGHT);
    app.filter = String::new();
    app.input = Some(Input::Search);
    app.search = "checkout".into();
    check("logs_search", &mut app, HEIGHT);
    app.input = None;
    app.search = String::new();
    app.level = Some(Level::Error);
    check("logs_errors", &mut app, HEIGHT);
}

#[test]
fn the_logs_scrolled_up() {
    let mut app = shop("api1");
    app.focus = Focus::Logs;
    for n in 0..60 {
        log(&mut app, n, "stdout", "info", &format!("request {n}"));
    }
    app.scroll = 10;
    check("logs_scrolled", &mut app, HEIGHT);
}

#[test]
fn the_header_of_a_run_queued_for_a_device() {
    let device = json!({"udid": "u1", "name": "Test iPhone"});
    let app = proc(
        "ios2",
        "ShopApp",
        3,
        &json!({"kind": "app", "state": "queued", "device": device}),
    );
    let lease = json!({"id": 3_i32, "resource": "device", "holder": "t1:p2", "agent": "claude",
        "acquired_at": ago(8), "device": device});
    let waiting = with(status(), &json!({"processes": [app], "leases": [lease]}));
    check("header_device_queued", &mut shop_with("ios2", &waiting), HEIGHT);
}

#[test]
fn the_header_of_each_kind_of_run() {
    let there = json!({"name": "macmini", "id": "x"});
    for (name, shown) in [
        ("slot_queued", json!({"kind": "test", "state": "queued", "awaits_slot": true})),
        (
            "moving",
            json!({"kind": "test", "state": "building", "remote": {"name": "macmini"}}),
        ),
        ("remote", json!({"kind": "test", "state": "building", "remote": there})),
        ("build_only", json!({"state": "building", "scope": "build-only"})),
        ("crashed", json!({"state": "crashed", "code": 101_i32, "ended_at": ago(5)})),
        ("quiet_command", json!({"kind": "exec", "output_at": ago(7)})),
    ] {
        let mut app = shop_showing(&proc("one1", "one", 9, &shown));
        check(&format!("header_{name}"), &mut app, HEIGHT);
    }
}

#[test]
fn the_simulator_choice() {
    check("simulator", &mut with_sim(iphone()), HEIGHT);
    let mut loading = with_sim(Value::Null);
    loading.runtimes = None;
    check("simulator_loading", &mut loading, HEIGHT);
    let mut without = with_sim(Value::Null);
    without.runtimes = Some(vec![]);
    without.physical.clear();
    check("simulator_none", &mut without, HEIGHT);
    let phone = json!({"udid": "u1", "name": "Test iPhone", "model": "iPhone 17",
        "state": "connected"});
    check("simulator_physical", &mut with_sim(json!({"physical": phone})), HEIGHT);
    let (runtime, device) = (
        "com.apple.CoreSimulator.SimRuntime.iOS-18-5",
        "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
    );
    let removed = json!({"runtime": runtime, "runtime_name": runtime, "device": device,
        "device_name": device, "default": false, "installed": false, "head": false,
        "template": false, "slim": null});
    check("simulator_not_installed", &mut with_sim(removed), HEIGHT);
}

#[test]
fn a_simulator_choice_builds_on_the_one_before_it_that_is_not_answered_yet() {
    let mut app = with_sim(iphone());
    let it = app.current().unwrap();
    let mut choose = |params: Value| {
        app.actions
            .push(action(0, "sim.set", App::params_of(&it, params), Duration::ZERO));
        app.sim_choice().unwrap().1
    };
    let device = choose(json!({"device": "d2", "runtime": "r26"}));
    assert_eq!(device["device"], "d2", "a new runtime keeps this device");
    assert_eq!(device["device_name"], "iPhone 17 Pro");
    assert_eq!(choose(json!({"head": true}))["head"], true, "h then hides it again");
    assert!(choose(json!({"slim": "off"}))["slim"].is_null(), "slim can be turned on again");
    let phone = choose(json!({"physical": "u1"}));
    assert_eq!(phone["physical"]["name"], "Test iPhone");
    let simulator = choose(json!({"device": "d1", "runtime": "r26"}));
    assert!(simulator["physical"].is_null(), "a simulator replaces the device");
    assert_eq!(simulator["head"], true, "what was chosen before stays");
}

#[test]
fn a_slim_simulator_from_a_template() {
    let mut app = with_sim(with(iphone(), &json!({"default": false, "template": true})));
    let running = app.status.pointer_mut("/processes/1/simulator").unwrap();
    *running.at_mut("slim") = json!(["maps"]);
    check("simulator_template_slim", &mut app, HEIGHT);
}

#[test]
fn the_simulator_lists() {
    let mut app = with_sim(iphone());
    app.input = Some(Input::Runtime);
    check("runtime_list", &mut app, HEIGHT);
    app.input = Some(Input::Device);
    app.device = "iphone".into();
    check("device_list", &mut app, HEIGHT);
    app.device = "watch".into();
    check("device_list_no_match", &mut app, HEIGHT);
}

#[test]
fn the_problems_tab() {
    let mut app = shop("api1");
    app.container = ContainerTab::Problems { from_tests: false };
    (app.focus, app.problems_sel) = (Focus::Logs, 2);
    check("problems", &mut app, HEIGHT);
    app.problems_new = true;
    check("problems_new", &mut app, HEIGHT);
    (app.problems_new, app.problems_kind, app.problems_sel) = (false, Some("todo"), 1);
    _ = app.open.insert("problems\tsrc/cart.rs".into());
    check("problems_todo", &mut app, HEIGHT);
}

#[test]
fn the_problems_tab_without_problems() {
    let mut app = shop("api1");
    app.container = ContainerTab::Problems { from_tests: false };
    app.problems = Value::Null;
    check("problems_no_builds", &mut app, HEIGHT);
    app.problems = json!({
        "items": [], "base": {"builds": {"api": {}}}, "new_totals": {},
        "scan": {"error": "not a git repo"}
    });
    check("problems_none", &mut app, HEIGHT);
    app.problems_new = true;
    check("problems_none_new", &mut app, HEIGHT);
}

#[test]
fn the_help() {
    let mut app = shop("api1");
    app.input = Some(Input::Help);
    check("help", &mut app, HEIGHT);
}

#[test]
fn the_bottom_line() {
    let mut app = shop("api1");
    app.msg = "marked api".into();
    check("message", &mut app, HEIGHT);
    let web = Item {
        name: "web".into(),
        dir: ROOT.into(),
        local: true,
    };
    let status = app.status.clone();
    app.status = with(status.clone(), &json!({"update": {"holds_runs": true, "for": []}}));
    app.starting = vec![(web.clone(), vec![])];
    check("run_waits_for_update", &mut app, HEIGHT);
    app.status = status;
    app.starting.clear();
    app.actions = [(0, "stop"), (1, "lease.renew")]
        .map(|(ask, method)| action(ask, method, json!({}), Duration::from_secs(1)))
        .into();
    check("actions_on_their_way", &mut app, HEIGHT);
    app.on_event(&json!({"event": "acted", "ask": 0_i32, "error": "nothing to stop"}));
    app.on_event(&json!({"event": "acted", "ask": 1_i32, "data": {}}));
    check("action_failed", &mut app, HEIGHT);
    app.failed.clear();
    app.prompt = Some(Prompt::Take(web, "t1:p2 (claude)".into(), vec![]));
    check("take_prompt", &mut app, HEIGHT);
}

#[test]
fn a_daemon_that_is_gone() {
    let mut app = with_logs();
    app.on_event(&json!({"event": "gone"}));
    check("daemon_gone", &mut app, HEIGHT);
}

#[test]
fn a_daemon_of_an_older_build() {
    let in_its_own_process = "COLLIE_TEST_STALE_SCREEN";
    if env::var_os(in_its_own_process).is_none() {
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", "tui::screens::a_daemon_of_an_older_build"])
            .env(in_its_own_process, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && said.contains("1 passed"), "{said}");
        return;
    }
    *STALE.lock().unwrap() = Some((String::new(), 0));
    let mut app = shop("api1");
    check("daemon_older_build", &mut app, HEIGHT);
    app.actions = vec![action(
        0,
        "pin.set",
        json!({"target": "api"}),
        Duration::ZERO,
    )];
    app.on_event(&json!({"event": "acted", "ask": 0_i32, "code": "unknown_method",
        "error": "unknown method pin.set"}));
    let whole = "restart it to pin: stops every process it runs (`collie daemon stop`)";
    for (width, said) in [(60, "restart it to pin"), (120, whole)] {
        let mut terminal = Terminal::new(TestBackend::new(width, HEIGHT)).unwrap();
        _ = terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(terminal.backend().to_string().contains(said), "{width} columns: {said}");
    }
}

#[test]
fn a_pane_too_short_for_a_list() {
    let mut app = with_sim(iphone());
    app.sidebar = false;
    app.input = Some(Input::Runtime);
    check("short_runtime_list", &mut app, 6);
    app.input = Some(Input::Meta);
    check("short_metadata", &mut app, 7);
}
