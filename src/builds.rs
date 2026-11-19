//! Build slots: how many builds (build steps, `exec` commands, test runs, CI jobs holding a build
//! dib) run at once. The cap drops while the slot holders' processes use too much CPU or memory,
//! and climbs back once they don't; it never drops below one.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

/// Samples this far apart; the controller's counts below are in samples.
pub(crate) const EVERY_MS: u64 = 5000;
/// Over a threshold this many samples in a row (10 s) lowers the cap by one.
const OVER: u32 = 2;
/// Under 80% of both thresholds this many samples in a row (30 s) raises it by one.
const UNDER: u32 = 6;

/// The `[builds]` table of the global config. Read again on every sample, so an edit applies
/// without a daemon restart (which would stop every process).
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Knobs {
    /// Most builds at once.
    pub max: usize,
    /// Percent of all cores the slot holders' processes may use together.
    pub cpu: f64,
    /// Percent of RAM the slot holders' processes may use together.
    pub memory: f64,
}

impl Knobs {
    fn defaults(cores: usize) -> Self {
        // ponytail: cores / 4 because one xcodebuild or cargo build already spreads over every
        // core; tune per machine.
        Self {
            max: cores.div_euclid(4).max(1),
            cpu: 70.0,
            memory: 50.0,
        }
    }
}

#[derive(Deserialize, Default)]
struct File {
    builds: Option<Partial>,
    remote: Option<Remote>,
}

/// The `[remote]` table: another Mac's daemon that takes slot work when this one has no free slot.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Remote {
    /// The ssh destination its socket is forwarded from; without one, `socket` is a path on this
    /// machine (tests).
    pub host: Option<String>,
    /// Its daemon's socket, on its machine.
    pub socket: String,
    /// Absolute path prefixes here and where the same trees live there, one to one.
    #[serde(default)]
    pub paths: BTreeMap<String, String>,
}

impl Remote {
    /// How it shows in logs and status: its ssh host, else `remote`.
    pub(crate) fn name(&self) -> &str {
        self.host.as_deref().unwrap_or("remote")
    }
}

/// The `[remote]` table of the config at `path`; None without one, or when the file doesn't parse
/// (`knobs` reports that as `config_error`).
pub(crate) fn remote(path: &Path) -> Option<Remote> {
    toml::from_str::<File>(&fs::read_to_string(path).ok()?).ok()?.remote
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Partial {
    max: Option<usize>,
    cpu: Option<f64>,
    memory: Option<f64>,
}

/// `~/.config/collie/config.toml` (or under `$XDG_CONFIG_HOME`); beside the state when
/// `COLLIE_STATE_DIR` isolates a daemon (tests).
pub(crate) fn config_path() -> PathBuf {
    if let Some(dir) = env::var_os("COLLIE_STATE_DIR") {
        return PathBuf::from(dir).join("config.toml");
    }
    let base = env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()).map(PathBuf::from);
    base.unwrap_or_else(|| {
        env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".config")
    })
    .join("collie/config.toml")
}

/// The knobs `path` sets over the defaults for `cores`; with the defaults, the reason when it
/// doesn't parse.
pub(crate) fn knobs(path: &Path, cores: usize) -> (Knobs, Option<String>) {
    let defaults = Knobs::defaults(cores);
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return (defaults, None),
        Err(err) => return (defaults, Some(format!("{}: {err}", path.display()))),
    };
    match toml::from_str::<File>(&text) {
        Ok(file) => {
            let partial = file.builds.unwrap_or_default();
            (
                Knobs {
                    max: partial.max.unwrap_or(defaults.max).max(1),
                    cpu: partial.cpu.unwrap_or(defaults.cpu),
                    memory: partial.memory.unwrap_or(defaults.memory),
                },
                None,
            )
        }
        Err(err) => (defaults, Some(format!("{}: {err}", path.display()))),
    }
}

/// Logical cores and RAM in bytes.
pub(crate) fn machine() -> (usize, u64) {
    let cores = thread::available_parallelism().map_or(1, NonZero::get);
    let ram = if cfg!(target_os = "macos") {
        Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .and_then(|text| text.trim().parse().ok())
    } else {
        let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))
            .and_then(|kb| kb.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .map(|kb| kb.saturating_mul(1024))
    };
    (cores, ram.unwrap_or(0))
}

