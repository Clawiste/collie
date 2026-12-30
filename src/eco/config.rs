use crate::daemon::coded;
use anyhow::Result;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::panic;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::SystemTime;

const WALK_THREADS: usize = 4;

/// `collie.toml`: the project's `offload` switch, `[targets.<name>]` overrides, `[tasks.<name>]`
/// declared tasks, `[prepare]` and `[profiles.<name>]`.
#[derive(Deserialize, Default)]
pub(super) struct Config {
    offload: Option<bool>,
    #[serde(default)]
    pub(super) targets: HashMap<String, Overrides>,
    #[serde(default)]
    pub(super) tasks: BTreeMap<String, TaskDef>,
    prepare: Option<Prepare>,
    #[serde(default)]
    pub(super) profiles: BTreeMap<String, Profile>,
}

/// `[profiles.<name>]`: settings a run applies, each through what its ecosystem understands (on
/// iOS: launch args, `simctl` calls, the Xcode build configuration).
#[derive(Deserialize, Default, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    pub language: Option<String>,
    /// A locale id (`de_DE`).
    #[serde(default, deserialize_with = "region")]
    pub region: Option<String>,
    /// `"<lat>,<lon>"`, whether the file named a city or coordinates.
    #[serde(default, deserialize_with = "location")]
    pub location: Option<String>,
    pub appearance: Option<Appearance>,
    pub configuration: Option<String>,
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Appearance {
    Dark,
    Light,
}

impl Appearance {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

impl Profile {
    /// Its set keys with their values, in the file's documented order.
    pub(crate) fn settings(&self) -> Vec<(&'static str, &str)> {
        [
            ("language", self.language.as_deref()),
            ("region", self.region.as_deref()),
            ("location", self.location.as_deref()),
            ("appearance", self.appearance.map(Appearance::as_str)),
            ("configuration", self.configuration.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key, value?)))
        .collect()
    }
}

/// The cities a profile's `location` may name, case-insensitively, with their coordinates.
const CITIES: [(&str, &str); 6] = [
    ("Berlin", "52.5200,13.4050"),
    ("London", "51.5074,-0.1278"),
    ("New York", "40.7128,-74.0060"),
    ("Prague", "50.0755,14.4378"),
    ("San Francisco", "37.7749,-122.4194"),
    ("Tokyo", "35.6762,139.6503"),
];

/// `location` as `"<lat>,<lon>"`: a city of `CITIES`, or coordinates in range.
fn location<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    let city = CITIES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(text.trim()))
        .map(|(_, coords)| (*coords).to_owned());
    let coords = || {
        let (lat, lon) = text.split_once(',')?;
        let (lat_deg, lon_deg) = (lat.trim().parse::<f64>().ok()?, lon.trim().parse::<f64>().ok()?);
        ((-90.0_f64..=90.0_f64).contains(&lat_deg) && (-180.0_f64..=180.0_f64).contains(&lon_deg))
            .then(|| format!("{},{}", lat.trim(), lon.trim()))
    };
    city.or_else(coords).map(Some).ok_or_else(|| {
        let cities: Vec<&str> = CITIES.iter().map(|(name, _)| *name).collect();
        D::Error::custom(format!(
            "location \"{text}\" is neither \"<lat>,<lon>\" (latitude -90 to 90, longitude -180 \
            to 180) nor one of the cities {}",
            cities.join(", ")
        ))
    })
}

/// `region` when it is a locale id: a language (2-3 lowercase letters), an optional script
/// (`Hans`), and a region (2 uppercase letters or 3 digits), joined by `_`.
fn region<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    let lower = |part: &str| {
        (2_usize..=3_usize).contains(&part.len())
            && part.bytes().all(|byte| byte.is_ascii_lowercase())
    };
    let country = |part: &str| {
        part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_uppercase())
            || part.len() == 3 && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let script =
        |part: &str| part.len() == 4 && part.bytes().all(|byte| byte.is_ascii_alphabetic());
    let parts: Vec<&str> = text.split('_').collect();
    let ok = match parts.as_slice() {
        [lang, cc] => lower(lang) && country(cc),
        [lang, scr, cc] => lower(lang) && script(scr) && country(cc),
        _ => false,
    };
    if ok {
        return Ok(Some(text));
    }
    Err(D::Error::custom(format!(
        "region \"{text}\" is no locale id like \"de_DE\" (a language, an underscore, a region)"
    )))
}

