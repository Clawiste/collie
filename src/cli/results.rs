use super::print;
use crate::daemon::At as _;
use crate::request;
use anyhow::Result;
use serde_json::Value;

pub(crate) fn cmd_problems(json: bool, params: Value) -> Result<()> {
    let reply = request("problems", params)?;
    if json {
        print(json, &reply);
        return Ok(());
    }
    // In the compiler's shape, so it greps and opens in editors.
    for i in reply.at("items").as_array().into_iter().flatten() {
        let get = |key: &str| i[key].as_str().unwrap_or_default().to_owned();
        let col = i["col"].as_u64().map_or(String::new(), |num| format!(":{num}"));
        let kind = if get("kind") == "todo" { get("tag") } else { get("kind") };
        let from: Vec<String> = i["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|source| source["target"].as_str().map(String::from))
            .collect();
        let from_note = if from.is_empty() {
            String::new()
        } else {
            format!("  [{}]", from.join(", "))
        };
        let new = if i["new"] == true { " (new)" } else { "" };
        let at = if get("path").is_empty() {
            String::new()
        } else {
            format!("{}:{}{col}: ", get("path"), i["line"])
        };
        println!("{at}{kind}: {}{from_note}{new}", get("message"));
    }
    Ok(())
}

pub(crate) fn cmd_tests(json: bool, params: Value) -> Result<()> {
    let reply = request("tests", params)?;
    if json {
        print(json, &reply);
        return Ok(());
    }
    for test in reply.at("tests").as_array().into_iter().flatten() {
        let mark = match test["status"].as_str() {
            Some("passed") => "\u{2713}",
            Some("skipped") => "\u{2298}",
            _ => "\u{2717}",
        };
        let took = test["duration_ms"].as_u64().map_or(String::new(), |ms| format!("  {ms}ms"));
        println!("{mark} {}{took}", test["id"].as_str().unwrap_or_default());
        let failure = &test["failure"];
        if failure.is_object() {
            let line = failure["line"].as_u64().map_or(String::new(), |num| format!(":{num}"));
            let at =
                failure["file"].as_str().map_or(String::new(), |file| format!("{file}{line}  "));
            println!(
                "    {at}{}",
                failure["message"].as_str().unwrap_or_default().replace('\n', " ")
            );
        }
    }
    Ok(())
}
