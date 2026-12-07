use crate::daemon::coded;
use anyhow::Result;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// `collie.toml`: `[targets.<name>]` overrides, `[tasks.<name>]` declared tasks, `[prepare]` and
/// `[profiles.<name>]`.
#[derive(Deserialize, Default)]
pub(super) struct Config {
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
    /// file in it counts.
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

/// The newest modification time among `watch` (relative to `root`), recursing into directories;
/// None when none exist.
pub(crate) fn newest_change(root: &Path, watch: &[String]) -> Option<SystemTime> {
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
    for w in watch {
        walk(&root.join(w), &mut newest);
    }
    newest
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
    use crate::eco::{Cargo, Ecosystem as _, Resource, detect_all};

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
    fn collie_toml_overrides_port() {
        let target = detect_all(&fixture("cargo-ws"))
            .unwrap()
            .into_iter()
            .find(|target| target.name == "alpha")
            .unwrap();
        assert_eq!(Cargo.needs(&target), [Resource::Port { preferred: Some(3999) }]);
    }
}