/// One `ps` row: pid, parent pid, CPU in percent of one core, resident memory in bytes.
pub(crate) type Row = (u32, u32, f64, u64);

/// Every process on the machine, from one `ps`.
pub(crate) fn sample() -> Vec<Row> {
    let out = Command::new("ps").args(["-A", "-o", "pid=,ppid=,%cpu=,rss="]).output();
    let text = out
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (pid, parent, cpu, rss) = (
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
                fields.next()?.parse::<u64>().ok()?,
            );
            Some((pid, parent, cpu, rss.saturating_mul(1024)))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct Usage {
    /// Percent of one core, summed: 250 is two and a half cores.
    pub cpu: f64,
    /// Resident bytes, summed.
    pub mem: u64,
}

/// `root` and all its descendants, by parent pid. Not by process group: xcodebuild puts its build
/// service, and that its compilers, each in a group of its own.
pub(crate) fn tree(rows: &[Row], root: u32) -> Vec<u32> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(pid, ppid, ..) in rows {
        kids.entry(ppid).or_default().push(pid);
    }
    let (mut out, mut todo) = (vec![], vec![root]);
    while let Some(pid) = todo.pop() {
        if rows.iter().any(|row| row.0 == pid) {
            out.push(pid);
        }
        todo.extend(kids.get(&pid).into_iter().flatten().filter(|&&kid| kid != pid));
    }
    out
}

pub(crate) fn usage(rows: &[Row], pids: &[u32]) -> Usage {
    rows.iter()
        .filter(|row| pids.contains(&row.0))
        .fold(Usage::default(), |sum, row| Usage {
            cpu: sum.cpu + row.2,
            mem: sum.mem.saturating_add(row.3),
        })
}

/// The cap and the pressure controller behind it.
#[derive(Debug, Serialize)]
pub(crate) struct Slots {
    /// Builds that may run at once now: between 1 and `knobs.max`.
    pub(crate) cap: usize,
    pub(crate) knobs: Knobs,
    pub(crate) cores: usize,
    pub(crate) ram: u64,
    /// collie's processes and the build dibs' together, at the last sample.
    pub(crate) usage: Usage,
    /// Every slot holder but one (the oldest CI holder, else the oldest) runs at background
    /// priority until the pressure is gone.
    pub(crate) slowed: bool,
    /// Holding a slot, oldest first.
    pub(crate) running: Vec<String>,
    /// Waiting for one: prioritised entries first, each group in arrival order.
    pub(crate) queued: Vec<String>,
    /// Why the config file was ignored, if it was.
    pub(crate) config_error: Option<String>,
    /// The `[remote]` daemon's slots at its last reading: `{"host", "cap", "running", "queued",
    /// "version", "at", "error"}`, counts, `at` in Unix ms, `error` null or why it takes no work
    /// (unreachable, version mismatch). Null without a `[remote]`.
    pub(crate) remote: Option<serde_json::Value>,
    #[serde(skip)]
    prioritised: HashSet<String>,
    #[serde(skip)]
    over: u32,
    #[serde(skip)]
    under: u32,
}

#[cfg(test)]
impl Default for Slots {
    fn default() -> Self {
        Self::new(Knobs::defaults(4), 4, 0)
    }
}

impl Slots {
    pub(crate) fn new(knobs: Knobs, cores: usize, ram: u64) -> Self {
        Self {
            cap: knobs.max,
            knobs,
            cores,
            ram,
            usage: Usage::default(),
            slowed: false,
            running: vec![],
            queued: vec![],
            config_error: None,
            remote: None,
            prioritised: HashSet::new(),
            over: 0,
            under: 0,
        }
    }

    /// Whether a process starting now would wait for a slot: none is free, or others wait already.
    pub(crate) const fn would_queue(&self) -> bool {
        self.running.len() >= self.cap || !self.queued.is_empty()
    }

    /// Whether the remote may take work at `now` from a daemon at commit `ours`: read recently,
    /// without an error, at the same known commit.
    pub(crate) fn remote_usable(&self, now: u64, ours: &str) -> bool {
        // ponytail: two samples, not one: a reading is up to a sample plus the round trip old just
        // before the next.
        let fresh = |reading: &serde_json::Value| {
            reading["at"].as_u64().is_some_and(|at| now.saturating_sub(at) <= 2 * EVERY_MS)
        };
        self.remote.as_ref().is_some_and(|reading| {
            fresh(reading)
                && reading["error"].is_null()
                && ours != "unknown"
                && reading["version"] == ours
        })
    }

