use super::slots::slot_holders;
use super::update::{closed, moving};
use super::{At as _, Proc, Shared, St, Stage, coded, now_ms, port_open, quiet, who};
use crate::logs::{self, Filter};
use crate::tui::ago;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::pin::pin;
use std::time::{Duration, Instant};
use tokio::task;
use tokio::time::sleep;

/// `wait`'s error once its deadline passed: what `id` is still doing, and what it waits for when
/// queued.
async fn timeout_error(daemon: &Shared, id: &str, proc: &Proc) -> anyhow::Error {
    let path = daemon.log_path(id);
    let last = task::spawn_blocking(move || logs::tail(&path, 1, &Filter::default()))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|(records, _)| records.into_iter().next());
    let last_line = last.map_or_else(
        || "\u{2014}".to_owned(),
        |record| record.line.lines().next().unwrap_or_default().chars().take(160).collect(),
    );
    let state = json!(proc.state);
    let elapsed = ago(now_ms().saturating_sub(proc.since));
    let silent = now_ms().saturating_sub(proc.output_at.unwrap_or(proc.since));
    let still_quiet = if quiet(state.as_str().unwrap_or_default(), &proc.kind, silent) {
        format!(", no output for {}", ago(silent))
    } else {
        String::new()
    };
    if let Some(twin) = &proc.remote {
        let on = twin["name"].as_str().unwrap_or("remote");
        return coded(
            "timeout",
            format!(
                "{id} still {} on {on} ({elapsed} elapsed{still_quiet}, last: {last_line}); it \
                keeps running: wait again",
                state.as_str().unwrap_or_default()
            ),
        );
    }
    if proc.awaits_slot {
        let st = daemon.lock();
        let held = st.slots.short_of.map_or(String::new(), |what| {
            format!("; no other starts while the machine is short of {what}")
        });
        let why = format!(
            "{} of {} build slots busy: {}{held}",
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
    if let (St::Queued, Some(dev)) = (proc.state, &proc.device) {
        let behind = daemon.lock().leases.device_lease(&dev.udid).map_or_else(
            || "\u{2014}".to_owned(),
            |lease| who(&lease.holder, lease.agent.as_deref()),
        );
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
            "{id} still {} ({elapsed} elapsed{still_quiet}, last: {last_line}); it keeps \
            running: wait again",
            state.as_str().unwrap_or_default()
        ),
    )
}

pub(super) async fn wait(
    daemon: &Shared,
    id: &str,
    until: &str,
    timeout: Option<u64>,
) -> Result<Value> {
    let deadline = timeout.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
    let mut cut = pin!(closed(daemon));
    // ponytail: 100ms poll inside the daemon; drive it from the broadcast channel if latency
    // matters
    loop {
        let found = daemon.lock().procs.iter().find(|proc| proc.id == id).cloned();
        let proc = found.ok_or_else(|| coded("stopped", format!("{id} was stopped")))?;
        let done = match until {
            "built" => proc.stage >= Stage::Built,
            "running" => proc.state == St::Running,
            "launched" => proc.stage == Stage::Launched,
            "exited" => proc.ended(),
            // Not `timed-out`: collie killed it, so it is no crash of its own.
            "crashed" => proc.state == St::Crashed,
            "port-open" => proc.state == St::Running && proc.port.is_some_and(port_open),
            other => bail!(coded("bad_request", format!("unknown condition {other}"))),
        };
        if done {
            return Ok(json!(proc));
        }
        if proc.ended() {
            let state = json!(proc.state);
            let why = match (proc.code, proc.signal) {
                (Some(code), _) => format!(" (code {code})"),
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
        if until == "port-open" && proc.port.is_none() {
            bail!(coded("no_port", format!("{id} holds no dibs on a port")));
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(timeout_error(daemon, id, &proc).await);
        }
        tokio::select! {
            () = sleep(Duration::from_millis(100)) => {}
            () = &mut cut => {
                let mut resend = json!({"target": id});
                if let Some(dl) = deadline {
                    let left = dl.saturating_duration_since(Instant::now()).as_millis();
                    *resend.at_mut("timeout_ms") = u64::try_from(left).unwrap_or(u64::MAX).into();
                }
                return Err(moving(resend));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio::sync::broadcast;

    #[tokio::test]
    async fn wait_until_built_or_launched_goes_by_the_stage() {
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        for (id, stage) in [
            ("u", Stage::Unbuilt),
            ("b", Stage::Built),
            ("l", Stage::Launched),
        ] {
            let mut proc = my_app(id, vec![], &Lease::default(), false);
            proc.stage = stage;
            daemon.lock().procs.push(proc);
        }
        let mut reached = vec![];
        for until in ["built", "launched"] {
            for id in ["u", "b", "l"] {
                reached.push(wait(&daemon, id, until, Some(0)).await.is_ok());
            }
        }
        assert_eq!(reached, [false, true, true, false, false, true]);
    }

    #[tokio::test]
    async fn wait_on_an_ended_process_names_its_state_and_its_code_or_signal() {
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        for (id, state, code, signal) in [
            ("e", St::Exited, Some(0_i32), None),
            ("k", St::Crashed, None, Some(9_i32)),
            ("t", St::TimedOut, None, None),
        ] {
            let mut proc = my_app(id, vec![], &Lease::default(), true);
            (proc.state, proc.code, proc.signal) = (state, code, signal);
            daemon.lock().procs.push(proc);
        }
        let mut errors = vec![];
        for id in ["e", "k", "t"] {
            errors
                .push(format!("{:#}", wait(&daemon, id, "port-open", Some(0)).await.unwrap_err()));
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
