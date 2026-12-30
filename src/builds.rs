//! Build slots: how many builds (build steps, `exec` commands, test runs, CI jobs holding a build
//! dib) run at once. The cap drops while the slot holders' processes use too much CPU or memory,
//! and climbs back once they don't; it never drops below one. While the whole machine, whatever
//! loads it, is short of CPU or memory, no build starts beside a running one.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "macos")]
use std::sync::LazyLock;
use std::thread;

/// Samples this far apart; the controller's counts below are in samples.
pub(crate) const EVERY_MS: u64 = 5000;
/// Over a threshold this many samples in a row (10 s) lowers the cap by one, or holds new builds.
const OVER: u32 = 2;
/// Under 80% of both thresholds this many samples in a row (30 s) raises it by one, or ends the
/// hold.
const UNDER: u32 = 6;
/// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warning, 4 critical.
const MEMORY_WARNING: u32 = 2;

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
    /// Percent of all cores everything on the machine may use together before a build waits for
    /// the running ones to end.
    pub machine_cpu: f64,
}

impl Knobs {
    fn defaults(cores: usize) -> Self {
        // ponytail: cores / 4 because one xcodebuild or cargo build already spreads over every
        // core; tune per machine.
        Self {
            max: cores.div_euclid(4).max(1),
            cpu: 70.0,
            memory: 50.0,
            machine_cpu: 85.0,
        }
    }
}

#[derive(Deserialize, Default)]
struct File {
    builds: Option<Partial>,
    remote: Option<Remote>,
    desktop: Option<Desktop>,
}

/// The `[desktop]` table: whether the daemon listens for the Herdr desktop app.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Desktop {
    enabled: bool,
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

/// Whether the config at `path` turns the port for the Herdr desktop app on; None when the file
/// can't be read or doesn't parse (`knobs` reports that as `config_error`).
pub(crate) fn desktop(path: &Path) -> Option<bool> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let file = toml::from_str::<File>(&text).ok()?;
            Some(file.desktop.is_some_and(|table| table.enabled))
        }
        Err(err) => (err.kind() == io::ErrorKind::NotFound).then_some(false),
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Partial {
    max: Option<usize>,
    cpu: Option<f64>,
    memory: Option<f64>,
    machine_cpu: Option<f64>,
}

/// `~/.config/collie/config.toml` (or under `$XDG_CONFIG_HOME`); beside the state when
/// `COLLIE_STATE_DIR` isolates a daemon (tests). Empty in unit tests, which no file can be read
/// from or written to, so none sees the person's own config.
pub(crate) fn config_path() -> PathBuf {
    if cfg!(test) {
        return PathBuf::new();
    }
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
                    machine_cpu: partial.machine_cpu.unwrap_or(defaults.machine_cpu),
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

/// CPU time all cores together have spent since boot, in ticks. Both counts wrap (macOS keeps 32
/// bits), so only the difference of two readings means anything.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ticks {
    busy: u32,
    idle: u32,
}

impl Ticks {
    /// Percent of all cores in use from `before` to `self`; None when no time passed.
    fn cpu_since(self, before: Self) -> Option<f64> {
        let busy = f64::from(self.busy.wrapping_sub(before.busy));
        let total = busy + f64::from(self.idle.wrapping_sub(before.idle));
        (total > 0.0_f64).then(|| 100.0_f64 * busy / total)
    }
}

// From libSystem, which std has no wrapper for.
#[cfg(target_os = "macos")]
unsafe extern "C" {
    safe fn mach_host_self() -> u32;
    fn host_statistics(host: u32, flavor: i32, info: *mut u32, count: *mut u32) -> i32;
}

