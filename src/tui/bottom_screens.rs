use super::App;
use super::screens::{HEIGHT, check, shop, with_logs};
use super::testkit::action;
use crate::STALE;
use ratatui_core::backend::TestBackend;
use ratatui_core::terminal::Terminal;
use serde_json::json;
use std::env;
use std::process::Command;
use std::time::Duration;

fn fits_80_columns(app: &mut App, whole: &str) {
    let mut terminal = Terminal::new(TestBackend::new(80, HEIGHT)).unwrap();
    _ = terminal.draw(|frame| app.draw(frame)).unwrap();
    assert!(terminal.backend().to_string().contains(whole), "80 columns show: {whole}");
}

#[test]
fn a_stop_not_sent_to_a_daemon_that_is_gone() {
    let mut app = with_logs();
    app.on_event(&json!({"event": "gone"}));
    let mut stop = action(0, "stop", json!({}), Duration::ZERO);
    stop.doing = "stopping web".into();
    app.actions = vec![stop];
    app.on_event(&json!({"event": "acted", "ask": 0_i32,
        "error": "the daemon stopped before this was sent"}));
    check("daemon_gone_not_sent", &mut app, HEIGHT);
    fits_80_columns(&mut app, "stopping web: the daemon stopped before this was sent");
}

#[test]
fn a_daemon_of_an_older_build() {
    let in_its_own_process = "COLLIE_TEST_STALE_SCREEN";
    if env::var_os(in_its_own_process).is_none() {
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", "tui::bottom_screens::a_daemon_of_an_older_build"])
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
    check("daemon_older_build_no_pin", &mut app, HEIGHT);
    fits_80_columns(
        &mut app,
        "restart the daemon to pin: stops every process (`collie daemon stop`)",
    );
}
