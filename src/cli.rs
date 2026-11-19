use serde_json::Value;

mod dibs;
mod logs;
mod results;
mod sims;
mod start;
mod status;

pub(crate) use dibs::cmd_lease;
pub(crate) use logs::cmd_logs;
pub(crate) use results::{cmd_problems, cmd_tests};
pub(crate) use sims::cmd_sims;
pub(crate) use start::{cmd_start, cmd_wait};
pub(crate) use status::{cmd_history, cmd_status};

pub(crate) fn print(json: bool, v: &Value) {
    if json {
        return println!("{v}");
    }
    let scalar = |x: &Value| x.as_str().map_or_else(|| x.to_string(), Into::into);
    let Some(obj) = v.as_object() else {
        return println!("{}", scalar(v));
    };
    for (k, val) in obj {
        let Some(items) = val.as_array() else {
            println!("{k}: {}", scalar(val));
            continue;
        };
        println!("{k}:");
        for item in items {
            let row = item.as_object().map_or_else(
                || scalar(item),
                |o| {
                    o.iter()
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