#[cfg(target_os = "macos")]
pub(crate) fn ticks() -> Option<Ticks> {
    // Once: every `mach_host_self` call takes another reference to the port.
    static HOST: LazyLock<u32> = LazyLock::new(|| mach_host_self());
    // <mach/host_info.h>: HOST_CPU_LOAD_INFO fills user, system, idle and nice.
    let (mut info, mut count) = ([0_u32; 4], 4_u32);
    // SAFETY: `count` says how many u32s `info` has room for.
    let status = unsafe { host_statistics(*HOST, 3, info.as_mut_ptr(), &raw mut count) };
    let [user, system, idle, nice] = info;
    (status == 0_i32).then(|| Ticks {
        busy: user.wrapping_add(system).wrapping_add(nice),
        idle,
    })
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn ticks() -> Option<Ticks> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    // cpu user nice system idle iowait irq softirq steal …
    let fields: Vec<u64> = stat
        .lines()
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace()
        .map_while(|field| field.parse().ok())
        .collect();
    let &[user, nice, system, idle, iowait, irq, softirq, steal, ..] = fields.as_slice() else {
        return None;
    };
    let wrapped = |parts: &[u64]| {
        let sum = parts.iter().fold(0_u64, |sum, part| sum.wrapping_add(*part));
        u32::try_from(sum & u64::from(u32::MAX)).ok()
    };
    Some(Ticks {
        busy: wrapped(&[user, nice, system, irq, softirq, steal])?,
        idle: wrapped(&[idle, iowait])?,
    })
}

/// The whole machine's load, whoever causes it; None where a reading failed, which never holds a
/// build.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
pub(crate) struct Machine {
    /// Percent of all cores in use since the sample before.
    pub cpu: Option<f64>,
    /// The kernel's memory pressure level (`MEMORY_WARNING`).
    // ponytail: macOS only; Linux would read /proc/pressure/memory.
    pub memory_level: Option<u32>,
}

