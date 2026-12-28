use crate::request;
use anyhow::Result;
use serde_json::{Value, json};

/// `collie pin`: the daemon's response to `pin.set`.
pub(crate) fn cmd_pin(target: &str, rm: bool) -> Result<Value> {
    request("pin.set", json!({"target": target, "pinned": !rm}))
}
