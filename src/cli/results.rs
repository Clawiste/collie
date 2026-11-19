use super::print;
use crate::daemon::At as _;
use crate::request;
use anyhow::Result;
use serde_json::Value;

pub(crate) fn cmd_problems(json: bool, p: Value) -> Result<()> {
    let v = request("problems", p)?;
    if json {
        print(json, &v);
        return Ok(());
    }
    // In the compiler's shape, so it greps and opens in editors.
    for i in v.at("items").as_array().into_iter().flatten() {
        let s = |k: &str| i[k].as_str().unwrap_or_default().to_owned();
        let col = i["col"].as_u64().map_or(String::new(), |c| format!(":{c}"));
        let kind = if s("kind") == "todo" { s("tag") } else { s("kind") };
        let from: Vec<String> = i["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|source| source["target"].as_str().map(String::from))
            .collect();
        let from = if from.is_empty() {
            String::new()
        } else {
            format!("  [{}]", from.join(", "))
        };
        let new = if i["new"] == true { " (new)" } else { "" };
        let at = if s("path").is_empty() {
            String::new()
        } else {
            format!("{}:{}{col}: ", s("path"), i["line"])
        };
        println!("{at}{kind}: {}{from}{new}", s("message"));
    }
    Ok(())
}

pub(crate) fn cmd_tests(json: bool, p: Value) -> Result<()> {
    let v = request("tests", p)?;
    if json {
        print(json, &v);
        return Ok(());
    }
    for t in v.at("tests").as_array().into_iter().flatten() {
        let mark = match t["status"].as_str() {
            Some("passed") => "✓",
            Some("skipped") => "⊘",
            _ => "✗",
        };
        let took = t["duration_ms"].as_u64().map_or(String::new(), |ms| format!("  {ms}ms"));
        println!("{mark} {}{took}", t["id"].as_str().unwrap_or_default());
        let f = &t["failure"];
        if f.is_object() {
            let line = f["line"].as_u64().map_or(String::new(), |l| format!(":{l}"));
            let at = f["file"].as_str().map_or(String::new(), |file| format!("{file}{line}  "));
            println!("    {at}{}", f["message"].as_str().unwrap_or_default().replace('\n', " "));
        }
    }
    Ok(())
}
