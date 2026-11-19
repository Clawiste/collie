use super::print;
use crate::daemon::At as _;
use crate::{SimsCmd, request};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashMap;

/// `collie sims`: stores a target's simulator or template, or lists runtimes, devices and
/// templates.
pub(crate) fn cmd_sims(json: bool, cmd: Option<&SimsCmd>) -> Result<()> {
    let out = |v: Value| print(json, &v);
    match cmd {
        Some(SimsCmd::Set {
            target,
            device,
            runtime,
            reset,
            head,
            physical,
            slim,
        }) => {
            let head = head.as_ref().map(|h| h == "on");
            let p = json!({"target": target, "device": device, "runtime": runtime, "reset": reset,
                "head": head, "physical": physical, "slim": slim});
            out(request("sim.set", p)?);
        }
        Some(SimsCmd::Template { target, rm }) => {
            // The env picks the Xcode (DEVELOPER_DIR) the clone uses, as for `run`.
            let env: HashMap<_, _> = std::env::vars().collect();
            out(request("sim.template", json!({"target": target, "rm": rm, "env": env}))?);
        }
        None => {
            let v = request("sims", json!({}))?;
            if json {
                println!("{v}");
                return Ok(());
            }
            for rt in v.at("runtimes").as_array().into_iter().flatten() {
                let devices: Vec<_> = rt["devices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| d["name"].as_str())
                    .collect();
                println!("{}: {}", rt["name"].as_str().unwrap_or_default(), devices.join(", "));
            }
            let s = |field: &Value| field.as_str().unwrap_or_default().to_owned();
            for d in v.at("physical").as_array().into_iter().flatten() {
                let off = if d["developer_mode"] == false {
                    " · Developer Mode off"
                } else {
                    ""
                };
                println!(
                    "physical: {} · {} · {} · {}{off}  {}",
                    s(&d["name"]),
                    s(&d["model"]),
                    s(&d["os"]),
                    s(&d["state"]),
                    s(&d["udid"])
                );
            }
            if let Some(e) = v.at("physical_error").as_str() {
                println!("physical: {e}");
            }
            for t in v.at("templates").as_array().into_iter().flatten() {
                println!(
                    "template: {} · {} · {}  {}  ({})",
                    s(&t["target"]),
                    s(&t["device"]),
                    s(&t["runtime"]),
                    s(&t["udid"]),
                    s(&t["repo"])
                );
            }
        }
    }
    Ok(())
}
