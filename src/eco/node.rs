use super::classify::heuristic;
use super::{Ctx, Ecosystem, Level, Resource, Source, Target, Task, port_need};
use crate::daemon::At as _;
use crate::logs::Record;
use anyhow::Result;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

pub(crate) struct Node;

impl Ecosystem for Node {
    fn id(&self) -> &'static str {
        "node"
    }

    fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
        let Some(root) = dir.ancestors().find(|ancestor| ancestor.join("package.json").is_file())
        else {
            return Ok(vec![]);
        };
        let pkg: Value = serde_json::from_str(&fs::read_to_string(root.join("package.json"))?)?;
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
                profile: None,
            })
            .collect())
    }

    fn needs(&self, target: &Target) -> Vec<Resource> {
        port_need(target)
    }

    fn build(&self, _: &Target, _: &Ctx) -> Option<Command> {
        None
    }

    fn run(&self, target: &Target, _: &Ctx) -> Command {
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
        let pm = target
            .dir
            .ancestors()
            .find_map(|ancestor| locks.iter().find(|(file, _)| ancestor.join(file).exists()))
            .map_or("npm", |(_, pm)| pm);
        let mut cmd = Command::new(pm);
        _ = cmd.args(["run", &target.name]).current_dir(&target.dir);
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

    fn results(&self, target: &Target, ctx: &Ctx, recs: &[(String, Record)]) -> Option<Value> {
        Task.results(target, ctx, recs)
    }

    /// As `outcome`: a script can run anything, cargo included.
    fn continues(&self, open: &str, line: &str) -> bool {
        Task.continues(open, line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::group;
    use crate::eco::testkit::*;

    /// Fixture `name`'s text and its records, one file a stream, as the daemon groups them.
    fn grouped(name: &str) -> (String, Vec<String>) {
        let text = fs::read_to_string(fixture(name)).unwrap();
        let records =
            group(&text.lines().collect::<Vec<_>>(), |head, line| Node.continues(head, line));
        (text, records)
    }

    #[test]
    fn a_code_frame_joins_its_error_and_the_banner_stays_apart() {
        // Captured from `next dev` (Next.js 15.5.19).
        let (stdout, out) = grouped("next-dev-stdout.txt");
        assert_eq!(
            out,
            stdout.lines().collect::<Vec<_>>(),
            "a record a line: the banner is a console.log a line"
        );
        let (stderr, records) = grouped("next-dev-stderr.txt");
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(
            records,
            [
                lines[0].to_owned(),
                lines[1..7].join("\n"),
                lines[8].to_owned()
            ],
            "the frame joins the line above it; the blank after it is dropped"
        );
    }

    #[test]
    fn vite_and_vitest_frames_join_the_line_above_them() {
        // Captured with ai-rss-admin's Vite 8.1.0 (`vite build` of an HTML parse error and of a
        // syntax error, which rolldown reports; `vite`'s banner) and Vitest 4.1.9 (a failing
        // test), their paths replaced with `/Users/dev/…`.
        for name in [
            "vite-dev-stdout.txt",
            "vite-build-stdout.txt",
            "vitest-fail-stdout.txt",
        ] {
            let (text, records) = grouped(name);
            assert_eq!(records, text.lines().collect::<Vec<_>>(), "a record a line: {name}");
        }
        let (vite, vite_records) = grouped("vite-build-stderr.txt");
        let vite_lines: Vec<&str> = vite.lines().collect();
        assert_eq!(
            vite_records,
            [
                vite_lines[0].to_owned(),
                vite_lines[1].to_owned(),
                vite_lines[2..9].join("\n")
            ],
            "Vite's `2  |  <code>` frame joins the ` at <path>` line above it"
        );
        let (rolldown, rolldown_records) = grouped("vite-build-syntax-stderr.txt");
        let rolldown_lines: Vec<&str> = rolldown.lines().collect();
        let mut rolldown_expected: Vec<String> =
            rolldown_lines[..4].iter().map(|&line| line.into()).collect();
        rolldown_expected.push(rolldown_lines[4..11].join("\n"));
        rolldown_expected.extend(rolldown_lines[12..].iter().map(|&line| line.to_owned()));
        assert_eq!(
            rolldown_records, rolldown_expected,
            "rolldown's frame, from its top to its bottom, joins the message above it"
        );
        let (vitest, vitest_records) = grouped("vitest-fail-stderr.txt");
        let vitest_lines: Vec<&str> = vitest.lines().collect();
        let mut expected: Vec<String> =
            vitest_lines[..13].iter().map(|&line| line.into()).collect();
        expected.extend([
            vitest_lines[13..20].join("\n"),
            vitest_lines[21].into(),
            vitest_lines[22].into(),
        ]);
        assert_eq!(
            vitest_records, expected,
            "Vitest's `  5| <code>` frame joins its ` \u{276f} <path>` line"
        );
    }

    #[test]
    fn node_test_scripts_are_tests_and_not_ok_is_an_error() {
        let ts = Node.detect(&fixture("node-app")).unwrap();
        let target = ts.iter().find(|target| target.name == "test").unwrap();
        assert_eq!(target.kind, "test");
        assert!(
            ts.iter()
                .filter(|other| other.name != "test")
                .all(|other| other.kind == "script")
        );
        let (recs, code) = classified(&Node, Node.run(target, &Ctx::default()));
        assert_eq!(code, Some(1_i32));
        assert!(recs.contains(&(Level::Error, "not ok 2 - fails".into())), "{recs:#?}");
    }

    #[test]
    fn node_scripts_and_port_needs() {
        let targets = Node.detect(&fixture("node-app")).unwrap();
        let needs: Vec<_> = targets
            .iter()
            .map(|target| (target.name.as_str(), !Node.needs(target).is_empty()))
            .collect();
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
