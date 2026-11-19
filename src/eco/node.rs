use super::classify::heuristic;
use super::{Ctx, Ecosystem, Level, Resource, Source, Target, Task, port_need};
use crate::daemon::At as _;
use crate::logs::Record;
use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use std::process::Command;

pub(crate) struct Node;

impl Ecosystem for Node {
    fn id(&self) -> &'static str {
        "node"
    }

    fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
        let Some(root) = dir.ancestors().find(|d| d.join("package.json").is_file()) else {
            return Ok(vec![]);
        };
        let pkg: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("package.json"))?)?;
        Ok(pkg
            .at("scripts")
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, _)| Target {
                name: name.clone(),
                ecosystem: self.id().into(),
                dir: root.into(),
                kind: if name == "test" || name.starts_with("test:") {
                    "test"
                } else {
                    "script"
                }
                .into(),
                package: pkg.at("name").as_str().map(Into::into),
                needs_port: name == "dev" || name == "start",
                port: None,
                cargo_target_dir: None,
                offload: None,
            })
            .collect())
    }

    fn needs(&self, t: &Target) -> Vec<Resource> {
        port_need(t)
    }

    fn build(&self, _: &Target, _: &Ctx) -> Option<Command> {
        None
    }

    fn run(&self, t: &Target, _: &Ctx) -> Command {
        // Nearest lockfile up the tree, so a workspace package uses its root's pm;
        // package-lock.json is listed so it stops the walk.
        // ponytail: walks to /, so a stray lockfile above the project picks the pm; stop at the
        // first non-workspace package.json if that bites
        let locks = [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
            ("package-lock.json", "npm"),
        ];
        let pm = t
            .dir
            .ancestors()
            .find_map(|d| locks.iter().find(|(f, _)| d.join(f).exists()))
            .map_or("npm", |(_, pm)| pm);
        let mut cmd = Command::new(pm);
        _ = cmd.args(["run", &t.name]).current_dir(&t.dir);
        if pm == "npm" {
            // So run args reach the script: npm takes `--fix` after the script name as its own
            // config.
            _ = cmd.arg("--");
        }
        cmd
    }

    fn classify(&self, src: Source, line: &str) -> (Level, String) {
        (heuristic(src, line), line.into())
    }

    /// A `test` script can run anything, as a task can.
    // ponytail: of node's runners only node:test's TAP is counted, not vitest's or jest's; add
    // their lines to Task's.
    fn outcome(&self, line: &str) -> Option<&'static str> {
        Task.outcome(line)
    }

    fn results(&self, t: &Target, ctx: &Ctx, recs: &[(String, Record)]) -> Option<Value> {
        Task.results(t, ctx, recs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::testkit::*;

    #[test]
    fn node_test_scripts_are_tests_and_not_ok_is_an_error() {
        let ts = Node.detect(&fixture("node-app")).unwrap();
        let t = ts.iter().find(|t| t.name == "test").unwrap();
        assert_eq!(t.kind, "test");
        assert!(
            ts.iter()
                .filter(|other| other.name != "test")
                .all(|other| other.kind == "script")
        );
        let (recs, code) = classified(&Node, Node.run(t, &Ctx::default()));
        assert_eq!(code, Some(1_i32));
        assert!(recs.contains(&(Level::Error, "not ok 2 - fails".into())), "{recs:#?}");
    }

    #[test]
    fn node_scripts_and_port_needs() {
        let targets = Node.detect(&fixture("node-app")).unwrap();
        let needs: Vec<_> =
            targets.iter().map(|t| (t.name.as_str(), !Node.needs(t).is_empty())).collect();
        assert_eq!(needs, [("dev", true), ("lint", false), ("test", false)]);
    }

    #[test]
    fn node_pm_from_nearest_lockfile() {
        let pm = |dir| {
            Node.run(&Node.detect(&fixture(dir)).unwrap()[0], &Ctx::default())
                .get_program()
                .to_owned()
        };
        assert_eq!(
            [pm("pnpm-ws/packages/web"), pm("bun-app"), pm("node-app")],
            ["pnpm", "bun", "npm"]
        );
    }
}