/// The machine's load since `before` (None: no CPU reading yet), and the ticks to pass next time.
///
/// Not the `%cpu` of `sample`'s rows summed: on a 10-core Mac kept at 100% by simulators and Swift
/// builds that read 37-88%, as `ps` misses the kernel and processes that ended (compilers).
pub(crate) fn machine_load(before: Option<Ticks>) -> (Machine, Option<Ticks>) {
    let now = ticks();
    let cpu = now.zip(before).and_then(|(after, start)| after.cpu_since(start));
    let level = || {
        let out = Command::new("sysctl")
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
            .ok()?;
        String::from_utf8(out.stdout).ok()?.trim().parse().ok()
    };
    let memory_level = if cfg!(target_os = "macos") { level() } else { None };
    (Machine { cpu, memory_level }, now)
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

/// Whether the machine is short of one resource, steadied like the cap: `OVER` samples in a row
/// start it, `UNDER` end it.
#[derive(Debug, Default)]
struct Shortage {
    on: bool,
    over: u32,
    under: u32,
}

impl Shortage {
    const fn step(&mut self, over: bool, under: bool) {
        self.over = if over { self.over.saturating_add(1) } else { 0 };
        self.under = if under { self.under.saturating_add(1) } else { 0 };
        if self.over >= OVER {
            self.on = true;
        } else if self.under >= UNDER {
            self.on = false;
        }
    }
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
    /// The whole machine at the last sample.
    pub(crate) machine: Machine,
    /// What the whole machine is short of (`CPU`, `memory`, `CPU and memory`): no build starts
    /// beside a running one meanwhile, whatever the cap.
    pub(crate) short_of: Option<&'static str>,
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
    #[serde(skip)]
    short_cpu: Shortage,
    #[serde(skip)]
    short_memory: Shortage,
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
            machine: Machine::default(),
            short_of: None,
            running: vec![],
            queued: vec![],
            config_error: None,
            remote: None,
            prioritised: HashSet::new(),
            over: 0,
            under: 0,
            short_cpu: Shortage::default(),
            short_memory: Shortage::default(),
        }
    }

    /// Whether another build may run beside the running ones. The first always may.
    const fn has_room(&self) -> bool {
        self.running.is_empty() || (self.running.len() < self.cap && self.short_of.is_none())
    }

    /// Whether a process starting now would wait for a slot: none is free, or others wait already.
    pub(crate) const fn would_queue(&self) -> bool {
        !self.has_room() || !self.queued.is_empty()
    }

    /// What the pressure controllers set: the cap, whether it is lowered, what the machine lacks.
    pub(crate) const fn limits(&self) -> (usize, bool, Option<&'static str>) {
        (self.cap, self.slowed, self.short_of)
    }

    /// Why a queued process goes to the remote, for its log.
    pub(crate) fn why_away(&self) -> String {
        self.short_of.map_or_else(
            || "local build slots full".to_owned(),
            |what| format!("this machine is short of {what}"),
        )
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
        self.has_room() && self.queued.first().is_some_and(|entry| entry == id)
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

    /// Takes in one sample of the whole machine, under the knobs of the last `step`. A reading that
    /// failed counts as calm.
    pub(crate) fn step_machine(&mut self, machine: Machine) {
        self.machine = machine;
        let limit = self.knobs.machine_cpu;
        self.short_cpu.step(
            machine.cpu.is_some_and(|cpu| cpu > limit),
            machine.cpu.is_none_or(|cpu| cpu < 0.8_f64 * limit),
        );
        let low = machine.memory_level.is_some_and(|level| level >= MEMORY_WARNING);
        self.short_memory.step(low, !low);
        self.short_of = match (self.short_cpu.on, self.short_memory.on) {
            (true, true) => Some("CPU and memory"),
            (true, false) => Some("CPU"),
            (false, true) => Some("memory"),
            (false, false) => None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;
    use std::time::Duration;

    const GB: u64 = 1 << 30;
    fn knobs(max: usize) -> Knobs {
        Knobs {
            max,
            cpu: 70.0,
            memory: 50.0,
            machine_cpu: 85.0,
        }
    }
    fn at_cpu(cpu: f64) -> Machine {
        Machine { cpu: Some(cpu), memory_level: Some(1) }
    }
    /// One build runs, two more wait, and four may run at once.
    fn waiting() -> Slots {
        let mut slots = Slots::new(knobs(4), 10, 32 * GB);
        slots.running = vec!["a".into()];
        slots.queued = vec!["b".into(), "c".into()];
        slots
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
    fn a_busy_machine_holds_the_next_build_but_never_the_first_nor_the_running_ones() {
        let mut slots = waiting();
        slots.step_machine(at_cpu(100.0));
        slots.step_machine(at_cpu(100.0));
        assert_eq!(slots.short_of, Some("CPU"));
        assert!(!slots.may_start("b") && slots.would_queue(), "held with 1 of 4 slots taken");
        assert_eq!((slots.cap, slots.slowed), (4, false), "the running build isn't slowed");
        slots.running.clear();
        assert!(slots.may_start("b"), "with none running, one starts however busy it is");
        slots.queued.clear();
        assert!(!slots.would_queue());
    }

    #[test]
    fn low_memory_holds_the_next_build_too() {
        let mut slots = waiting();
        let low = Machine {
            cpu: Some(10.0_f64),
            memory_level: Some(2),
        };
        slots.step_machine(low);
        slots.step_machine(low);
        assert_eq!((slots.short_of, slots.may_start("b")), (Some("memory"), false));
        let both = Machine {
            cpu: Some(100.0_f64),
            memory_level: Some(4),
        };
        slots.step_machine(both);
        slots.step_machine(both);
        assert_eq!(slots.short_of, Some("CPU and memory"));
    }

    #[test]
    fn a_held_build_starts_after_sustained_calm_in_queue_order() {
        let mut slots = waiting();
        slots.step_machine(at_cpu(100.0));
        slots.step_machine(at_cpu(100.0));
        for _ in 0_i32..5_i32 {
            slots.step_machine(at_cpu(50.0));
        }
        slots.step_machine(at_cpu(75.0));
        for _ in 0_i32..5_i32 {
            slots.step_machine(at_cpu(50.0));
        }
        assert!(!slots.may_start("b"), "75% is no calm: the 30 s start again");
        slots.step_machine(at_cpu(50.0));
        assert_eq!(slots.short_of, None);
        assert!(slots.may_start("b") && !slots.may_start("c"), "b queued first");
        slots.running.push(slots.queued.remove(0));
        assert!(slots.may_start("c"), "then c");
    }

    #[test]
    fn a_brief_spike_holds_nothing() {
        let mut slots = waiting();
        for _ in 0_i32..10_i32 {
            slots.step_machine(Machine {
                cpu: Some(100.0_f64),
                memory_level: Some(4),
            });
            assert!(slots.may_start("b"), "one sample over is noise");
            slots.step_machine(at_cpu(50.0));
        }
        assert!(slots.may_start("b"));
    }

    #[test]
    fn a_failed_reading_holds_nothing_and_ends_a_hold() {
        let mut slots = waiting();
        for _ in 0_i32..10_i32 {
            slots.step_machine(Machine::default());
        }
        assert!(slots.may_start("b"));
        slots.step_machine(at_cpu(100.0));
        slots.step_machine(at_cpu(100.0));
        assert!(!slots.may_start("b"));
        for _ in 0_i32..6_i32 {
            slots.step_machine(Machine::default());
        }
        assert!(slots.may_start("b"), "a signal that went away can't hold it for good");
        let memory_only = Machine { cpu: None, memory_level: Some(2) };
        slots.step_machine(memory_only);
        slots.step_machine(memory_only);
        assert_eq!(slots.short_of, Some("memory"), "the other signal still counts");
    }

    #[test]
    fn cpu_use_is_the_busy_share_of_the_ticks_between_two_readings() {
        let start = Ticks { busy: u32::MAX - 9, idle: 100 };
        let end = Ticks { busy: 65, idle: 125 };
        assert_eq!(end.cpu_since(start), Some(75.0_f64), "75 busy ticks across the wrap, 25 idle");
        assert_eq!(end.cpu_since(end), None, "no time passed");
        let (first, before) = machine_load(None);
        assert_eq!(first.cpu, None, "one reading alone says nothing");
        // As far apart as the daemon's: macOS (27.0) repeats a reading for about a second.
        thread::sleep(Duration::from_millis(EVERY_MS));
        let cpu = machine_load(before).0.cpu;
        assert!(cpu.is_some_and(|share| (0.0_f64..=100.0_f64).contains(&share)), "{cpu:?}");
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
    fn unit_tests_read_no_config_of_the_persons() {
        let path = config_path();
        assert_eq!(path, PathBuf::new(), "no HOME or environment leads to a file");
        assert_eq!(desktop(&path), Some(false), "it reads as no config, not a broken one");
    }

    #[test]
    fn the_desktop_port_is_off_unless_the_config_turns_it_on() {
        let dir = env::temp_dir().join(format!("collie-desktop-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        assert_eq!(desktop(&path), Some(false), "no config");
        for (text, on) in [
            ("[builds]\nmax = 1\n", Some(false)),
            ("[desktop]\nenabled = false\n", Some(false)),
            ("[desktop]\nenabled = true\n", Some(true)),
            ("[desktop]\nenable = true\n", None),
            ("[desktop", None),
        ] {
            fs::write(&path, text).unwrap();
            assert_eq!(desktop(&path), on, "{text}");
        }
        fs::remove_dir_all(dir).unwrap();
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
        assert_eq!(super::knobs(&path, 10).0, knobs(2), "no file: defaults from the cores");
        fs::write(&path, "[builds]\nmax = 3\ncpu = 50\n").unwrap();
        assert_eq!(super::knobs(&path, 10), (Knobs { cpu: 50.0, ..knobs(3) }, None));
        fs::write(&path, "[builds]\nmachine_cpu = 95\n").unwrap();
        assert_eq!(super::knobs(&path, 10), (Knobs { machine_cpu: 95.0, ..knobs(2) }, None));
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
