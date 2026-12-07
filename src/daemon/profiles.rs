use super::coded;
use super::sims::on_stored_physical;
use crate::eco::{self, Profile, Target};
use anyhow::{Result, bail};
use serde_json::Value;

/// The profile a run of `target` with `run`'s `params` uses (`choice`: its stored simulator
/// choice), `params["profile"]` else the target's own, as its name, what of it the run applies and
/// the log record saying so; None for neither. Code `not_found` when its `collie.toml` defines no
/// profile of that name, `bad_request` when it sets a key the run can't apply. A build-only run
/// applies only `configuration`, and its log record names the keys it skips.
pub(super) fn run_profile(
    target: &Target,
    params: &Value,
    choice: &Value,
    build_only: bool,
) -> Result<Option<(String, Profile, String)>> {
    let Some(name) =
        params["profile"].as_str().map(String::from).or_else(|| target.profile.clone())
    else {
        return Ok(None);
    };
    let mut all = eco::profiles_of(&target.dir)?;
    let Some(profile) = all.remove(&name) else {
        let names: Vec<&str> = all.keys().map(String::as_str).collect();
        let there = if names.is_empty() {
            "it defines none".to_owned()
        } else {
            format!("there are: {}", names.join(", "))
        };
        let path = target.dir.join("collie.toml");
        bail!(coded(
            "not_found",
            format!("no profile \"{name}\" in {}; {there}", path.display())
        ));
    };
    let physical =
        !build_only && (params["physical"].is_string() || on_stored_physical(params, choice));
    let allowed = eco::get(&target.ecosystem)?.profile_keys(target, physical);
    let keys: Vec<&str> = profile.settings().into_iter().map(|(key, _)| key).collect();
    let refused: Vec<&str> = keys.iter().copied().filter(|key| !allowed.contains(key)).collect();
    if !refused.is_empty() {
        let msg = match (allowed.is_empty(), physical) {
            (true, _) => format!(
                "{}: {} targets apply no profile keys; profile \"{name}\" sets {}",
                target.name,
                target.ecosystem,
                refused.join(", ")
            ),
            (false, true) => format!(
                "{}: profile \"{name}\" sets {}, which a physical device can't apply (it applies \
                {})",
                target.name,
                refused.join(", "),
                allowed.join(", ")
            ),
            (false, false) => format!(
                "{}: profile \"{name}\" sets {}, which {} {} targets can't apply (they apply {})",
                target.name,
                refused.join(", "),
                target.ecosystem,
                target.kind,
                allowed.join(", ")
            ),
        };
        bail!(coded("bad_request", msg));
    }
    let (applied, skipped): (Profile, Vec<&str>) = if build_only {
        let only = Profile {
            configuration: profile.configuration.clone(),
            ..Profile::default()
        };
        (only, keys.into_iter().filter(|key| *key != "configuration").collect())
    } else {
        (profile.clone(), vec![])
    };
    let set: Vec<String> =
        applied.settings().iter().map(|(key, value)| format!("{key} {value}")).collect();
    let sets = if set.is_empty() {
        "sets nothing".to_owned()
    } else {
        set.join(", ")
    };
    let skips = if skipped.is_empty() {
        String::new()
    } else {
        format!("; a build applies only configuration, so it skips {}", skipped.join(", "))
    };
    let line = format!("collie: profile {name}: {sets}{skips}");
    Ok(Some((name, applied, line)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Coded;
    use serde_json::json;
    use std::fs;
    use std::path::Path;

    #[test]
    fn a_profile_is_refused_where_a_run_cant_apply_its_keys() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/run-profile");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("collie.toml"),
            "[profiles.german]\nlanguage = \"de\"\nregion = \"de_DE\"\nlocation = \"Berlin\"\n\
            configuration = \"Release\"\n[profiles.plain]\n",
        )
        .unwrap();
        let target = |ecosystem: &str, kind: &str| Target {
            name: "t".into(),
            ecosystem: ecosystem.into(),
            dir: dir.clone(),
            kind: kind.into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        let err = |spec: &Target, params: Value, choice: Value| {
            let failed = run_profile(spec, &params, &choice, false).unwrap_err();
            (failed.downcast_ref::<Coded>().unwrap().0.clone(), failed.to_string())
        };
        let german = json!({"profile": "german"});
        let (code, msg) = err(&target("node", "script"), german.clone(), Value::Null);
        assert_eq!(code, "bad_request");
        assert_eq!(
            msg,
            "t: node targets apply no profile keys; profile \"german\" sets language, region, \
            location, configuration"
        );
        let (phone_code, phone_msg) =
            err(&target("xcode", "app"), german.clone(), json!({"physical": "P"}));
        assert_eq!(phone_code, "bad_request");
        assert_eq!(
            phone_msg,
            "t: profile \"german\" sets location, which a physical device can't apply (it applies \
            language, region, configuration)"
        );
        let (build_code, build_msg) = err(&target("xcode", "build"), german.clone(), Value::Null);
        assert_eq!(build_code, "bad_request");
        assert!(build_msg.contains("which xcode build targets can't apply"), "{build_msg}");
        let traded = json!({"profile": "german", "device": "iPhone 17"});
        let (name, applied, line) =
            run_profile(&target("xcode", "app"), &traded, &json!({"physical": "P"}), false)
                .unwrap()
                .unwrap();
        assert_eq!(
            (name.as_str(), applied.location.as_deref()),
            ("german", Some("52.5200,13.4050")),
            "a simulator this once"
        );
        assert_eq!(
            line,
            "collie: profile german: language de, region de_DE, location 52.5200,13.4050, \
            configuration Release"
        );
        let (_, built, build_line) =
            run_profile(&target("xcode", "app"), &german, &json!({"physical": "P"}), true)
                .unwrap()
                .unwrap();
        assert_eq!(
            (built.language, built.configuration.as_deref()),
            (None, Some("Release")),
            "a build applies only configuration"
        );
        assert_eq!(
            build_line,
            "collie: profile german: configuration Release; a build applies only configuration, \
            so it skips language, region, location"
        );
        let (missing, missing_msg) =
            err(&target("node", "script"), json!({"profile": "nope"}), Value::Null);
        assert_eq!(missing, "not_found");
        assert!(missing_msg.ends_with("; there are: german, plain"), "{missing_msg}");
        let defaulted = Target {
            profile: Some("plain".into()),
            ..target("node", "script")
        };
        let (_, _, plain_line) =
            run_profile(&defaulted, &json!({}), &Value::Null, false).unwrap().unwrap();
        assert_eq!(plain_line, "collie: profile plain: sets nothing", "the target's own");
        assert!(
            run_profile(&target("node", "script"), &json!({}), &Value::Null, false)
                .unwrap()
                .is_none()
        );
    }
}
