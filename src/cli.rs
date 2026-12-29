use serde_json::Value;

mod dibs;
mod events;
mod logs;
mod pins;
mod results;
mod sims;
mod start;
mod status;
mod update;

pub(crate) use dibs::cmd_lease;
pub(crate) use events::cmd_events;
pub(crate) use logs::cmd_logs;
pub(crate) use pins::cmd_pin;
pub(crate) use results::{cmd_problems, cmd_tests};
pub(crate) use sims::cmd_sims;
pub(crate) use start::{cmd_start, cmd_wait};
pub(crate) use status::{cmd_history, cmd_status};
pub(crate) use update::cmd_update;

pub(crate) fn print(json: bool, value: &Value) {
    if json {
        return println!("{value}");
    }
    let scalar = |x: &Value| x.as_str().map_or_else(|| x.to_string(), Into::into);
    let Some(obj) = value.as_object() else {
        return println!("{}", scalar(value));
    };
    for (key, val) in obj {
        let Some(items) = val.as_array() else {
            println!("{key}: {}", scalar(val));
            continue;
        };
        println!("{key}:");
        for item in items {
            let row = item.as_object().map_or_else(
                || scalar(item),
                |fields| {
                    fields
                        .iter()
                        .filter(|(_, x)| !x.is_null())
                        .map(|(field, x)| format!("{field}={}", scalar(x)))
                        .collect::<Vec<_>>()
                        .join("  ")
                },
            );
            println!("  {row}");
        }
    }
}
