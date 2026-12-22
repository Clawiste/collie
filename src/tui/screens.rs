use super::sidebar::no_targets;
use super::{App, ContainerTab, Expanded, Focus, Input, Item, Meta, Prompt};
use crate::STALE;
use crate::daemon::{At as _, now_ms};
use crate::eco::Level;
use insta::assert_snapshot;
use ratatui_core::backend::TestBackend;
use ratatui_core::terminal::Terminal;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, mpsc};

const ROOT: &str = "/w/shop";
const HEIGHT: u16 = 34;
const LOG_START: u64 = 45_240_000;
static STARTED: LazyLock<u64> = LazyLock::new(now_ms);

fn check(name: &str, app: &mut App, height: u16) {
    for (size, width) in [("wide", 120), ("narrow", 60)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        _ = terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_snapshot!(format!("{name}_{size}"), terminal.backend());
    }
}

fn ago(minutes: u64) -> u64 {
    let into_the_minute = 1000;
    STARTED.saturating_sub(minutes.saturating_mul(60_000).saturating_add(into_the_minute))
}

fn target(name: &str, ecosystem: &str, kind: &str) -> Value {
    json!({"name": name, "ecosystem": ecosystem, "dir": ROOT, "kind": kind, "package": null,
        "needs_port": false, "port": null, "target_dir": null})
}

fn with(mut base: Value, extra: &Value) -> Value {
    base.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
    base
}

fn proc(id: &str, name: &str, minutes: u64, extra: &Value) -> Value {
    let base = json!({"id": id, "target": name, "dir": ROOT, "kind": "binary", "pid": 4242_i32,
        "holder": "t1:p1", "agent": null, "state": "running", "since": ago(minutes),
        "ended_at": null});
    with(base, extra)
}

fn run(id: &str, name: &str, minutes: u64, took: u64, extra: &Value) -> Value {
    let ended = json!({"ended_at": ago(minutes)});
    with(proc(id, name, minutes.saturating_add(took), &ended), extra)
}

