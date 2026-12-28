use super::{At as _, Shared, coded, detect, git, repo_of};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::PoisonError;
use tokio::task;

/// `pins.json`: repo, then the target's folder in its worktree, then the pinned target names.
pub(super) type Pins = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

/// Held across `pin.set`'s read and write back, so concurrent sets don't lose each other's change.
static PINS: Mutex<()> = Mutex::new(());

pub(super) fn read(path: &Path) -> Result<Pins> {
    match fs::read(path).and_then(|bytes| serde_json::from_slice(&bytes).map_err(Into::into)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Pins::new()),
        parsed => parsed.with_context(|| format!("cannot read {}", path.display())),
    }
}

/// The repo and the folder in its worktree (empty at its root, and outside git) that a target in
/// `dir` is pinned under.
pub(super) fn place(dir: &Path) -> (String, String) {
    let folder = git(dir, &["rev-parse", "--show-prefix"]).unwrap_or_default();
    (repo_of(dir), folder.trim_end_matches('/').to_owned())
}

/// `pin.set`: pins or unpins `target`, for every worktree of its repo.
pub(super) async fn set_pin(
    daemon: &Shared,
    cwd: &Path,
    target_name: Option<&str>,
    params: &Value,
) -> Result<Value> {
    let name = target_name.context("missing target")?;
    let Some(pinned) = params.at("pinned").as_bool() else {
        bail!(coded("bad_request", "pinned takes true or false"));
    };
    let found = detect(cwd).await?.into_iter().find(|candidate| candidate.name == name);
    let target = found
        .ok_or_else(|| coded("not_found", format!("no target {name} in {}", cwd.display())))?;
    let path = daemon.dir.join("pins.json");
    let set = task::spawn_blocking(move || {
        let (repo, folder) = place(&target.dir);
        let _pins = PINS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all = read(&path)?;
        let folders = all.entry(repo.clone()).or_default();
        let names = folders.entry(folder.clone()).or_default();
        if pinned {
            _ = names.insert(target.name.clone());
        } else {
            _ = names.remove(&target.name);
        }
        if names.is_empty() {
            drop(folders.remove(&folder));
        }
        if folders.is_empty() {
            drop(all.remove(&repo));
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&all)?)?;
        fs::rename(&tmp, &path)?;
        Ok::<_, anyhow::Error>(json!({"target": target.name, "pinned": pinned}))
    });
    set.await?
}
