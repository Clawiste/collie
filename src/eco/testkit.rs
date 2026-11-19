use super::{Ecosystem, Level, Source};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// Each output line of `cmd` with the level `classify` gives it, and the exit code.
pub(super) fn classified(
    eco: &dyn Ecosystem,
    mut cmd: Command,
) -> (Vec<(Level, String)>, Option<i32>) {
    let out = cmd
        .env("CARGO_TARGET_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/target/fixtures"))
        .output()
        .unwrap();
    let lines = |bytes: &[u8], src| {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(|line| eco.classify(src, line))
            .collect::<Vec<_>>()
    };
    let mut all = lines(&out.stdout, Source::Stdout);
    all.extend(lines(&out.stderr, Source::Stderr));
    (all, out.status.code())
}
