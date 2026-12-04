//! Pushes a backup to a new remote and optionally recreates open pull requests.

use crate::backup::{BUNDLE, HISTORY, read_manifest};
use crate::config::Config;
use crate::forge::{ForgeKind, Remote};
use crate::git;
use crate::repo_ref::RepoRef;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::Path;

pub struct RestoreOptions {
    pub pr_branches: bool,
    pub recreate_prs: bool,
    pub releases: bool,
}

pub async fn restore(
    cfg: &Config,
    backup_dir: &Path,
    to: &str,
    opts: &RestoreOptions,
) -> Result<()> {
    let manifest = read_manifest(backup_dir)?;
    // New backups hold the history as a git folder; older ones as repo.bundle.
    let git_dir = backup_dir.join(HISTORY);
    let bundle = backup_dir.join(BUNDLE);
    if !git_dir.is_dir() && !bundle.exists() {
        bail!(
            "{} has no git history (the source repository was empty)",
            backup_dir.display()
        );
    }
    // A link (https://host/owner/repo, git@host:owner/repo) or a bare
    // "owner/repo" (GitHub) is a hosted repo; anything else (a local path) is
    // pushed to as given.
    let looks_local = to.starts_with(['/', '.', '~'])
        || to.contains('\\')
        || (to.len() > 1 && to.as_bytes()[1] == b':' && !to.contains('@'))
        || to.starts_with("file://");
    let target = if looks_local {
        None
    } else {
        Some(RepoRef::parse(to)?)
    };
    let remote = match &target {
        Some(t) => Some(Remote::connect(cfg, t).await?),
        None => None,
    };
    let push_url = match &target {
        Some(t) => t.clone_url(),
        None => to.to_string(),
    };
    // The token for that host goes only to that host.
    let auth = remote.as_ref().and_then(|r| r.git_auth.as_ref());
    let can_prs = remote
        .as_ref()
        .is_some_and(|r| matches!(r.kind, ForgeKind::GitHub | ForgeKind::Gitea));
    if opts.recreate_prs && !can_prs {
        bail!("--recreate-prs only works when the destination is on GitHub, Gitea or Forgejo");
    }

    // Push straight from the git folder; an old bundle is unpacked first.
    let temp = (!git_dir.is_dir())
        .then(|| tempdir(backup_dir))
        .transpose()?;
    let work = temp.clone().unwrap_or_else(|| git_dir.clone());
    let res = async {
        if let Some(t) = &temp {
            crate::say!("Unpacking {}", bundle.display());
            git::run(
                &[
                    "clone",
                    "--mirror",
                    "--quiet",
                    &bundle.to_string_lossy(),
                    &t.to_string_lossy(),
                ],
                None,
                None,
            )
            .await?;
        }
        crate::say!("Pushing branches and tags to {push_url}");
        git::run(
            &[
                "push",
                "--quiet",
                &push_url,
                "refs/heads/*:refs/heads/*",
                "refs/tags/*:refs/tags/*",
            ],
            Some(&work),
            auth,
        )
        .await?;
        if opts.pr_branches || opts.recreate_prs {
            let refs = git::list_refs(&work)?.join("\n");
            for (prefix, spec) in [
                ("refs/pull/", "refs/pull/*/head:refs/heads/pr/*"),
                (
                    "refs/merge-requests/",
                    "refs/merge-requests/*/head:refs/heads/pr/*",
                ),
            ] {
                if refs.lines().any(|r| r.starts_with(prefix)) {
                    crate::say!("Pushing pull request code as pr/<number> branches");
                    git::run(&["push", "--quiet", &push_url, spec], Some(&work), auth).await?;
                }
            }
        }
        anyhow::Ok(())
    }
    .await;
    if let Some(t) = &temp {
        let _ = std::fs::remove_dir_all(t);
    }
    res?;

    let Some(remote) = remote else {
        if opts.releases {
            crate::say!(
                "note: releases are only recreated on GitHub, Gitea and Forgejo; their files are in {}",
                backup_dir.join("releases").display()
            );
        }
        crate::say!("Restore finished.");
        return Ok(());
    };
    let has_token = remote.has_token();
    if has_token && remote.api.is_some() {
        restore_settings(&remote, &manifest).await;
    }
    if opts.releases {
        if remote.kind == ForgeKind::GitLab || remote.kind == ForgeKind::Plain {
            crate::say!(
                "note: releases are only recreated on GitHub, Gitea and Forgejo; their files are in {}",
                backup_dir.join("releases").display()
            );
        } else if has_token {
            crate::releases::restore_releases(&remote, backup_dir).await?;
        } else {
            crate::warn_line!(
                "note: releases not recreated; put a token for {} in the config to do that",
                remote.repo.host
            );
        }
    }
    if opts.recreate_prs {
        recreate_open_prs(&remote, backup_dir, &manifest).await?;
    }
    crate::say!("Restore finished.");
    Ok(())
}

