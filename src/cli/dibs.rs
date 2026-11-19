use crate::{LeaseCmd, request};
use anyhow::Result;
use serde_json::{Value, json};

/// `collie dibs`: the daemon's response to the lease request.
pub(crate) fn cmd_lease(cmd: &LeaseCmd) -> Result<Value> {
    Ok(match cmd {
        LeaseCmd::Acquire {
            resource,
            pid,
            priority,
            name,
            image,
            preferred,
            wait,
            timeout,
            device,
            runtime,
        } => request(
            "lease.acquire",
            json!({"resource": resource, "pid": pid, "priority": priority, "name": name,
                "image": image, "preferred": preferred, "wait": wait, "timeout_ms": timeout,
                "device": device, "runtime": runtime}),
        )?,
        LeaseCmd::Release { id, pid } => request("lease.release", json!({"id": id, "pid": pid}))?,
        LeaseCmd::Renew { id } => request("lease.renew", json!({"id": id}))?,
        LeaseCmd::List => request("lease.list", json!({}))?,
    })
}
