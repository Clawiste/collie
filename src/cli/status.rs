use super::print;
use crate::daemon::At as _;
use crate::{daemon, holder, request, tui};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// `collie status`: the daemon's whole snapshot with `json`; else this worktree's processes (every
/// worktree's, each under its own, with `all`), the caller's dibs (everyone's with `all`) and the
/// build slots.
pub(crate) fn cmd_status(json: bool, all: bool) -> Result<()> {
    let v = request("status", json!({}))?;
    if json {
        print(json, &v);
        return Ok(());
    }
    let (now, me, here) = (daemon::now_ms(), holder(), daemon::worktree(&std::env::current_dir()?));
    let procs: Vec<&Value> = v.at("processes").as_array().into_iter().flatten().collect();
    let tree = |p: &Value| PathBuf::from(p["worktree"].as_str().unwrap_or_default());
    if all {
        let mut trees: Vec<PathBuf> = vec![];
        for t in procs.iter().map(|p| tree(p)) {
            if !trees.contains(&t) {
                trees.push(t);
            }
        }
        for t in &trees {
            println!("{}", t.display());
            for p in procs.iter().filter(|p| tree(p) == *t) {
                println!("  {}", status_line(&v, p, t, &me, now));
            }
        }
    } else {
        let mine: Vec<_> = procs.iter().filter(|p| tree(p) == here).collect();
        match (mine.is_empty(), procs.len()) {
            (true, 0) => println!("nothing runs in {}", here.display()),
            (true, n) => println!(
                "nothing runs in {}; collie status --all lists {n} elsewhere",
                here.display()
            ),
            _ => {}
        }
        for p in mine {
            println!("{}", status_line(&v, p, &here, &me, now));
        }
    }
    if let Some(dibs) = dibs_line(&v, &me, all) {
        println!("{dibs}");
    }
    let b = v.at("builds");
    let ids = |k: &str| b[k].as_array().cloned().unwrap_or_default();
    let (running, queued) = (ids("running"), ids("queued"));
    let names: Vec<String> = running
        .iter()
        .filter_map(Value::as_str)
        .map(|id| {
            let dib: Option<u64> = id.strip_prefix("dibs:").and_then(|n| n.parse().ok());
            let mut leases = v.at("leases").as_array().into_iter().flatten();
            let lease = leases.find(|l| dib.is_some() && l["id"].as_u64() == dib);
            let named = procs.iter().find(|p| p["id"] == id).map(|p| &p["target"]);
            named
                .or_else(|| lease.map(|l| &l["name"]))
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned()
        })
        .collect();
    let names = if names.is_empty() {
        String::new()
    } else {
        format!(" ({})", names.join(", "))
    };
    let queued = if queued.is_empty() {
        String::new()
    } else {
        format!(" · {} queued", queued.len())
    };
    let slowed = if b["slowed"] == true { " · slowed" } else { "" };
    println!("builds: {}/{} busy{names}{queued}{slowed}", running.len(), b["cap"]);
    Ok(())
}

