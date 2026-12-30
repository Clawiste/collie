use super::screens::{HEIGHT, check, empty, run, shop, shop_with, status, with, with_logs};
use super::{Focus, Prompt, Recent};
use serde_json::json;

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
        check(&format!("{name}_folded"), &mut app, HEIGHT);
        app.recent = Recent::Open(6);
        app.rebuild_items();
        check(&format!("{name}_open"), &mut app, HEIGHT);
    }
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
