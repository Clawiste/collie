use std::process::Command;

fn skill(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_collie"))
        .arg("skill")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "`collie skill` {args:?} prints a guide");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn the_guide_sends_agents_to_every_topic() {
    let guide = skill(&[]);
    assert!(
        guide.starts_with("---\nname: collie\n"),
        "the guide keeps its skill front matter"
    );
    for (topic, title) in [
        ("tests", "# Tests\n"),
        ("ios", "# iOS apps"),
        ("databases", "# Databases\n"),
        ("problems", "# Problems\n"),
    ] {
        let pointer = format!("| `collie skill {topic}` |");
        assert!(guide.contains(&pointer), "the guide says when to read {topic}");
        assert!(skill(&[topic]).starts_with(title), "`collie skill {topic}` prints that topic");
    }
}