    /// `remote_usable`, with a slot free there and nothing (a CI job's dib included) waiting for
    /// one; `pending`: runs on their way there that its reading doesn't count yet.
    pub(crate) fn remote_idle(&self, now: u64, ours: &str, pending: usize) -> bool {
        let n = |key: &str| {
            self.remote
                .as_ref()
                .and_then(|reading| reading[key].as_u64())
                .unwrap_or_default()
        };
        self.remote_usable(now, ours)
            && n("running").saturating_add(u64::try_from(pending).unwrap_or(u64::MAX)) < n("cap")
            && n("queued") == 0
    }

    /// Queues `id` again where it was, at the front, but behind the prioritised entries: a move to
    /// the remote failed.
    pub(crate) fn put_back(&mut self, id: String) {
        let at = self.queued.iter().take_while(|entry| self.prioritised.contains(*entry)).count();
        self.queued.insert(at, id);
    }

    /// Whether `id`, queued, may take a slot now: one is free and nobody queued before it.
    pub(crate) fn may_start(&self, id: &str) -> bool {
        self.running.len() < self.cap && self.queued.first().is_some_and(|entry| entry == id)
    }

    /// Queues `id` last; with `first`, ahead of every entry queued without it but behind those
    /// queued with it.
    pub(crate) fn enqueue(&mut self, id: String, first: bool) {
        let at = if first {
            self.queued.iter().take_while(|entry| self.prioritised.contains(*entry)).count()
        } else {
            self.queued.len()
        };
        if first {
            _ = self.prioritised.insert(id.clone());
        }
        self.queued.insert(at, id);
    }

    pub(crate) fn leave(&mut self, id: &str) {
        self.queued.retain(|entry| entry != id);
        _ = self.prioritised.remove(id);
    }