/// The `[profiles.*]` of `dir`'s `collie.toml` (the one its `[targets.*]` come from), by name.
pub(crate) fn profiles_of(dir: &Path) -> Result<BTreeMap<String, Profile>> {
    Ok(config(dir)?.profiles)
}

/// `[prepare]`: a command that brings generated project files up to date (`tuist generate`,
/// `xcodegen`, `pod install`). The daemon runs it before a target builds, in the dir of the
/// `collie.toml` that declares it, when a `watch` path changed since it last succeeded (always when
/// `watch` is empty).
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prepare {
    pub cmd: String,
    /// Paths relative to that dir; a directory counts everything under it, so adding or removing a
    /// file in it counts. `*` matches any run of characters within one path segment, but no leading
    /// dot. A `**` segment matches zero or more directories, skipping dot directories and symlinks;
    /// at the end it adds nothing: `Projects/**` is `Projects`.
    #[serde(default)]
    pub watch: Vec<String>,
}

/// The `[prepare]` of the nearest `collie.toml` at or above `dir`, with that file's dir.
pub(crate) fn prepare_of(dir: &Path) -> Result<Option<(PathBuf, Prepare)>> {
    let Some(root) = dir.ancestors().find(|ancestor| ancestor.join("collie.toml").is_file()) else {
        return Ok(None);
    };
    Ok(config(root)?.prepare.map(|prepare| (root.to_path_buf(), prepare)))
}

/// The project's `offload` switch for `dir`: from the nearest `collie.toml` at or above it that
/// sets one. Code `bad_config` when a file on the way there can't be parsed.
pub(crate) fn offload_of(dir: &Path) -> Result<Option<bool>> {
    for ancestor in dir.ancestors() {
        if let Some(offload) = config(ancestor)?.offload {
            return Ok(Some(offload));
        }
    }
    Ok(None)
}

/// The newest modification time among `paths` (relative to `root`), recursing into directories;
/// None when none exist.
pub(crate) fn newest_change(root: &Path, paths: &[PathBuf]) -> Option<SystemTime> {
    fn walk(path: &Path, newest: &mut Option<SystemTime>) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if let Ok(time) = meta.modified() {
            *newest = (*newest).max(Some(time));
        }
        if meta.is_dir() {
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                walk(&entry.path(), newest);
            }
        }
    }
    let mut newest = None;
    for path in paths {
        walk(&root.join(path), &mut newest);
    }
    newest
}

