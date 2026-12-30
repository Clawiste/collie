use super::exec::inherit_stdio_only;
use super::leases::{Lease, POSTGRES_PORTS, REDIS_PORTS, Service};
use super::{Shared, coded, now_ms};
use anyhow::{Context as _, Result, bail, ensure};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::process::Command as AsyncCommand;
use tokio::sync::mpsc;
use tokio::task;
use tokio::time;
use tokio::time::sleep;

/// `docker <args>`'s trimmed stdout; an error with its stderr when it fails.
pub(super) fn docker(args: &[&str]) -> Result<String> {
    let out = inherit_stdio_only(&mut Command::new("docker"))
        .args(args)
        .output()
        .map_err(|err| coded("no_docker", format!("docker: {err}; install Docker Desktop")))?;
    ensure!(
        out.status.success(),
        "docker {}: {}",
        args.first().unwrap_or(&""),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().into())
}

/// Err unless Docker runs and has `image`, which it pulls when missing; `limit` bounds the pull.
async fn ensure_image(image: &str, limit: Duration) -> Result<()> {
    if task::spawn_blocking(|| docker(&["info", "--format", "{{.ServerVersion}}"]))
        .await?
        .is_err()
    {
        bail!(coded(
            "no_docker",
            "Docker isn't running: ask the user to start Docker Desktop (collie never starts it)"
        ));
    }
    let img = image.to_owned();
    if task::spawn_blocking(move || docker(&["image", "inspect", "--format", "{{.Id}}", &img]))
        .await?
        .is_err()
    {
        let pulled_img = image.to_owned();
        let pull = task::spawn_blocking(move || docker(&["pull", "--quiet", &pulled_img]));
        match time::timeout(limit, pull).await {
            Err(_) => bail!(coded(
                "timeout",
                format!(
                    "still pulling {image} after {} ms; the pull goes on, so acquire again in a \
                    while",
                    limit.as_millis()
                )
            )),
            Ok(pulled) => drop(pulled?.with_context(|| format!("pulling {image}"))?),
        }
    }
    Ok(())
}

/// Waits until `container` (of `image`, a `kind`) answers its `ready` probe, at most `limit`; Err
/// once it exited.
async fn await_ready(
    container: &str,
    image: &str,
    kind: &str,
    ready: &'static [&'static str],
    limit: Duration,
) -> Result<()> {
    let deadline = Instant::now().checked_add(limit);
    loop {
        let name = container.to_owned();
        let probe =
            task::spawn_blocking(move || docker(&[&["exec", name.as_str()], ready].concat()))
                .await?;
        if probe.is_ok_and(|out| kind != "redis" || out == "PONG") {
            return Ok(());
        }
        let inspected = container.to_owned();
        // `--rm` removes it once it exits, so a crash while starting shows as a missing container.
        if task::spawn_blocking(move || {
            docker(&[
                "container",
                "inspect",
                "--format",
                "{{.State.Status}}",
                &inspected,
            ])
        })
        .await?
        .is_err()
        {
            bail!("{container} ({image}) exited while starting; check the image");
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            bail!(coded(
                "timeout",
                format!("{container} ({image}) not ready within {} ms", limit.as_millis())
            ));
        }
        sleep(Duration::from_millis(500)).await;
    }
}

/// Starts a throwaway `kind` (`postgres` or `redis`) container of `image` (default `postgres:17`,
/// `redis:7`) and leases its host port to `holder` once it accepts connections. `limit` bounds a
/// pull, then the wait until it is ready.
pub(super) async fn new_service(
    daemon: &Shared,
    holder: &str,
    agent: Option<String>,
    kind: &str,
    image: Option<&str>,
    limit: Duration,
) -> Result<Lease> {
    // `-h 127.0.0.1`: postgres' init server listens on its Unix socket only, so this waits for the
    // real one.
    let (inner, ports, default, ready): (u16, _, &str, &'static [&'static str]) = match kind {
        "postgres" => (
            5432,
            POSTGRES_PORTS,
            "postgres:17",
            &[
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-U",
                "collie",
                "-d",
                "collie",
            ],
        ),
        _ => (6379, REDIS_PORTS, "redis:7", &["redis-cli", "ping"]),
    };
    let image_name = image.unwrap_or(default).to_owned();
    ensure_image(&image_name, limit).await?;
    // The id and port are taken under the lock and granted under it; docker runs outside it.
    let (id, port) = {
        let mut st = daemon.lock();
        let port = st.leases.pick(ports.clone(), None, false).ok_or_else(|| {
            coded("unavailable", format!("no free port in {}-{}", ports.start(), ports.end()))
        })?;
        st.leases.binding.push(port);
        (st.leases.reserve(), port)
    };
    // Lease ids repeat across daemons; the start time keeps a killed daemon's orphan (swept at the
    // next start, maybe after this one runs) from sharing this name.
    let container = format!("collie-{id}-{}", now_ms());
    let started: Result<()> = async {
        let mut args = vec!["run", "-d", "--rm", "--name", &container]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        args.extend([
            "--label".into(),
            format!("collie={}", daemon.dir.display()),
            "-p".into(),
            format!("127.0.0.1:{port}:{inner}"),
        ]);
        if kind == "postgres" {
            args.extend(
                ["POSTGRES_USER", "POSTGRES_PASSWORD", "POSTGRES_DB"]
                    .iter()
                    .flat_map(|key| ["-e".into(), format!("{key}=collie")]),
            );
        }
        args.push(image_name.clone());
        drop(
            task::spawn_blocking(move || {
                docker(&args.iter().map(String::as_str).collect::<Vec<_>>())
            })
            .await??,
        );
        await_ready(&container, &image_name, kind, ready, limit).await
    }
    .await;
    daemon.lock().leases.binding.retain(|bound| *bound != port);
    if let Err(err) = started {
        let name = container.clone();
        drop(task::spawn_blocking(move || docker(&["rm", "-f", &name])).await);
        return Err(err);
    }
    let url = match kind {
        "postgres" => format!("postgres://collie:collie@127.0.0.1:{port}/collie"),
        _ => format!("redis://127.0.0.1:{port}"),
    };
    let lease = {
        let mut st = daemon.lock();
        drop(st.leases.grant(Lease {
            id,
            holder: holder.into(),
            agent,
            port: Some(port),
            acquired_at: now_ms(),
            ..Default::default()
        }));
        let held = st
            .leases
            .held
            .iter_mut()
            .find(|lease| lease.id == id)
            .context("lease just granted")?;
        (held.resource, held.service) =
            (kind.into(), Some(Service { image: image_name, container, url }));
        let lease = held.clone();
        st.leases.save();
        lease
    };
    daemon.changed();
    Ok(lease)
}

