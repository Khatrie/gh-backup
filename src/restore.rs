//! Pushes a backup to a new remote and optionally recreates open pull requests.

use crate::backup::{BUNDLE, read_manifest};
use crate::git;
use crate::github::GitHub;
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
    gh: &GitHub,
    backup_dir: &Path,
    to: &str,
    opts: &RestoreOptions,
) -> Result<()> {
    let manifest = read_manifest(backup_dir)?;
    let bundle = backup_dir.join(BUNDLE);
    if !bundle.exists() {
        bail!(
            "{} has no repo.bundle (the source repository was empty)",
            backup_dir.display()
        );
    }
    // A github.com link or a bare "owner/repo" means GitHub; anything else
    // (another host, a local path) is pushed to as given.
    let bare_owner_repo = to.matches('/').count() == 1
        && !to.starts_with(['/', '.', '~'])
        && !to.contains(':')
        && !to.contains('\\');
    let target = if to.contains("github.com") || bare_owner_repo {
        Some(RepoRef::parse(to)?)
    } else {
        None
    };
    let push_url = match &target {
        Some(t) => t.clone_url(),
        None => to.to_string(),
    };
    // Only send the GitHub token to GitHub.
    let token = if target.is_some() { gh.token() } else { None };
    if opts.recreate_prs && target.is_none() {
        bail!("--recreate-prs only works when the destination is on github.com");
    }

    let work = tempdir(backup_dir)?;
    let work_s = work.to_string_lossy().to_string();
    let bundle_s = bundle.to_string_lossy().to_string();
    println!("Unpacking {}", bundle.display());
    let res = async {
        git::run(
            &["clone", "--mirror", "--quiet", &bundle_s, &work_s],
            None,
            None,
        )
        .await?;
        println!("Pushing branches and tags to {push_url}");
        git::run(
            &[
                "push",
                "--quiet",
                &push_url,
                "refs/heads/*:refs/heads/*",
                "refs/tags/*:refs/tags/*",
            ],
            Some(&work),
            token,
        )
        .await?;
        if opts.pr_branches || opts.recreate_prs {
            println!("Pushing pull request code as pr/<number> branches");
            git::run(
                &[
                    "push",
                    "--quiet",
                    &push_url,
                    "refs/pull/*/head:refs/heads/pr/*",
                ],
                Some(&work),
                token,
            )
            .await?;
        }
        anyhow::Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&work);
    res?;

    if let (Some(t), true) = (&target, gh.has_token()) {
        restore_settings(gh, t, &manifest).await;
    }
    if opts.releases {
        match (&target, gh.has_token()) {
            (Some(t), true) => crate::releases::restore_releases(gh, backup_dir, t).await?,
            (Some(_), false) => {
                eprintln!("note: releases not recreated; set GITHUB_TOKEN to do that")
            }
            (None, _) => println!(
                "note: releases can only be recreated on GitHub; their files are in {}",
                backup_dir.join("releases").display()
            ),
        }
    }
    if opts.recreate_prs {
        let target = target.unwrap();
        recreate_open_prs(gh, backup_dir, &target, &manifest).await?;
    }
    println!("Restore finished.");
    Ok(())
}

/// Sets the default branch, description, homepage and topics on the new GitHub
/// repo. Best effort: a failure only prints a note.
async fn restore_settings(gh: &GitHub, target: &RepoRef, manifest: &Value) {
    let path = format!("/repos/{}/{}", target.owner, target.name);
    let mut body = json!({});
    for key in ["default_branch", "description", "homepage"] {
        if let Some(v) = manifest[key].as_str() {
            body[key] = json!(v);
        }
    }
    if let Err(e) = gh.patch_json(&path, &body).await {
        eprintln!("note: could not copy repository settings: {e}");
    }
    if let Some(topics) = manifest["topics"].as_array().filter(|t| !t.is_empty()) {
        let url = format!("{path}/topics");
        if let Err(e) = gh.put_json(&url, &json!({ "names": topics })).await {
            eprintln!("note: could not copy topics: {e}");
        }
    }
}

async fn recreate_open_prs(
    gh: &GitHub,
    backup_dir: &Path,
    target: &RepoRef,
    manifest: &Value,
) -> Result<()> {
    if !gh.has_token() {
        bail!("--recreate-prs needs GITHUB_TOKEN set to a token that can write to {target}");
    }
    let index: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(backup_dir.join("pulls/index.json"))
            .context("pulls/index.json missing")?,
    )?;
    let default_branch = manifest["default_branch"]
        .as_str()
        .unwrap_or("main")
        .to_string();
    let open: Vec<&Value> = index.iter().filter(|p| p["state"] == "open").collect();
    println!("Recreating {} open pull requests on {target}", open.len());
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
        let path = format!("/repos/{}/{}/pulls", target.owner, target.name);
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
            Ok(v) => println!("  #{n} -> {}", v["html_url"].as_str().unwrap_or("?")),
            Err(e) => eprintln!("  #{n} could not be recreated: {e}"),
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
