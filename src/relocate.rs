//! Changing where a backed-up repo comes from (it moved to a new link, host or
//! owner) without starting its backup over.
//!
//! The backup folder is renamed to match the new link and the config entry is
//! updated, so the next backup starts from everything already on disk: only
//! new commits are fetched, and pull requests and release files that didn't
//! change are copied from the existing backup.
//!
//! Until that next backup succeeds, the manifest carries a `source_changed`
//! note. With `check_history` set, the next backup refuses to replace the old
//! one if the new link's history doesn't contain the old backup's branches
//! (so pointing it at the wrong repo can't wipe a good backup).

use crate::repo_ref::RepoRef;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct SourceChange {
    pub old: RepoRef,
    pub new: RepoRef,
    /// The backup folder now in use (renamed if the link's folder name changed).
    pub folder: PathBuf,
    /// The folder had to be renamed.
    pub renamed: bool,
    /// There was a backup on disk to carry over.
    pub had_backup: bool,
    /// The repo was in the config's list (and its entry was updated).
    pub in_config: bool,
}

/// Points the repo `old` at `new_url`: updates the config entry (if listed),
/// renames its backup folder, notes the change in the backup's manifest and
/// forgets the old link's monitor status.
pub fn change_source(
    config_path: &Path,
    backup_root: &Path,
    old: &RepoRef,
    new_url: &str,
    check_history: bool,
) -> Result<SourceChange> {
    let new = RepoRef::parse(new_url)?;
    let old_dir = backup_root.join(old.dir_name());
    let new_dir = backup_root.join(new.dir_name());
    let renamed = old_dir != new_dir;
    let had_backup = old_dir.join("manifest.json").exists();

    if renamed && new_dir.exists() && !same_folder_ignoring_case(&old_dir, &new_dir) {
        bail!(
            "there is already a backup folder for {new} at {}. Remove that repo (with its files) \
             first, or move that folder away",
            new_dir.display()
        );
    }

    // Check the config first, so nothing is moved if it would refuse.
    let cfg_has_new = old.key() != new.key()
        && crate::config::load(Some(config_path))
            .map(|(c, _)| {
                c.repos
                    .iter()
                    .any(|r| RepoRef::parse(&r.url).is_ok_and(|r| r.key() == new.key()))
            })
            .unwrap_or(false);
    if cfg_has_new {
        bail!("{new} is already in the list");
    }

    if renamed && old_dir.exists() {
        rename_folder(&old_dir, &new_dir).with_context(|| {
            format!(
                "could not rename {} to {} (is it open in another program?)",
                old_dir.display(),
                new_dir.display()
            )
        })?;
    }
    let folder = new_dir.clone();

    let in_config = match crate::config::set_repo_url(config_path, old, &new) {
        Ok(v) => v,
        Err(e) => {
            if renamed && new_dir.exists() {
                let _ = rename_folder(&new_dir, &old_dir);
            }
            return Err(e);
        }
    };

    if had_backup {
        note_change(&folder, old, &new, check_history)?;
    }
    if old.key() != new.key() {
        let _ = crate::monitor::forget(&backup_root.join("monitor-state.json"), &old.key());
    }
    Ok(SourceChange {
        old: old.clone(),
        new,
        folder,
        renamed: renamed && had_backup,
        had_backup,
        in_config,
    })
}

/// On Windows (and macOS) `Owner__Repo` and `owner__repo` are the same folder.
fn same_folder_ignoring_case(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
        && match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        }
}

fn rename_folder(from: &Path, to: &Path) -> std::io::Result<()> {
    if same_folder_ignoring_case(from, to) {
        // A change of letter case only: go through a temporary name.
        let tmp = from.with_file_name(format!(
            ".{}.renaming",
            from.file_name().unwrap_or_default().to_string_lossy()
        ));
        std::fs::rename(from, &tmp)?;
        return std::fs::rename(&tmp, to);
    }
    std::fs::rename(from, to)
}