    /// Takes in one sample of the slot holders' total usage, under (possibly new) knobs.
    pub(crate) fn step(&mut self, knobs: Knobs, usage: Usage) {
        self.knobs = knobs;
        self.usage = usage;
        self.cap = self.cap.min(knobs.max);
        // In KiB, which `f64::from` takes exactly up to 4 TiB: both come in whole KiB (`ps` RSS,
        // `hw.memsize`, `MemTotal`).
        let kib = |bytes: u64| f64::from(u32::try_from(bytes.div_euclid(1024)).unwrap_or(u32::MAX));
        let cpu_limit = knobs.cpu * f64::from(u32::try_from(self.cores).unwrap_or(u32::MAX));
        let mem_limit = knobs.memory / 100.0_f64 * kib(self.ram);
        let over = usage.cpu > cpu_limit || (self.ram > 0 && kib(usage.mem) > mem_limit);
        let under = usage.cpu < 0.8_f64 * cpu_limit
            && (self.ram == 0 || kib(usage.mem) < 0.8_f64 * mem_limit);
        (self.over, self.under) = (
            if over { self.over.saturating_add(1) } else { 0 },
            if under { self.under.saturating_add(1) } else { 0 },
        );
        if self.over >= OVER {
            // Below what runs now, or a cap above the running count would change nothing.
            // ponytail: steps down every 10 s while the pressure lasts; wait for running builds to
            // end first if it drops to 1 too eagerly.
            self.cap = (self.cap.min(self.running.len()).saturating_sub(1)).max(1);
            self.slowed = true;
            self.over = 0;
        } else if self.under >= UNDER {
            self.cap = self.cap.saturating_add(1).min(knobs.max);
            self.slowed = false;
            self.under = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;

    const GB: u64 = 1 << 30;
    fn knobs(max: usize) -> Knobs {
        Knobs { max, cpu: 70.0, memory: 50.0 }
    }
    fn busy(slots: &mut Slots, n: usize) {
        slots.running = (0..n).map(|i| i.to_string()).collect();
    }

    #[test]
    fn a_tree_follows_parents_across_process_groups() {
        // collie's shell 10 → xcodebuild 11 → build service 12 → two compilers; 20 is someone
        // else's.
        let rows = [
            (10, 1, 0.0_f64, 1),
            (11, 10, 5.0_f64, 2),
            (12, 11, 1.0_f64, 4),
            (13, 12, 95.0_f64, 8),
            (14, 12, 90.0_f64, 16),
            (20, 1, 99.0_f64, 32),
        ];
        let mut pids = tree(&rows, 10);
        pids.sort_unstable();
        assert_eq!(pids, [10, 11, 12, 13, 14]);
        assert_eq!(usage(&rows, &pids), Usage { cpu: 191.0, mem: 31 });
        assert!(tree(&rows, 99).is_empty(), "a gone root has no tree");
    }

    #[test]
    fn pressure_lowers_the_cap_below_what_runs_but_never_below_one() {
        let mut slots = Slots::new(knobs(4), 10, 32 * GB);
        busy(&mut slots, 3);
        let hot = Usage { cpu: 900.0, mem: GB };
        slots.step(knobs(4), hot);
        assert_eq!(slots.cap, 4, "one hot sample is noise");
        slots.step(knobs(4), hot);
        assert_eq!((slots.cap, slots.slowed), (2, true), "below the 3 running, so the next waits");
        for _ in 0_i32..10_i32 {
            slots.step(knobs(4), hot);
        }
        assert_eq!(slots.cap, 1);
        let memory_hot = Usage { cpu: 0.0, mem: 17 * GB };
        let mut by_memory = Slots::new(knobs(2), 10, 32 * GB);
        busy(&mut by_memory, 2);
        by_memory.step(knobs(2), memory_hot);
        by_memory.step(knobs(2), memory_hot);
        assert_eq!(by_memory.cap, 1, "memory over half the RAM counts too");
    }

    #[test]
    fn calm_raises_the_cap_back_to_max_and_ends_the_slowdown() {
        let mut slots = Slots::new(knobs(3), 10, 32 * GB);
        (slots.cap, slots.slowed) = (1, true);
        let calm = Usage { cpu: 100.0, mem: GB };
        for _ in 0_i32..5_i32 {
            slots.step(knobs(3), calm);
        }
        assert_eq!((slots.cap, slots.slowed), (1, true), "30 s of calm first");
        slots.step(knobs(3), calm);
        assert_eq!((slots.cap, slots.slowed), (2, false));
        for _ in 0_i32..30_i32 {
            slots.step(knobs(3), calm);
        }
        assert_eq!(slots.cap, 3, "never above max");
        let between = Usage { cpu: 600.0, mem: GB };
        slots.cap = 2;
        for _ in 0_i32..30_i32 {
            slots.step(knobs(3), between);
        }
        assert_eq!(slots.cap, 2, "between 80% and the threshold holds the cap where it is");
        slots.step(knobs(1), calm);
        assert_eq!(slots.cap, 1, "a lower max in the config applies at once");
    }

    #[test]
    fn slots_go_in_arrival_order() {
        let mut slots = Slots::new(knobs(1), 4, GB);
        slots.queued = vec!["a".into(), "b".into()];
        assert!(slots.may_start("a") && !slots.may_start("b"));
        slots.running.push(slots.queued.remove(0));
        assert!(!slots.may_start("b"), "the one slot is taken");
    }

    #[test]
    fn a_prioritised_entry_goes_ahead_of_waiting_ones_but_behind_earlier_prioritised_ones() {
        let mut slots = Slots::new(knobs(1), 4, GB);
        slots.running = vec!["agent".into()];
        for (id, first) in [("a", false), ("ci1", true), ("b", false), ("ci2", true)] {
            slots.enqueue(id.into(), first);
        }
        assert_eq!(slots.queued, ["ci1", "ci2", "a", "b"]);
        assert_eq!(slots.running, ["agent"], "a running holder is never displaced");
        assert!(!slots.may_start("ci1"), "and keeps its slot until it ends");
        slots.running.clear();
        assert!(slots.may_start("ci1"));
        slots.leave("ci1");
        slots.running.push("ci1".into());
        slots.enqueue("ci3".into(), true);
        assert_eq!(
            slots.queued,
            ["ci2", "ci3", "a", "b"],
            "one that left is no longer counted among the prioritised"
        );
    }

    #[test]
    fn a_process_would_queue_with_every_slot_taken_or_others_waiting() {
        let mut slots = Slots::new(knobs(2), 4, GB);
        assert!(!slots.would_queue());
        busy(&mut slots, 1);
        assert!(!slots.would_queue(), "one of two taken");
        slots.queued = vec!["dibs:1".into()];
        assert!(slots.would_queue(), "a free slot, but a CI dib is about to take it");
        slots.queued.clear();
        slots.cap = 1;
        assert!(slots.would_queue(), "the cap dropped under pressure");
    }

    #[test]
    fn the_remote_is_idle_only_when_fresh_free_error_free_and_at_our_commit() {
        let at = |slots: &mut Slots, reading: serde_json::Value| slots.remote = Some(reading);
        let mut slots = Slots::new(knobs(1), 4, GB);
        let idle = serde_json::json!({
            "host": "mini", "cap": 2_i32, "running": 1_i32, "queued": 0_i32, "version": "abc",
            "at": 1_000_i32, "error": null
        });
        assert!(!slots.remote_idle(1000, "abc", 0), "no reading yet");
        at(&mut slots, idle.clone());
        assert!(slots.remote_idle(1000, "abc", 0));
        assert!(
            !slots.remote_idle(1000, "abc", 1),
            "its free slot is already spoken for by a run on its way there"
        );
        assert!(!slots.remote_idle(1000 + 2 * EVERY_MS + 1, "abc", 0), "a stale reading");
        let with = |key: &str, value: serde_json::Value| {
            let mut reading = idle.clone();
            reading[key] = value;
            reading
        };
        at(&mut slots, with("queued", 1_i32.into()));
        assert!(
            !slots.remote_idle(1000, "abc", 0) && slots.remote_usable(1000, "abc"),
            "a CI job queued there goes first"
        );
        at(&mut slots, with("cap", 1_i32.into()));
        assert!(!slots.remote_idle(1000, "abc", 0), "its cap dropped to what runs");
        at(&mut slots, with("version", "def".into()));
        assert!(!slots.remote_usable(1000, "abc"), "another commit");
        at(&mut slots, with("version", "unknown".into()));
        assert!(!slots.remote_usable(1000, "unknown"), "unknown on both sides is no match");
        at(&mut slots, with("error", "unreachable".into()));
        assert!(!slots.remote_usable(1000, "abc"));
    }

    #[test]
    fn a_put_back_entry_goes_first_but_behind_prioritised_ones() {
        let mut slots = Slots::new(knobs(1), 4, GB);
        slots.enqueue("ci".into(), true);
        slots.enqueue("b".into(), false);
        slots.put_back("a".into());
        assert_eq!(slots.queued, ["ci", "a", "b"]);
    }

    #[test]
    fn the_config_reads_a_remote_table() {
        let dir = env::temp_dir().join(format!("collie-remote-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        assert_eq!(remote(&path), None);
        let config = "[builds]\nmax = 1\n\
                    [remote]\nhost = \"macmini\"\nsocket = \"/s.sock\"\n\
                    [remote.paths]\n\"/a\" = \"/b\"\n";
        fs::write(&path, config).unwrap();
        let parsed = remote(&path).unwrap();
        assert_eq!(
            (
                parsed.name(),
                parsed.socket.as_str(),
                parsed.paths.get("/a").map(String::as_str)
            ),
            ("macmini", "/s.sock", Some("/b"))
        );
        assert_eq!(super::knobs(&path, 4).1, None, "the builds knobs still read");
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn the_config_sets_what_it_names_over_the_defaults() {
        let dir = env::temp_dir().join(format!("collie-builds-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        assert_eq!(
            super::knobs(&path, 10).0,
            Knobs { max: 2, cpu: 70.0, memory: 50.0 },
            "no file: defaults from the cores"
        );
        fs::write(&path, "[builds]\nmax = 3\ncpu = 50\n").unwrap();
        assert_eq!(super::knobs(&path, 10), (Knobs { max: 3, cpu: 50.0, memory: 50.0 }, None));
        fs::write(&path, "[builds]\nmax = 0\n").unwrap();
        assert_eq!(super::knobs(&path, 10).0.max, 1, "never below one");
        fs::write(&path, "[builds]\nmaxx = 3\n").unwrap();
        let (parsed, err) = super::knobs(&path, 10);
        assert_eq!(parsed.max, 2);
        assert!(
            err.is_some_and(|msg| msg.contains("maxx")),
            "a typo is reported, not silently ignored"
        );
        drop(fs::remove_dir_all(&dir));
    }
}