/// The existing paths `entry` of `watch` names, each once, relative to `root` unless `entry` is
/// absolute.
pub(crate) fn watch_matches(root: &Path, entry: &str) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    if entry.contains('*') {
        let names = |base: &PathBuf| fs::read_dir(root.join(base)).into_iter().flatten();
        let segments = Path::new(entry).components().filter(|part| *part != Component::CurDir);
        let mut parts = segments.peekable();
        let mut after_star = false;
        while let Some(part) = parts.next() {
            let text = part.as_os_str().to_string_lossy();
            let pattern = &*text;
            found = if pattern == "**" {
                if parts.peek().is_none_or(|next| next.as_os_str() == "**") {
                    continue;
                }
                let children = |base: &PathBuf| {
                    let real_dir =
                        || fs::symlink_metadata(root.join(base)).map(|meta| meta.is_dir());
                    let entries =
                        (!after_star || real_dir().unwrap_or(false)).then(|| names(base).flatten());
                    let dirs = entries.into_iter().flatten().filter(|child| {
                        child.file_type().is_ok_and(|kind| kind.is_dir())
                            && !child.file_name().to_string_lossy().starts_with('.')
                    });
                    dirs.map(|child| base.join(child.file_name())).collect::<Vec<_>>()
                };
                let mut dirs = HashSet::new();
                while !found.is_empty() {
                    found.retain(|base| dirs.insert(base.clone()));
                    let share = found.len().div_ceil(WALK_THREADS).max(1);
                    found = thread::scope(|scope| {
                        let mut walks = vec![];
                        for bases in found.chunks(share) {
                            walks.push(scope.spawn(move || {
                                bases.iter().flat_map(children).collect::<Vec<_>>()
                            }));
                        }
                        walks
                            .into_iter()
                            .flat_map(|walk| {
                                walk.join().unwrap_or_else(|cause| panic::resume_unwind(cause))
                            })
                            .collect()
                    });
                }
                dirs.into_iter().collect()
            } else if pattern.contains('*') {
                found
                    .iter()
                    .flat_map(|base| {
                        names(base).flatten().map(|child| base.join(child.file_name()))
                    })
                    .filter(|path| {
                        path.file_name()
                            .is_some_and(|name| segment_matches(pattern, &name.to_string_lossy()))
                    })
                    .collect()
            } else {
                found.iter().map(|base| base.join(part)).collect()
            };
            after_star = pattern.contains('*');
        }
    } else {
        found = vec![entry.into()];
    }
    found.retain(|path| fs::symlink_metadata(root.join(path)).is_ok());
    found
}

fn segment_matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let head = parts.next().unwrap_or_default();
    let tail = parts.next_back().unwrap_or_default();
    (pattern.starts_with('.') || !name.starts_with('.'))
        && name
            .strip_prefix(head)
            .and_then(|rest| rest.strip_suffix(tail))
            .and_then(|middle| parts.try_fold(middle, |left, part| Some(left.split_once(part)?.1)))
            .is_some()
}

pub(crate) fn watch_warnings(root: &Path, prepare: &Prepare) -> Vec<String> {
    let unmatched = prepare.watch.iter().filter(|entry| watch_matches(root, entry).is_empty());
    unmatched.map(|entry| watch_warning(root, entry)).collect()
}