fn status() -> Value {
    json!({
        "processes": [
            proc("api1", "api", 12, &json!({"port": 3001_i32})),
            proc("ios1", "ShopApp", 2, &json!({
                "kind": "app", "holder": "t1:p2", "agent": "claude", "state": "building",
                "progress": {"done": 42_i32, "total": 130_i32, "unit": "files",
                    "targets": {"started": 3_i32, "total": 7_i32}},
                "simulator": {"name": "collie-1", "device": "iPhone 17", "runtime": "iOS 26.1"}
            })),
            proc("lint1", "lint", 14, &json!({"kind": "exec", "output_at": ago(7)})),
            proc("web1", "web", 95, &json!({
                "dir": "/w/shop-fix", "holder": "t2:p1", "agent": "codex", "port": 5173_i32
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
            {"id": 10_i32, "resource": "build", "name": "ShopApp", "holder": "t1:p2",
                "agent": "claude", "acquired_at": ago(2)},
        ],
        "queue": [
            {"holder": "claude:s1", "agent": null, "resource": "build", "name": "site-tests"},
            {"holder": "t2:p1", "agent": "codex", "resource": "port", "preferred": 3001_i32},
        ],
        "builds": {"cap": 2_i32, "running": ["ShopApp", "lint"], "short_of": "memory",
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
        {"name": "cart::totals::adds_tax", "path": ["cart", "totals", "adds_tax"],
            "status": "failed", "duration_ms": 320_i32, "process": "rust1", "failure": {
                "message": "assertion `left == right` failed\n  left: 119\n right: 121",
                "file": "/w/shop/src/cart.rs", "line": 88_i32, "cursor": "rust1@10"}},
        {"name": "cart::totals::rounds_half_up", "path": ["cart", "totals", "rounds_half_up"],
            "status": "passed", "duration_ms": 12_i32, "process": "rust1"},
        {"name": "cart::empties", "path": ["cart", "empties"],
            "status": "passed", "duration_ms": 4_i32, "process": "rust1"},
        {"name": "login::rejects_an_expired_token", "path": ["login", "rejects_an_expired_token"],
            "status": "failed", "duration_ms": 1500_i32, "process": "rust1",
            "failure": {"message": "called `Option::unwrap()` on a `None` value"}},
        {"name": "login::accepts", "path": ["login", "accepts"], "status": "passed",
            "process": "rust1"},
        {"name": "money::parses", "path": ["money", "parses"], "status": "skipped",
            "process": "rust1"},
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

fn shop_with(shown: &str, status: &Value) -> App {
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
    drop(app.results.insert("shop-tests".into(), ("rust1".into(), results())));
    app.report_data = Some((shown.into(), if shown == "rust1" { results() } else { Value::Null }));
    app.problems = problems();
    app.fetching = true;
    app.proc_id = Some(shown.into());
    app.run = (shown != "api1").then(|| shown.into());
    app.no_targets = String::new();
    app.on_event(&json!({"event": "status", "data": status}));
    app.fetching = false;
    assert_eq!(app.proc_id.as_deref(), Some(shown), "the pane shows the process it was given");
    assert_eq!(app.msg, "", "the pane asked the daemon for nothing");
    app
}

fn shop(shown: &str) -> App {
    shop_with(shown, &status())
}

fn shop_showing(proc: &Value) -> App {
    let one = with(status(), &json!({"processes": [proc]}));
    shop_with(proc["id"].as_str().unwrap(), &one)
}

fn empty() -> App {
    let mut app = App::new(mpsc::channel().0, ROOT.into());
    app.meta = Meta::default();
    app.sidebar = true;
    app.utc_offset = 0;
    app.no_targets = no_targets(Path::new(ROOT), "");
    app
}

fn log(app: &mut App, second: u64, source: &str, level: &str, line: &str) {
    let ts = LOG_START.saturating_add(second.saturating_mul(1000));
    let data = json!({"process": app.proc_id, "ts": ts, "source": source, "level": level,
        "line": line});
    app.on_event(&json!({"event": "log", "data": data}));
}

fn with_logs() -> App {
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
    app.sel = 2;
    drop(app.sim.insert("ShopApp".into(), choice));
    app
}

fn iphone() -> Value {
    json!({"runtime": "r26", "runtime_name": "iOS 26.1", "device": "d1",
        "device_name": "iPhone 17", "default": true, "head": false, "slim": ["maps"]})
}

#[test]
fn the_targets_tab() {
    check("targets", &mut shop("api1"), HEIGHT);
    check("targets_none", &mut empty(), HEIGHT);
    let mut tuist = empty();
    tuist.no_targets = "Project.swift found, run `tuist generate`".into();
    check("targets_none_tuist", &mut tuist, HEIGHT);
}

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
fn the_tests_tab() {
    let mut app = shop("api1");
    (app.tab, app.focus) = (Focus::Tests, Focus::Tests);
    check("tests_folded", &mut app, HEIGHT);
    let keys = ["", "\tcart", "\tcart::totals", "\tlogin"];
    app.open.extend(keys.map(|key| format!("shop-tests{key}")));
    app.test_sel = 3;
    check("tests", &mut app, HEIGHT);
    _ = app.marks.insert("shop-tests\tcart::totals::adds_tax".into());
    check("tests_marked", &mut app, HEIGHT);
}

#[test]
fn the_tests_tab_while_a_target_runs_again() {
    let again = proc("rust2", "shop-tests", 1, &json!({"kind": "test"}));
    let mut app = shop_showing(&again);
    (app.tab, app.focus) = (Focus::Tests, Focus::Tests);
    _ = app.open.insert("shop-tests".into());
    check("tests_running", &mut app, HEIGHT);
}

#[test]
fn the_tests_tab_without_test_targets() {
    let mut app = empty();
    (app.tab, app.focus) = (Focus::Tests, Focus::Tests);
    check("tests_none", &mut app, HEIGHT);
}

#[test]
fn the_history_tab() {
    let mut app = shop("core1");
    (app.tab, app.focus) = (Focus::History, Focus::History);
    check("history", &mut app, HEIGHT);
    let mut idle = empty();
    (idle.tab, idle.focus) = (Focus::History, Focus::History);
    check("history_none", &mut idle, HEIGHT);
}

#[test]
fn the_dibs_tab() {
    let mut app = shop("api1");
    (app.tab, app.focus, app.dibs_sel) = (Focus::Dibs, Focus::Dibs, 1);
    check("dibs", &mut app, HEIGHT);
    app.prompt = Some(Prompt::Lease(8));
    check("dibs_prompt", &mut app, HEIGHT);
    let mut idle = empty();
    (idle.tab, idle.focus) = (Focus::Dibs, Focus::Dibs);
    check("dibs_none", &mut idle, HEIGHT);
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
fn a_test_run_report() {
    let mut app = shop("rust1");
    app.focus = Focus::Logs;
    check("report", &mut app, HEIGHT);
    let failed = json!({"kind": "test", "state": "failed", "code": 101_i32, "ended_at": ago(0)});
    let counts = json!({"passed": 11_i32, "failed": 1_i32});
    for (name, shown) in [
        ("running", json!({"kind": "test", "tests": counts})),
        ("unbuilt", with(failed.clone(), &json!({"stage": "unbuilt"}))),
        ("no_results", failed),
    ] {
        let mut report = shop_showing(&proc("one1", "one-tests", 1, &shown));
        report.report = Some(true);
        check(&format!("report_{name}"), &mut report, HEIGHT);
    }
}

#[test]
fn the_problems_tab() {
    let mut app = shop("api1");
    (app.container, app.focus, app.problems_sel) = (ContainerTab::Problems, Focus::Logs, 2);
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
    app.container = ContainerTab::Problems;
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
    check("daemon_older_build", &mut shop("api1"), HEIGHT);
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
