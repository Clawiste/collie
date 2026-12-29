use super::print;
use super::update::waiting_for;
use crate::daemon::At as _;
use crate::tui::SEP;
use crate::{daemon, holder, request, tui};
use anyhow::Result;
use serde_json::{Value, json};
use std::env;
use std::path::{Path, PathBuf};

/// `collie status`: the daemon's whole snapshot with `json`; else this worktree's processes (every
/// worktree's, each under its own, with `all`), the caller's dibs (everyone's with `all`) and the
/// build slots.
pub(crate) fn cmd_status(json: bool, all: bool) -> Result<()> {
    let status = request("status", json!({}))?;
    if json {
        print(json, &status);
        return Ok(());
    }
    let (now, me, here) = (daemon::now_ms(), holder(), daemon::worktree(&env::current_dir()?));
    let procs: Vec<&Value> = status.at("processes").as_array().into_iter().flatten().collect();
    let tree = |proc: &Value| PathBuf::from(proc["worktree"].as_str().unwrap_or_default());
    if all {
        let mut trees: Vec<PathBuf> = vec![];
        for worktree in procs.iter().map(|proc| tree(proc)) {
            if !trees.contains(&worktree) {
                trees.push(worktree);
            }
        }
        for worktree in &trees {
            println!("{}", worktree.display());
            for proc in procs.iter().filter(|proc| tree(proc) == *worktree) {
                println!("  {}", status_line(&status, proc, worktree, &me, now));
            }
        }
    } else {
        let mine: Vec<_> = procs.iter().filter(|proc| tree(proc) == here).collect();
        match (mine.is_empty(), procs.len()) {
            (true, 0) => println!("nothing runs in {}", here.display()),
            (true, n) => println!(
                "nothing runs in {}; collie status --all lists {n} elsewhere",
                here.display()
            ),
            _ => {}
        }
        for proc in mine {
            println!("{}", status_line(&status, proc, &here, &me, now));
        }
    }
    if let Some(dibs) = dibs_line(&status, &me, all) {
        println!("{dibs}");
    }
    let builds = status.at("builds");
    let ids = |key: &str| builds[key].as_array().cloned().unwrap_or_default();
    let (running, queued) = (ids("running"), ids("queued"));
    let names: Vec<String> = running
        .iter()
        .filter_map(Value::as_str)
        .map(|id| {
            let dib: Option<u64> = id.strip_prefix("dibs:").and_then(|n| n.parse().ok());
            let mut leases = status.at("leases").as_array().into_iter().flatten();
            let lease = leases.find(|lease| dib.is_some() && lease["id"].as_u64() == dib);
            let named = procs.iter().find(|proc| proc["id"] == id).map(|proc| &proc["target"]);
            named
                .or_else(|| lease.map(|held| &held["name"]))
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned()
        })
        .collect();
    let names_text = if names.is_empty() {
        String::new()
    } else {
        format!(" ({})", names.join(", "))
    };
    let queued_text = if queued.is_empty() {
        String::new()
    } else {
        format!("{SEP}{} queued", queued.len())
    };
    let slowed = if builds["slowed"] == true {
        format!("{SEP}slowed")
    } else {
        String::new()
    };
    let short = builds["short_of"].as_str().map_or(String::new(), |what| {
        format!("{SEP}one at a time: the machine is short of {what}")
    });
    println!(
        "builds: {}/{} busy{names_text}{queued_text}{slowed}{short}",
        running.len(),
        builds["cap"]
    );
    if !status.at("update").is_null() {
        println!("update: {}", waiting_for(status.at("update")));
    }
    Ok(())
}