/// Removes the containers of released service leases.
pub(super) async fn remove_containers(daemon: Shared, mut rx: mpsc::UnboundedReceiver<String>) {
    while let Some(container) = rx.recv().await {
        let mut cmd = AsyncCommand::new("docker");
        _ = inherit_stdio_only(cmd.as_std_mut());
        let removal = cmd.args(["rm", "-f", &container]).kill_on_drop(true).output();
        // An update waits for it; the sweep of the next daemon removes what a hung Docker left.
        match time::timeout(Duration::from_secs(60), removal).await {
            Ok(Ok(out)) => {
                let said = String::from_utf8_lossy(&out.stderr);
                if !out.status.success() && !said.contains("No such container") {
                    elog!("warn: {container}: docker rm: {}", said.trim());
                }
            }
            Ok(Err(err)) => elog!("warn: {container}: docker: {err}"),
            Err(_) => elog!("warn: {container}: docker rm did not answer in 60 s"),
        }
        let mut st = daemon.lock();
        st.leases.removing = st.leases.removing.saturating_sub(1);
    }
}

/// The containers in `names` (`docker ps -a` names of this daemon's label, one per line) that no
/// lease holds: left by a daemon killed while starting or releasing one.
pub(super) fn orphans(names: &str, leases: &[Lease]) -> Vec<String> {
    let held = |n: &str| {
        leases
            .iter()
            .any(|lease| lease.service.as_ref().is_some_and(|service| service.container == n))
    };
    names
        .lines()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !held(n))
        .map(Into::into)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::leases::{Ask, Leases};

    #[test]
    fn a_service_lease_round_trips_and_its_release_removes_the_container() {
        let pg = concat!(
            r#"{"id":4,"holder":"w1:p1","agent":null,"resource":"postgres","port":3001,"#,
            r#""service":{"image":"postgres:17","container":"collie-4-1793225844000","#,
            r#""url":"postgres://collie:collie@127.0.0.1:3001/collie"},"#,
            r#""acquired_at":1,"expires_at":2}"#
        );
        let lease: Lease = serde_json::from_str(pg).unwrap();
        assert_eq!(serde_json::to_string(&lease).unwrap(), pg);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases {
            remove_containers: Some(tx),
            held: vec![lease],
            ..Default::default()
        };
        drop(ls.acquire(Ask { holder: "w1:p2", ..Default::default() }, false, 0).unwrap());
        assert!(!ls.retiring());
        drop(ls.release(4, 0));
        assert_eq!(rx.try_recv().unwrap(), "collie-4-1793225844000");
        assert!(ls.retiring(), "a graceful stop waits for the removal");
        assert!(rx.try_recv().is_err(), "a port lease has no container");
        // `docker ps -a --filter label=collie=<state dir> --format '{{.Names}}'`, as Docker 29
        // prints it. A killed daemon's orphan with the same lease id as a live dib differs in its
        // start time, so only it goes.
        let held: Lease =
            serde_json::from_str(&pg.replace("collie-4-1793225844000", "collie-7-1793229000000"))
                .unwrap();
        assert_eq!(
            orphans("collie-7-1793225000000\ncollie-7-1793229000000\n", &[held]),
            ["collie-7-1793225000000"]
        );
        assert_eq!(orphans("", &[]), Vec::<String>::new());
    }
}