pub(crate) fn watch_warning(root: &Path, entry: &str) -> String {
    let file = root.join("collie.toml");
    format!("[prepare] in {}: watch entry \"{entry}\" matches nothing", file.display())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Overrides {
    pub(super) port: Option<u16>,
    pub(super) needs_port: Option<bool>,
    pub(super) offload: Option<bool>,
    /// The `[profiles.*]` a run uses when it names none.
    pub(super) profile: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct TaskDef {
    pub(super) cmd: String,
    pub(super) offload: Option<bool>,
}

/// `dir`'s `collie.toml`; empty when there is none. Code `bad_config` when it can't be read or
/// parsed.
pub(super) fn config(dir: &Path) -> Result<Config> {
    let path = dir.join("collie.toml");
    let bad = |err: &dyn fmt::Display| coded("bad_config", format!("{}: {err}", path.display()));
    match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|err| bad(&err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(err) => Err(bad(&err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Coded;
    use crate::eco::testkit::*;
    use crate::eco::{Cargo, Ecosystem as _, Resource, detect_all, diagnostic};
    use std::os::unix::fs::symlink;

    #[test]
    fn a_broken_collie_toml_fails_detection_with_bad_config() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/bad-config");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), r#"{"scripts": {"dev": "node x.js"}}"#).unwrap();
        let err = |toml: &str| {
            fs::write(dir.join("collie.toml"), toml).unwrap();
            let err = detect_all(&dir).unwrap_err();
            (err.downcast_ref::<Coded>().unwrap().0.clone(), err.to_string())
        };
        let (code, msg) = err("[tasks.lint]\ncmd = 'unterminated\n");
        assert_eq!(code, "bad_config", "even though node still has targets");
        assert!(msg.starts_with(&format!("{}: ", dir.join("collie.toml").display())), "{msg}");
        let (mistyped_code, mistyped_msg) = err("[targets.dev]\nport = \"3000\"\n");
        assert_eq!(mistyped_code, "bad_config", "a mistyped override isn't skipped");
        assert!(mistyped_msg.contains("port"), "{mistyped_msg}");
        fs::write(dir.join("collie.toml"), "[targets.dev]\nport = 3000\n").unwrap();
        let dev = detect_all(&dir)
            .unwrap()
            .into_iter()
            .find(|target| target.name == "dev")
            .unwrap();
        assert_eq!(dev.port, Some(3000));
        fs::write(
            dir.join("collie.toml"),
            "[targets.dev]\noffload = false\n[tasks.check]\ncmd = \"true\"\noffload = true\n",
        )
        .unwrap();
        let ts = detect_all(&dir).unwrap();
        let by = |n: &str| ts.iter().find(|target| target.name == n).unwrap().offload;
        assert_eq!(
            (by("dev"), by("check")),
            (Some(false), Some(true)),
            "offload from [targets.*] and [tasks.*]"
        );
        let (clash_code, clash_msg) = err("[tasks.dev]\ncmd = \"true\"\n");
        assert_eq!(clash_code, "bad_config");
        assert!(
            clash_msg.ends_with("collie.toml: task \"dev\" clashes with node target \"dev\""),
            "{clash_msg}"
        );
    }

    #[test]
    fn the_nearest_collie_toml_that_sets_the_offload_switch_decides() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/offload-switch");
        drop(fs::remove_dir_all(&root));
        let nested = root.join("app/src");
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join("collie.toml"), "offload = false\n").unwrap();
        assert_eq!(offload_of(&nested).unwrap(), Some(false), "from a file above");
        fs::write(root.join("app/collie.toml"), "[tasks.gen]\ncmd = \"x\"\noffload = true\n")
            .unwrap();
        assert_eq!(
            offload_of(&nested).unwrap(),
            Some(false),
            "a nested file without the key inherits; a task's own offload isn't the switch"
        );
        fs::write(root.join("app/collie.toml"), "offload = true\n").unwrap();
        assert_eq!(offload_of(&nested).unwrap(), Some(true), "a nested one undoes the parent's");
        fs::write(root.join("app/collie.toml"), "offload = \"no\"\n").unwrap();
        let err = offload_of(&nested).unwrap_err();
        assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "bad_config", "{err}");
    }

    #[test]
    fn profiles_parse_and_a_bad_one_fails_detection_with_bad_config() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/bad-profile");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), r#"{"scripts": {"dev": "node x.js"}}"#).unwrap();
        let err = |toml: &str| {
            fs::write(dir.join("collie.toml"), toml).unwrap();
            let err = detect_all(&dir).unwrap_err();
            assert_eq!(err.downcast_ref::<Coded>().unwrap().0, "bad_config", "{err}");
            err.to_string()
        };
        fs::write(
            dir.join("collie.toml"),
            "[targets.dev]\nprofile = \"german\"\n[profiles.german]\nlanguage = \"de\"\n\
            region = \"de_DE\"\nlocation = \"new york\"\nappearance = \"dark\"\n\
            configuration = \"Release\"\n[profiles.here]\nlocation = \" 50.08 , 14.43 \"\n\
            region = \"zh_Hans_CN\"\n",
        )
        .unwrap();
        let dev = detect_all(&dir).unwrap().into_iter().find(|target| target.name == "dev");
        assert_eq!(dev.unwrap().profile.as_deref(), Some("german"), "from [targets.dev]");
        let profiles = profiles_of(&dir).unwrap();
        assert_eq!(
            profiles["german"].settings(),
            [
                ("language", "de"),
                ("region", "de_DE"),
                ("location", "40.7128,-74.0060"),
                ("appearance", "dark"),
                ("configuration", "Release")
            ],
            "a city, any case, as coordinates"
        );
        assert_eq!(
            (profiles["here"].location.as_deref(), profiles["here"].region.as_deref()),
            (Some("50.08,14.43"), Some("zh_Hans_CN"))
        );
        let typo = err("[profiles.german]\nlang = \"de\"\n");
        assert!(typo.contains("lang"), "{typo}");
        let dashed = err("[profiles.german]\nregion = \"de-DE\"\n");
        assert!(dashed.contains("\"de-DE\" is no locale id like \"de_DE\""), "{dashed}");
        let dim = err("[profiles.shots]\nappearance = \"dim\"\n");
        assert!(dim.contains("dim"), "{dim}");
        let city = err("[profiles.paris]\nlocation = \"Paris\"\n");
        assert!(
            city.contains("Berlin, London, New York, Prague, San Francisco, Tokyo"),
            "{city}"
        );
        let far = err("[profiles.far]\nlocation = \"91,0\"\n");
        assert!(far.contains("\"91,0\""), "{far}");
        let missing = err("[targets.dev]\nprofile = \"nope\"\n");
        assert!(
            missing.ends_with(
                "collie.toml: target \"dev\" uses profile \"nope\", which no [profiles.*] there \
                defines"
            ),
            "{missing}"
        );
        let unknown = err("[targets.dev]\nports = 3000\n");
        assert!(unknown.contains("ports"), "an override's typo isn't skipped: {unknown}");
    }

    #[test]
    fn a_star_in_watch_matches_within_one_segment_and_skips_dotfiles() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/watch-matches");
        drop(fs::remove_dir_all(&dir));
        for file in [
            "Projects/Cart/Project.swift",
            "Projects/Cart/Resources/a.png",
            "Projects/Shop/Project.swift",
            "Projects/Shop/Deep/Resources/b.png",
            "Projects/.build/Project.swift",
            "Projects/README.md",
            "Tuist/Package.swift",
            "Tuist/Package.resolved",
            "Tuist/Config.swift",
            "Tuist/.hidden",
        ] {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let is = |entry: &str, want: &[&str]| {
            let mut found = watch_matches(&dir, entry);
            found.sort();
            assert_eq!(found, want.iter().map(PathBuf::from).collect::<Vec<_>>(), "{entry}");
        };
        let manifests = ["Projects/Cart/Project.swift", "Projects/Shop/Project.swift"];
        is("Projects/*/Project.swift", &manifests);
        is("./Projects/*/Project.swift/", &manifests);
        is("Projects/*/Resources", &["Projects/Cart/Resources"]);
        is("Tuist/Package.*", &["Tuist/Package.resolved", "Tuist/Package.swift"]);
        is(
            "Tuist/*",
            &[
                "Tuist/Config.swift",
                "Tuist/Package.resolved",
                "Tuist/Package.swift",
            ],
        );
        is("Tuist/.*", &["Tuist/.hidden"]);
        is("Projects/.b*/Project.swift", &["Projects/.build/Project.swift"]);
        is("*", &["Projects", "Tuist"]);
        is("Tuist/../P*", &["Tuist/../Projects"]);
        is("*.swift", &[]);
        is("Missing/*", &[]);
        is("Tuist/./Config.swift", &["Tuist/./Config.swift"]);
        is("Tuist/Nope.swift", &[]);
        let absolute = dir.join("Tuist/Conf*").to_string_lossy().into_owned();
        assert_eq!(watch_matches(&dir, &absolute), [dir.join("Tuist/Config.swift")]);
    }

    #[test]
    fn two_stars_in_watch_match_any_number_of_directories_each_match_once() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/watch-deep-matches");
        drop(fs::remove_dir_all(&dir));
        for file in [
            "Project.swift",
            "Projects/Project.swift",
            "Projects/Cart/Project.swift",
            "Projects/Features/Cart/Project.swift",
            "Projects/Features/Cart/Cart.swift",
            "Projects/.build/Dep/Project.swift",
            ".config/tool/Project.swift",
        ] {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        symlink(&dir, dir.join("Projects/Features/loop")).unwrap();
        let is = |entry: &str, want: &[&str]| {
            let mut found = watch_matches(&dir, entry);
            found.sort();
            assert_eq!(found, want.iter().map(PathBuf::from).collect::<Vec<_>>(), "{entry}");
        };
        let under_projects = [
            "Projects/Cart/Project.swift",
            "Projects/Features/Cart/Project.swift",
            "Projects/Project.swift",
        ];
        let everywhere = [&["Project.swift"], &under_projects[..]].concat();
        is("Projects/**/Project.swift", &under_projects);
        is("**/Project.swift", &everywhere);
        is("**/./**/Project.swift", &everywhere);
        is("**/Projects/**/Project.swift", &under_projects);
        is("**/Feat*/**/C*.swift", &["Projects/Features/Cart/Cart.swift"]);
        is("Projects/**/Cart", &["Projects/Cart", "Projects/Features/Cart"]);
        is("Projects/**/*/**/Cart.swift", &["Projects/Features/Cart/Cart.swift"]);
        is(
            "Projects/Features/loop/**/Cart.swift",
            &["Projects/Features/loop/Projects/Features/Cart/Cart.swift"],
        );
        is(".config/**/Project.swift", &[".config/tool/Project.swift"]);
        is("Projects/.build/**/Project.swift", &["Projects/.build/Dep/Project.swift"]);
        is("Projects/**", &["Projects"]);
        is(
            "Projects/*/**/**",
            &[
                "Projects/Cart",
                "Projects/Features",
                "Projects/Project.swift",
            ],
        );
        is("**", &[""]);
        is("Projects/C**t/Project.swift", &["Projects/Cart/Project.swift"]);
        is("Missing/**", &[]);
        is("Missing/**/Project.swift", &[]);
    }

    #[test]
    fn two_stars_in_watch_find_every_match_among_many_directories() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/watch-wide-matches");
        drop(fs::remove_dir_all(&dir));
        let mut want = vec![];
        for module in 0_i32..11_i32 {
            for path in [format!("m{module}"), format!("m{module}/deep/er")] {
                fs::create_dir_all(dir.join(&path)).unwrap();
                fs::write(dir.join(&path).join("Project.swift"), "").unwrap();
                want.push(PathBuf::from(path).join("Project.swift"));
            }
        }
        want.sort();
        for entry in ["**/Project.swift", "*/**/Project.swift"] {
            let mut found = watch_matches(&dir, entry);
            found.sort();
            assert_eq!(found, want, "{entry}");
        }
    }

    #[test]
    fn a_segment_pattern_matches_its_parts_in_order_without_overlap() {
        assert!(segment_matches("a*b*c", "a-b-c"));
        assert!(segment_matches("a*b*c", "abc"), "`*` matches nothing too");
        assert!(!segment_matches("a*b*c", "acb-c-"));
        assert!(!segment_matches("ab*bc", "abc"), "the head and tail share no character");
        assert!(!segment_matches("*a*a", "xa"));
    }

    #[test]
    fn each_watch_entry_that_names_nothing_gives_a_warning() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/watch-warnings");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(dir.join("src")).unwrap();
        let watch = ["src", "s*", "Gone.swift", "Projects/*/Project.swift"];
        let prepare = Prepare {
            cmd: "true".into(),
            watch: watch.map(String::from).into(),
        };
        let warnings = watch_warnings(&dir, &prepare);
        let text = |entry: &str| {
            let file = dir.join("collie.toml");
            format!("[prepare] in {}: watch entry \"{entry}\" matches nothing", file.display())
        };
        assert_eq!(warnings, [text("Gone.swift"), text("Projects/*/Project.swift")]);
        for warning in warnings {
            let logged = format!("collie: {warning}");
            assert_eq!(diagnostic(&logged), None, "no build problem of the project's");
        }
    }

    #[test]
    fn collie_toml_overrides_port() {
        let target = detect_all(&fixture("cargo-ws"))
            .unwrap()
            .into_iter()
            .find(|target| target.name == "alpha")
            .unwrap();
        assert_eq!(Cargo.needs(&target), [Resource::Port { preferred: Some(3999) }]);
    }
}