/// `status`'s line of the dibs in `status` no process holds: `me`'s (everyone's with `all`), and
/// how many others hold; None when there are none.
fn dibs_line(status: &Value, me: &str, all: bool) -> Option<String> {
    let free: Vec<&Value> = status["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|lease| lease.at("run") != true)
        .collect();
    let (mine, others): (Vec<&Value>, Vec<&Value>) =
        free.iter().copied().partition(|lease| lease.at("holder") == me);
    let shown = if all { &free } else { &mine };
    let dibs: Vec<String> = shown
        .iter()
        .map(|lease| {
            let get = |key: &str| lease.at(key).as_str().unwrap_or_default();
            let name = lease
                .at("simulator")
                .at("device")
                .as_str()
                .or_else(|| lease.at("device").at("name").as_str());
            let what = match (get("resource"), lease.at("port").as_u64()) {
                ("port", Some(port)) => format!("port {port}"),
                (resource, Some(port)) => format!("{resource} :{port}"),
                (resource, None) => format!("{resource} {}", name.unwrap_or_else(|| get("name"))),
            };
            let by = if get("holder") == me {
                String::new()
            } else {
                format!(" held by {}", daemon::who(get("holder"), lease.at("agent").as_str()))
            };
            format!("#{} {}{by}", lease.at("id"), what.trim_end())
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
        (false, _) => Some(format!("dibs: {}{more}", dibs.join(SEP))),
    }
}

/// Process `proc` of `status` as one line: its target, dir (in worktree `wt`), state and age, then
/// what applies of its build slot or queue, port, device, host, progress, tests, quiet time, build
/// only, and its holder when that isn't `me`.
fn status_line(status: &Value, proc: &Value, wt: &Path, me: &str, now: u64) -> String {
    let get = |key: &str| proc.at(key).as_str().unwrap_or_default();
    let dir = Path::new(get("dir"));
    let rel = match dir.strip_prefix(wt) {
        Ok(rel_dir) if rel_dir.as_os_str().is_empty() => String::new(),
        Ok(rel_dir) => format!(" ({})", rel_dir.display()),
        Err(_) => format!(" ({})", dir.display()),
    };
    let since = proc.at("since").as_u64().unwrap_or(now);
    let head = proc.at("ended_at").as_u64().map_or_else(
        || {
            format!(
                "{}{rel}{SEP}{} {}",
                get("target"),
                get("state"),
                tui::ago(now.saturating_sub(since))
            )
        },
        |end| {
            let code = proc.at("code").as_i64().map(|num| format!(" ({num})"));
            let ending =
                code.or_else(|| proc.at("signal").as_i64().map(|sig| format!(" (sig {sig})")));
            let state = format!("{}{}", get("state"), ending.unwrap_or_default());
            let ago = tui::ago(now.saturating_sub(end));
            format!("{}{rel}{SEP}{state}{SEP}ended {ago} ago", get("target"))
        },
    );
    let mut parts = vec![head];
    let builds = &status["builds"];
    let at = |key: &str| builds[key].as_array()?.iter().position(|x| x == get("id"));
    let (queued, dev) = (get("state") == "queued", proc.at("device"));
    if let Some(i) = at("running") {
        parts.push(format!("slot {}/{}", i.saturating_add(1), builds["cap"]));
    } else if let Some(i) = at("queued") {
        let short = builds["short_of"]
            .as_str()
            .map_or(String::new(), |what| format!(", machine short of {what}"));
        parts.push(format!("queued for a build slot (#{}{short})", i.saturating_add(1)));
    } else if let (true, Some(udid)) = (queued, dev["udid"].as_str()) {
        let mut leases = status["leases"].as_array().into_iter().flatten();
        let behind = leases.find(|lease| lease.at("device").at("udid") == udid).map_or_else(
            || "\u{2014}".to_owned(),
            |lease| {
                daemon::who(
                    lease.at("holder").as_str().unwrap_or_default(),
                    lease.at("agent").as_str(),
                )
            },
        );
        parts.push(format!(
            "queued for {} behind {behind}",
            dev["name"].as_str().unwrap_or_default()
        ));
    }
    if let Some(port) = proc.at("port").as_u64() {
        parts.push(format!(":{port}"));
    }
    let on = proc
        .at("simulator")
        .at("device")
        .as_str()
        .or_else(|| dev["name"].as_str().filter(|_| !queued));
    parts.extend(on.map(String::from));
    parts.extend(proc.at("profile").as_str().map(|name| format!("profile {name}")));
    parts.extend(proc.at("remote").at("name").as_str().map(|host| format!("@{host}")));
    parts.extend(tui::progress_text(proc.at("progress"), true));
    if let (Some(passed), Some(failed)) =
        (proc.at("tests").at("passed").as_u64(), proc.at("tests").at("failed").as_u64())
    {
        parts.push(format!("tests {passed} passed, {failed} failed"));
    }
    parts.extend(tui::quiet_text(proc, now));
    if get("scope") == "build-only" {
        parts.push("build only".into());
    }
    if get("holder") != me {
        parts.push(format!("held by {}", daemon::who(get("holder"), proc.at("agent").as_str())));
    }
    parts.join(SEP)
}

/// `collie history` with the request's `params`; `all` adds each run's dir.
pub(crate) fn cmd_history(json: bool, params: Value, all: bool) -> Result<()> {
    let reply = request("history", params)?;
    if json {
        print(json, &reply);
        return Ok(());
    }
    let now = daemon::now_ms();
    for run in reply.at("runs").as_array().into_iter().flatten() {
        let get = |key: &str| run[key].as_str().unwrap_or_default().to_owned();
        let code = run["code"]
            .as_i64()
            .map(|code| format!("({code})"))
            .or_else(|| run["signal"].as_i64().map(|sig| format!("(sig {sig})")))
            .unwrap_or_default();
        let (since, end) = (
            run["since"].as_u64().unwrap_or_default(),
            run["ended_at"].as_u64().unwrap_or(now),
        );
        let took = tui::ago(end.saturating_sub(since));
        let dir = if all {
            format!("  {}", get("dir"))
        } else {
            String::new()
        };
        println!(
            "{}  {}{code}  ended {} ago  took {took}{dir}",
            get("id"),
            get("state"),
            tui::ago(now.saturating_sub(end))
        );
    }
    Ok(())
}