/// `status`'s line of the dibs in status `v` no process holds: `me`'s (everyone's with `all`), and
/// how many others hold; None when there are none.
fn dibs_line(v: &Value, me: &str, all: bool) -> Option<String> {
    let free: Vec<&Value> = v["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l.at("run") != true)
        .collect();
    let (mine, others): (Vec<&Value>, Vec<&Value>) =
        free.iter().copied().partition(|l| l.at("holder") == me);
    let shown = if all { &free } else { &mine };
    let dibs: Vec<String> = shown
        .iter()
        .map(|l| {
            let s = |k: &str| l.at(k).as_str().unwrap_or_default();
            let name = l
                .at("simulator")
                .at("device")
                .as_str()
                .or_else(|| l.at("device").at("name").as_str());
            let what = match (s("resource"), l.at("port").as_u64()) {
                ("port", Some(port)) => format!("port {port}"),
                (r, Some(port)) => format!("{r} :{port}"),
                (r, None) => format!("{r} {}", name.unwrap_or_else(|| s("name"))),
            };
            let by = if s("holder") == me {
                String::new()
            } else {
                format!(" held by {}", daemon::who(s("holder"), l.at("agent").as_str()))
            };
            format!("#{} {}{by}", l.at("id"), what.trim_end())
        })
        .collect();
    let more = if all || others.is_empty() {
        String::new()
    } else {
        format!(" (+{} others: --all)", others.len())
    };
    match (dibs.is_empty(), more.is_empty()) {
        (true, true) => None,
        (true, false) => Some(format!("dibs: none of yours{more}")),
        (false, _) => Some(format!("dibs: {}{more}", dibs.join(" · "))),
    }
}

/// Process `p` of status `v` as one line: its target, dir (in worktree `wt`), state and age, then
/// what applies of its build slot or queue, port, device, host, progress, tests, quiet time, build
/// only, and its holder when that isn't `me`.
fn status_line(v: &Value, p: &Value, wt: &Path, me: &str, now: u64) -> String {
    let s = |k: &str| p.at(k).as_str().unwrap_or_default();
    let dir = Path::new(s("dir"));
    let rel = match dir.strip_prefix(wt) {
        Ok(r) if r.as_os_str().is_empty() => String::new(),
        Ok(r) => format!(" ({})", r.display()),
        Err(_) => format!(" ({})", dir.display()),
    };
    let since = p.at("since").as_u64().unwrap_or(now);
    let head = p.at("ended_at").as_u64().map_or_else(
        || format!("{}{rel} · {} {}", s("target"), s("state"), tui::ago(now.saturating_sub(since))),
        |end| {
            let code = p.at("code").as_i64().map(|c| format!(" ({c})"));
            let code = code.or_else(|| p.at("signal").as_i64().map(|sig| format!(" (sig {sig})")));
            let state = format!("{}{}", s("state"), code.unwrap_or_default());
            let ago = tui::ago(now.saturating_sub(end));
            format!("{}{rel} · {state} · ended {ago} ago", s("target"))
        },
    );
    let mut parts = vec![head];
    let b = &v["builds"];
    let at = |k: &str| b[k].as_array()?.iter().position(|x| x == s("id"));
    let (queued, dev) = (s("state") == "queued", p.at("device"));
    if let Some(i) = at("running") {
        parts.push(format!("slot {}/{}", i.saturating_add(1), b["cap"]));
    } else if let Some(i) = at("queued") {
        parts.push(format!("queued for a build slot (#{})", i.saturating_add(1)));
    } else if let (true, Some(udid)) = (queued, dev["udid"].as_str()) {
        let mut leases = v["leases"].as_array().into_iter().flatten();
        let behind = leases.find(|l| l.at("device").at("udid") == udid).map_or_else(
            || "—".to_owned(),
            |l| daemon::who(l.at("holder").as_str().unwrap_or_default(), l.at("agent").as_str()),
        );
        parts.push(format!(
            "queued for {} behind {behind}",
            dev["name"].as_str().unwrap_or_default()
        ));
    }
    if let Some(port) = p.at("port").as_u64() {
        parts.push(format!(":{port}"));
    }
    let on = p
        .at("simulator")
        .at("device")
        .as_str()
        .or_else(|| dev["name"].as_str().filter(|_| !queued));
    parts.extend(on.map(String::from));
    parts.extend(p.at("remote").at("name").as_str().map(|host| format!("@{host}")));
    parts.extend(tui::progress_text(p.at("progress"), true));
    if let (Some(passed), Some(failed)) =
        (p.at("tests").at("passed").as_u64(), p.at("tests").at("failed").as_u64())
    {
        parts.push(format!("tests {passed} passed, {failed} failed"));
    }
    parts.extend(tui::quiet_text(p, now));
    if s("scope") == "build-only" {
        parts.push("build only".into());
    }
    if s("holder") != me {
        parts.push(format!("held by {}", daemon::who(s("holder"), p.at("agent").as_str())));
    }
    parts.join(" · ")
}

/// `collie history` with the request's params `p`; `all` adds each run's dir.
pub(crate) fn cmd_history(json: bool, p: Value, all: bool) -> Result<()> {
    let v = request("history", p)?;
    if json {
        print(json, &v);
        return Ok(());
    }
    let now = daemon::now_ms();
    for r in v.at("runs").as_array().into_iter().flatten() {
        let s = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
        let code = r["code"]
            .as_i64()
            .map(|c| format!("({c})"))
            .or_else(|| r["signal"].as_i64().map(|sig| format!("(sig {sig})")))
            .unwrap_or_default();
        let (since, end) =
            (r["since"].as_u64().unwrap_or_default(), r["ended_at"].as_u64().unwrap_or(now));
        let took = tui::ago(end.saturating_sub(since));
        let dir = if all { format!("  {}", s("dir")) } else { String::new() };
        println!(
            "{}  {}{code}  ended {} ago  took {took}{dir}",
            s("id"),
            s("state"),
            tui::ago(now.saturating_sub(end))
        );
    }
    Ok(())
}
