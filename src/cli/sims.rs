use super::print;
use crate::daemon::At as _;
use crate::tui::SEP;
use crate::{SimsCmd, request};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::env;

/// `collie sims`: stores a target's simulator or template, or lists runtimes, devices and
/// templates.
pub(crate) fn cmd_sims(json: bool, cmd: Option<&SimsCmd>) -> Result<()> {
    let out = |value: Value| print(json, &value);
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
            let head_on = head.as_ref().map(|flag| flag == "on");
            let params = json!({"target": target, "device": device, "runtime": runtime,
                "reset": reset, "head": head_on, "physical": physical, "slim": slim});
            out(request("sim.set", params)?);
        }
        Some(SimsCmd::Template { target, rm }) => {
            // The env picks the Xcode (DEVELOPER_DIR) the clone uses, as for `run`.
            let env: HashMap<_, _> = env::vars().collect();
            out(request("sim.template", json!({"target": target, "rm": rm, "env": env}))?);
        }
        None => {
            let reply = request("sims", json!({}))?;
            if json {
                println!("{reply}");
                return Ok(());
            }
            for rt in reply.at("runtimes").as_array().into_iter().flatten() {
                let devices: Vec<_> = rt["devices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|device| device["name"].as_str())
                    .collect();
                println!("{}: {}", rt["name"].as_str().unwrap_or_default(), devices.join(", "));
            }
            let text = |field: &Value| field.as_str().unwrap_or_default().to_owned();
            for device in reply.at("physical").as_array().into_iter().flatten() {
                let off = if device["developer_mode"] == false {
                    format!("{SEP}Developer Mode off")
                } else {
                    String::new()
                };
                println!(
                    "physical: {}{SEP}{}{SEP}{}{SEP}{}{off}  {}",
                    text(&device["name"]),
                    text(&device["model"]),
                    text(&device["os"]),
                    text(&device["state"]),
                    text(&device["udid"])
                );
            }
            if let Some(err) = reply.at("physical_error").as_str() {
                println!("physical: {err}");
            }
            for template in reply.at("templates").as_array().into_iter().flatten() {
                println!(
                    "template: {}{SEP}{}{SEP}{}  {}  ({})",
                    text(&template["target"]),
                    text(&template["device"]),
                    text(&template["runtime"]),
                    text(&template["udid"]),
                    text(&template["repo"])
                );
            }
        }
    }
    Ok(())
}
