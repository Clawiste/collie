use super::slots::slot_holders;
use super::{D, Proc, St, Stage, coded, now_ms, port_open, quiet, who};
use crate::logs::{self, Filter};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::time::sleep;

/// `wait`'s error once its deadline passed: what `id` is still doing, and what it waits for when
/// queued.
fn timeout_error(d: &D, id: &str, p: &Proc) -> anyhow::Error {
    let last = logs::tail(&d.log_path(id), 1, &Filter::default())
        .ok()
        .and_then(|(r, _)| r.into_iter().next());
    let last = last.map_or_else(
        || "—".to_owned(),
        |r| r.line.lines().next().unwrap_or_default().chars().take(160).collect(),
    );
    let state = json!(p.state);
    let elapsed = crate::tui::ago(now_ms().saturating_sub(p.since));
    let silent = now_ms().saturating_sub(p.output_at.unwrap_or(p.since));
    let still_quiet = if quiet(state.as_str().unwrap_or_default(), &p.kind, silent) {
        format!(", no output for {}", crate::tui::ago(silent))
    } else {
        String::new()
    };
    if let Some(r) = &p.remote {
        let on = r["name"].as_str().unwrap_or("remote");
        return coded(
            "timeout",
            format!(
                "{id} still {} on {on} ({elapsed} elapsed{still_quiet}, last: {last}); it keeps \
                running: wait again",
                state.as_str().unwrap_or_default()
            ),
        );
    }
    if p.awaits_slot {
        let st = d.lock();
        let why = format!(
            "{} of {} build slots busy: {}",
            st.slots.running.len(),
            st.slots.cap,
            slot_holders(&st).join(", ")
        );
        drop(st);
        return coded(
            "timeout",
            format!(
                "{id} still queued for a build slot ({why}; {elapsed} elapsed); it keeps \
                running: wait again"
            ),
        );
    }
    if let (St::Queued, Some(dev)) = (p.state, &p.device) {
        let behind = d
            .lock()
            .leases
            .device_lease(&dev.udid)
            .map_or_else(|| "—".to_owned(), |l| who(&l.holder, l.agent.as_deref()));
        return coded(
            "timeout",
            format!(
                "{id} still queued for {} behind {behind} ({elapsed} elapsed); it keeps running: \
                wait again",
                dev.name
            ),
        );
    }
    coded(
        "timeout",
        format!(
            "{id} still {} ({elapsed} elapsed{still_quiet}, last: {last}); it keeps running: wait \
            again",
            state.as_str().unwrap_or_default()
        ),
    )
}

pub(super) async fn wait(d: &D, id: &str, until: &str, timeout: Option<u64>) -> Result<Value> {
    let deadline = timeout.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
    // ponytail: 100ms poll inside the daemon; drive it from the broadcast channel if latency
    // matters
    loop {
        let p = d.lock().procs.iter().find(|p| p.id == id).cloned();
        let p = p.ok_or_else(|| coded("stopped", format!("{id} was stopped")))?;
        let done = match until {
            "built" => p.stage >= Stage::Built,
            "running" => p.state == St::Running,
            "launched" => p.stage == Stage::Launched,
            "exited" => p.ended(),
            // Not `timed-out`: collie killed it, so it is no crash of its own.
            "crashed" => p.state == St::Crashed,
            "port-open" => p.state == St::Running && p.port.is_some_and(port_open),
            other => bail!(coded("bad_request", format!("unknown condition {other}"))),
        };
        if done {
            return Ok(json!(p));
        }
        if p.ended() {
            let state = json!(p.state);
            let why = match (p.code, p.signal) {
                (Some(c), _) => format!(" (code {c})"),
                (None, Some(sig)) => format!(" (signal {sig})"),
                (None, None) => String::new(),
            };
            bail!(coded(
                "ended",
                format!(
                    "{id} is {}{why}, will never be {until}",
                    state.as_str().unwrap_or_default()
                )
            ));
        }
        if until == "port-open" && p.port.is_none() {
            bail!(coded("no_port", format!("{id} holds no dibs on a port")));
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(timeout_error(d, id, &p));
        }
        sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use std::sync::{Arc, Mutex};
    use tokio::sync::broadcast;

    #[tokio::test]
    async fn wait_until_built_or_launched_goes_by_the_stage() {
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        for (id, stage) in [
            ("u", Stage::Unbuilt),
            ("b", Stage::Built),
            ("l", Stage::Launched),
        ] {
            let mut p = my_app(id, vec![], &Lease::default(), false);
            p.stage = stage;
            d.lock().procs.push(p);
        }
        let mut reached = vec![];
        for until in ["built", "launched"] {
            for id in ["u", "b", "l"] {
                reached.push(wait(&d, id, until, Some(0)).await.is_ok());
            }
        }
        assert_eq!(reached, [false, true, true, false, false, true]);
    }

    #[tokio::test]
    async fn wait_on_an_ended_process_names_its_state_and_its_code_or_signal() {
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        for (id, state, code, signal) in [
            ("e", St::Exited, Some(0_i32), None),
            ("k", St::Crashed, None, Some(9_i32)),
            ("t", St::TimedOut, None, None),
        ] {
            let mut p = my_app(id, vec![], &Lease::default(), true);
            (p.state, p.code, p.signal) = (state, code, signal);
            d.lock().procs.push(p);
        }
        let mut errors = vec![];
        for id in ["e", "k", "t"] {
            errors.push(format!("{:#}", wait(&d, id, "port-open", Some(0)).await.unwrap_err()));
        }
        assert_eq!(
            errors,
            [
                "e is exited (code 0), will never be port-open",
                "k is crashed (signal 9), will never be port-open",
                "t is timed-out, will never be port-open",
            ]
        );
    }
}