/// Sets the default branch, description, homepage and topics on the new
/// repo. Best effort: a failure only prints a note.
async fn restore_settings(target: &Remote, manifest: &Value) {
    let Some(api) = &target.api else { return };
    let path = target.repo_path();
    let gitea = target.kind == ForgeKind::Gitea;
    let gitlab = target.kind == ForgeKind::GitLab;
    let mut body = json!({});
    for key in ["default_branch", "description", "homepage"] {
        if let Some(v) = manifest[key].as_str() {
            let name = match key {
                "homepage" if gitea => "website",
                "homepage" if gitlab => continue,
                k => k,
            };
            body[name] = json!(v);
        }
    }
    let res = if gitlab {
        api.put_json(&path, &body).await
    } else {
        api.patch_json(&path, &body).await
    };
    if let Err(e) = res {
        crate::warn_line!("note: could not copy repository settings: {e}");
    }
    if let Some(topics) = manifest["topics"].as_array().filter(|t| !t.is_empty()) {
        let res = match target.kind {
            ForgeKind::Gitea => {
                api.put_json(&format!("{path}/topics"), &json!({ "topics": topics }))
                    .await
            }
            ForgeKind::GitLab => api.put_json(&path, &json!({ "topics": topics })).await,
            _ => {
                api.put_json(&format!("{path}/topics"), &json!({ "names": topics }))
                    .await
            }
        };
        if let Err(e) = res {
            crate::warn_line!("note: could not copy topics: {e}");
        }
    }
}

async fn recreate_open_prs(remote: &Remote, backup_dir: &Path, manifest: &Value) -> Result<()> {
    let target = &remote.repo;
    let Some(gh) = remote.api.as_ref().filter(|_| remote.has_token()) else {
        bail!("--recreate-prs needs a token in the config that can write to {target}");
    };
    let index: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(backup_dir.join("pulls/index.json"))
            .context("pulls/index.json missing")?,
    )?;
    let default_branch = manifest["default_branch"]
        .as_str()
        .unwrap_or("main")
        .to_string();
    let open: Vec<&Value> = index.iter().filter(|p| p["state"] == "open").collect();
    crate::say!("Recreating {} open pull requests on {target}", open.len());
    for p in open {
        let n = p["number"].as_u64().unwrap_or(0);
        let conv_path = backup_dir.join(format!("pulls/{n}/conversation.md"));
        let conversation = std::fs::read_to_string(&conv_path).unwrap_or_default();
        let mut body = format!(
            "_Restored from a backup of {} (originally #{n} by @{})._\n\n---\n\n{}",
            manifest["source"].as_str().unwrap_or(""),
            p["user"].as_str().unwrap_or("unknown"),
            conversation
        );
        // GitHub caps PR bodies at 65536 characters.
        if body.chars().count() > 65_000 {
            body = body.chars().take(64_000).collect::<String>()
                + "\n\n_(Truncated. Full history is in the backup's pulls folder.)_";
        }
        let base = p["base"].as_str().unwrap_or(&default_branch).to_string();
        let mut req = json!({
            "title": p["title"],
            "head": format!("pr/{n}"),
            "base": base,
            "body": body,
            "draft": p["draft"].as_bool().unwrap_or(false),
        });
        let path = format!("{}/pulls", remote.repo_path());
        let created = match gh.post_json(&path, &req).await {
            Ok(v) => Ok(v),
            Err(_) if base != default_branch => {
                // The original base branch may not exist anymore; fall back.
                req["base"] = json!(default_branch);
                gh.post_json(&path, &req).await
            }
            Err(e) => Err(e),
        };
        match created {
            Ok(v) => crate::say!("  #{n} -> {}", v["html_url"].as_str().unwrap_or("?")),
            Err(e) => crate::warn_line!("  #{n} could not be recreated: {e}"),
        }
    }
    Ok(())
}

fn tempdir(near: &Path) -> Result<std::path::PathBuf> {
    let parent = near.parent().unwrap_or(near);
    let p = parent.join(format!(".restore-{}", std::process::id()));
    if p.exists() {
        std::fs::remove_dir_all(&p)?;
    }
    Ok(p)
}