/// Updates the backup's manifest: new source, and a `source_changed` note
/// that the next backup acts on. The fingerprint is dropped so the next run
/// does a real (incremental) backup from the new link instead of declaring
/// the old one current.
fn note_change(dir: &Path, old: &RepoRef, new: &RepoRef, check_history: bool) -> Result<()> {
    let path = dir.join("manifest.json");
    let mut m: Value = serde_json::from_str(
        &std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?,
    )
    .with_context(|| format!("{} is not valid", path.display()))?;
    // Changing it twice before a backup: keep the original old link, since
    // that's what the history on disk came from.
    let from = m["source_changed"]["from"]
        .as_str()
        .map(str::to_string)
        .or_else(|| m["source"].as_str().map(str::to_string))
        .unwrap_or_else(|| old.web_url());
    m["source_changed"] = json!({
        "from": from,
        "to": new.web_url(),
        "at": crate::backup::now_rfc3339(),
        "check_history": check_history,
    });
    m["source"] = json!(new.web_url());
    m["host"] = json!(new.host);
    if let Some(o) = m.as_object_mut() {
        o.remove("fingerprint");
    }
    let tmp = dir.join("manifest.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&m)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// What the next backup must check, from the previous backup's manifest.
pub fn pending_check(manifest: &Value) -> Option<String> {
    let c = &manifest["source_changed"];
    (c["check_history"].as_bool() == Some(true))
        .then(|| c["from"].as_str().unwrap_or("the old link").to_string())
}

/// Branch and tag tips of the old history, default branch first (at most 50).
pub fn old_tips(git_dir: &Path, default_branch: Option<&str>) -> Vec<String> {
    let mut tips: Vec<(bool, String)> = Vec::new();
    let packed = std::fs::read_to_string(git_dir.join("packed-refs")).unwrap_or_default();
    let mut add = |name: &str, sha: &str| {
        let sha = sha.trim();
        if sha.len() >= 40 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
            let is_default = default_branch.is_some_and(|d| name == format!("refs/heads/{d}"));
            if !tips.iter().any(|(_, s)| s == sha) {
                tips.push((is_default, sha.to_string()));
            } else if is_default {
                tips.iter_mut().find(|(_, s)| s == sha).unwrap().0 = true;
            }
        }
    };
    for line in packed.lines() {
        if line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        if let Some((sha, name)) = line.split_once(' ')
            && (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
        {
            add(name, sha);
        }
    }
    for name in crate::git::list_refs(git_dir).unwrap_or_default() {
        if !(name.starts_with("refs/heads/") || name.starts_with("refs/tags/")) {
            continue;
        }
        if let Ok(sha) = std::fs::read_to_string(git_dir.join(&name)) {
            add(&name, &sha);
        }
    }
    tips.sort_by_key(|(d, _)| !*d);
    tips.into_iter().take(50).map(|(_, s)| s).collect()
}

/// Is any of `tips` (commits from the old backup) contained in the branches
/// or tags of the freshly fetched `git_dir`? True if there was nothing to
/// compare.
pub async fn history_continues(git_dir: &Path, tips: &[String]) -> Result<bool> {
    if tips.is_empty() {
        return Ok(true);
    }
    for sha in tips {
        // Lists commits reachable from `sha` but from no branch or tag:
        // nothing means the new history contains it.
        let out = crate::git::run(
            &["rev-list", "-n", "1", sha, "--not", "--branches", "--tags"],
            Some(git_dir),
            None,
        )
        .await;
        if let Ok(o) = out
            && o.trim().is_empty()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The previous links a backup came from, newest last, for the new manifest.
pub fn previous_sources(manifest: &Value) -> Vec<String> {
    let mut v: Vec<String> = manifest["previous_sources"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if let Some(f) = manifest["source_changed"]["from"].as_str()
        && !v.iter().any(|x| x == f)
    {
        v.push(f.to_string());
    }
    v
}
