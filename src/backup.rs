//! Creates one backup of a repository: git history as a bundle plus every pull
//! request as JSON and readable Markdown. The previous backup is replaced only
//! after the new one is complete.

use crate::git;
use crate::github::GitHub;
use crate::repo_ref::RepoRef;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

pub const BUNDLE: &str = "repo.bundle";
const PR_CONCURRENCY: usize = 4;

pub struct Summary {
    pub path: PathBuf,
    pub branches: usize,
    pub tags: usize,
    pub pulls: usize,
    pub releases: usize,
    pub release_files: usize,
    pub warnings: Vec<String>,
}

pub async fn backup_repo(gh: &GitHub, repo: &RepoRef, backup_root: &Path) -> Result<Summary> {
    tokio::fs::create_dir_all(backup_root)
        .await
        .with_context(|| format!("could not create backup folder {}", backup_root.display()))?;
    let final_dir = backup_root.join(repo.dir_name());
    let partial = backup_root.join(format!(".{}.partial", repo.dir_name()));
    if partial.exists() {
        tokio::fs::remove_dir_all(&partial).await?;
    }
    tokio::fs::create_dir_all(&partial).await?;

    let result = build_backup(gh, repo, &partial).await;
    match result {
        Ok(summary) => {
            swap_into_place(&partial, &final_dir).await?;
            Ok(Summary {
                path: final_dir,
                ..summary
            })
        }
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&partial).await;
            Err(e.context(format!(
                "backup of {repo} failed; the previous backup (if any) was kept"
            )))
        }
    }
}

/// Moves the finished backup over the old one, so only the latest is kept.
async fn swap_into_place(partial: &Path, final_dir: &Path) -> Result<()> {
    let old = final_dir.with_file_name(format!(
        ".{}.old",
        final_dir.file_name().unwrap().to_string_lossy()
    ));
    if old.exists() {
        tokio::fs::remove_dir_all(&old).await?;
    }
    if final_dir.exists() {
        tokio::fs::rename(final_dir, &old).await?;
    }
    tokio::fs::rename(partial, final_dir).await?;
    if old.exists() {
        tokio::fs::remove_dir_all(&old).await?;
    }
    Ok(())
}

async fn build_backup(gh: &GitHub, repo: &RepoRef, dir: &Path) -> Result<Summary> {
    let mut warnings = Vec::new();
    let started = now_rfc3339();

    // Repository details. This also confirms the repo is reachable.
    println!("[{repo}] reading repository details");
    let meta = gh
        .get_json(&format!("/repos/{}/{}", repo.owner, repo.name))
        .await
        .context("could not read repository details")?;
    // GitHub can redirect renamed repos; record the canonical name.
    let canonical = meta["full_name"].as_str().unwrap_or_default().to_string();
    let topics = meta["topics"].clone();
    write_json(&dir.join("repo.json"), &meta).await?;

    // Git history: mirror clone, then pack into a single bundle file.
    println!("[{repo}] cloning full git history");
    let mirror = dir.join("mirror.git");
    let mirror_s = mirror.to_string_lossy().to_string();
    git::run(
        &["clone", "--mirror", "--quiet", &repo.clone_url(), &mirror_s],
        None,
        gh.token(),
    )
    .await
    .context("git clone failed")?;

    let refs = git::run(
        &["for-each-ref", "--format=%(refname)"],
        Some(&mirror),
        None,
    )
    .await?;
    let branches = refs
        .lines()
        .filter(|r| r.starts_with("refs/heads/"))
        .count();
    let tags = refs.lines().filter(|r| r.starts_with("refs/tags/")).count();
    let pr_heads = refs
        .lines()
        .filter(|r| r.starts_with("refs/pull/") && r.ends_with("/head"))
        .count();

    let bundle = dir.join(BUNDLE);
    let bundle_s = bundle.to_string_lossy().to_string();
    if branches + tags + pr_heads == 0 {
        warnings.push("repository has no commits; no bundle written".into());
    } else {
        println!(
            "[{repo}] writing git bundle ({branches} branches, {tags} tags, {pr_heads} PR heads)"
        );
        // Branches, tags, and each PR's head commit (kept under refs/pull/N/head,
        // so even PRs from deleted forks/branches stay restorable). The
        // refs/pull/N/merge refs are GitHub-generated and skipped.
        let mut args = vec![
            "bundle",
            "create",
            "--quiet",
            &bundle_s,
            "--branches",
            "--tags",
        ];
        if pr_heads > 0 {
            args.push("--glob=refs/pull/*/head");
        }
        git::run(&args, Some(&mirror), None)
            .await
            .context("git bundle create failed")?;
        git::run(
            &["bundle", "verify", "--quiet", &bundle_s],
            Some(&mirror),
            None,
        )
        .await
        .context("the new bundle failed verification")?;
    }
    tokio::fs::remove_dir_all(&mirror).await?;

    // Pull requests.
    println!("[{repo}] listing pull requests");
    let base = format!("/repos/{}/{}", repo.owner, repo.name);
    let list = gh
        .get_all(&format!(
            "{base}/pulls?state=all&sort=created&direction=asc"
        ))
        .await
        .context("could not list pull requests")?;
    println!("[{repo}] saving {} pull requests", list.len());
    let pulls_dir = dir.join("pulls");
    tokio::fs::create_dir_all(&pulls_dir).await?;

    let sem = Arc::new(Semaphore::new(PR_CONCURRENCY));
    let mut set = JoinSet::new();
    for pr in &list {
        let number = pr["number"]
            .as_u64()
            .context("pull request without a number")?;
        let gh = gh.clone();
        let base = base.clone();
        let pr_dir = pulls_dir.join(number.to_string());
        let sem = sem.clone();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await;
            save_pull(&gh, &base, number, &pr_dir)
                .await
                .map(|w| (number, w))
        });
    }
    let mut index = Vec::new();
    let mut done = 0;
    while let Some(res) = set.join_next().await {
        let (_, pr_warn) = res??;
        warnings.extend(pr_warn);
        done += 1;
        if done % 25 == 0 {
            println!("[{repo}]   {done}/{} pull requests saved", list.len());
        }
    }
    warnings.sort();
    for pr in &list {
        index.push(json!({
            "number": pr["number"],
            "title": pr["title"],
            "state": pr["state"],
            "merged_at": pr["merged_at"],
            "draft": pr["draft"],
            "user": pr["user"]["login"],
            "base": pr["base"]["ref"],
            "head": pr["head"]["ref"],
            "head_sha": pr["head"]["sha"],
            "created_at": pr["created_at"],
        }));
    }
    write_json(&pulls_dir.join("index.json"), &Value::Array(index)).await?;

    // Releases and their downloadable files.
    println!("[{repo}] saving releases");
    let rel = crate::releases::save_releases(gh, repo, dir).await?;

    let manifest = json!({
        "format": "gh-backup/1",
        "tool_version": env!("CARGO_PKG_VERSION"),
        "source": format!("https://github.com/{repo}"),
        "canonical_name": canonical,
        "default_branch": meta["default_branch"],
        "description": meta["description"],
        "homepage": meta["homepage"],
        "topics": topics,
        "private": meta["private"],
        "started_at": started,
        "finished_at": now_rfc3339(),
        "branches": branches,
        "tags": tags,
        "pull_requests": list.len(),
        "releases": rel.releases,
        "release_files": rel.assets,
        "release_bytes": rel.bytes,
        "warnings": warnings,
    });
    write_json(&dir.join("manifest.json"), &manifest).await?;
    tokio::fs::write(dir.join("RESTORE.md"), restore_readme(repo, &meta)).await?;

    Ok(Summary {
        path: dir.to_path_buf(),
        branches,
        tags,
        pulls: list.len(),
        releases: rel.releases,
        release_files: rel.assets,
        warnings,
    })
}

/// Saves one pull request: details, comments, reviews, commits and diff.
async fn save_pull(gh: &GitHub, base: &str, n: u64, dir: &Path) -> Result<Vec<String>> {
    tokio::fs::create_dir_all(dir).await?;
    let mut warnings = Vec::new();
    let pull = gh.get_json(&format!("{base}/pulls/{n}")).await?;
    let comments = gh.get_all(&format!("{base}/issues/{n}/comments")).await?;
    let review_comments = gh.get_all(&format!("{base}/pulls/{n}/comments")).await?;
    let reviews = gh.get_all(&format!("{base}/pulls/{n}/reviews")).await?;
    let commits = gh.get_all(&format!("{base}/pulls/{n}/commits")).await?;
    match gh
        .get_text(&format!("{base}/pulls/{n}"), "application/vnd.github.diff")
        .await
    {
        Ok(diff) => tokio::fs::write(dir.join("diff.patch"), diff).await?,
        // GitHub refuses diffs over 20,000 lines or 300 files. Save the per-file
        // list instead; the full code is still in the bundle under refs/pull/N/head.
        Err(e) if crate::github::is_status(&e, reqwest::StatusCode::NOT_ACCEPTABLE) => {
            let files = gh.get_all(&format!("{base}/pulls/{n}/files")).await?;
            write_json(&dir.join("files.json"), &Value::Array(files)).await?;
            warnings.push(format!(
                "PR #{n}: diff too large for GitHub to send; saved files.json instead (code is in the bundle)"
            ));
        }
        Err(e) => warnings.push(format!("PR #{n}: diff not saved ({e})")),
    }
    write_json(&dir.join("pull.json"), &pull).await?;
    write_json(&dir.join("comments.json"), &Value::Array(comments.clone())).await?;
    write_json(
        &dir.join("review_comments.json"),
        &Value::Array(review_comments.clone()),
    )
    .await?;
    write_json(&dir.join("reviews.json"), &Value::Array(reviews.clone())).await?;
    write_json(&dir.join("commits.json"), &Value::Array(commits)).await?;
    let md = conversation_markdown(&pull, &comments, &reviews, &review_comments);
    tokio::fs::write(dir.join("conversation.md"), md).await?;
    Ok(warnings)
}

/// A readable, chronological view of a PR's discussion.
pub fn conversation_markdown(
    pull: &Value,
    comments: &[Value],
    reviews: &[Value],
    review_comments: &[Value],
) -> String {
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let state = if !pull["merged_at"].is_null() {
        "merged".to_string()
    } else {
        s(&pull["state"])
    };
    let mut out = format!(
        "# #{} {}\n\n- Author: @{}\n- State: {}\n- Branch: `{}` into `{}`\n- Created: {}\n- Original: {}\n\n{}\n",
        pull["number"],
        s(&pull["title"]),
        s(&pull["user"]["login"]),
        state,
        s(&pull["head"]["label"]),
        s(&pull["base"]["ref"]),
        s(&pull["created_at"]),
        s(&pull["html_url"]),
        if pull["body"].is_null() {
            "_No description._".to_string()
        } else {
            s(&pull["body"])
        },
    );

    let mut events: Vec<(String, String)> = Vec::new();
    for c in comments {
        events.push((
            s(&c["created_at"]),
            format!(
                "### @{} commented ({})\n\n{}\n",
                s(&c["user"]["login"]),
                s(&c["created_at"]),
                s(&c["body"])
            ),
        ));
    }
    for r in reviews {
        let when = s(&r["submitted_at"]);
        let body = s(&r["body"]);
        events.push((
            when.clone(),
            format!(
                "### @{} reviewed: {} ({})\n\n{}\n",
                s(&r["user"]["login"]),
                s(&r["state"]).to_lowercase().replace('_', " "),
                when,
                body
            ),
        ));
    }
    for c in review_comments {
        let line = c["line"]
            .as_u64()
            .or(c["original_line"].as_u64())
            .map(|l| format!(":{l}"))
            .unwrap_or_default();
        events.push((
            s(&c["created_at"]),
            format!(
                "### @{} on `{}{}` ({})\n\n```diff\n{}\n```\n\n{}\n",
                s(&c["user"]["login"]),
                s(&c["path"]),
                line,
                s(&c["created_at"]),
                last_lines(&s(&c["diff_hunk"]), 6),
                s(&c["body"])
            ),
        ));
    }
    events.sort_by(|a, b| a.0.cmp(&b.0));
    if !events.is_empty() {
        out.push_str("\n## Conversation\n\n");
        for (_, e) in events {
            out.push_str(&e);
            out.push('\n');
        }
    }
    out
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn restore_readme(repo: &RepoRef, meta: &Value) -> String {
    let default_branch = meta["default_branch"].as_str().unwrap_or("main");
    format!(
        r#"# Backup of {repo}

This folder is a complete backup of https://github.com/{repo}.

| File | What it holds |
|---|---|
| `repo.bundle` | Every branch, every tag and the head commit of every pull request, with full history. |
| `repo.json` | Repository settings and description as GitHub reported them. |
| `pulls/index.json` | One line per pull request. |
| `pulls/<number>/` | `pull.json` (details), `comments.json`, `reviews.json`, `review_comments.json`, `commits.json`, `diff.patch`, and `conversation.md` (readable view). |
| `releases/<tag>/` | `release.json` (title, notes, flags) and `assets/` with every file attached to the release. |
| `manifest.json` | When the backup was made and what it contains. |

## Restore with gh-backup (easiest)

1. Create a new, empty repository on GitHub (or any git host). Do not add a README.
2. Run:

```
gh-backup restore "<this folder>" --to https://github.com/NEW_OWNER/NEW_REPO
```

That pushes all branches and tags and recreates the releases with their files
(on GitHub; skip with `--no-releases`). Add `--pr-branches` to also push each pull
request's code as a branch named `pr/<number>`, and `--recreate-prs` to reopen
the open pull requests on the new GitHub repo with their original description
and conversation. Set `GITHUB_TOKEN` to a token that can write to the new repo.

## Restore with plain git (no gh-backup needed)

```
git clone --mirror repo.bundle restored.git
cd restored.git
git push https://github.com/NEW_OWNER/NEW_REPO.git 'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*'
# optional: pull request code as branches pr/<number>
git push https://github.com/NEW_OWNER/NEW_REPO.git 'refs/pull/*/head:refs/heads/pr/*'
```

Do not use `git push --mirror`: GitHub rejects the `refs/pull/...` refs.

To get a normal working copy instead: `git clone repo.bundle my-checkout`
(checks out `{default_branch}`).
"#
    )
}

async fn write_json(path: &Path, v: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(v)?;
    tokio::fs::write(path, text)
        .await
        .with_context(|| format!("could not write {}", path.display()))
}

pub fn now_rfc3339() -> String {
    // Avoids a date crate: format UTC time from the Unix timestamp.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if mo <= 2 { 1 } else { 0 };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Reads a finished backup's manifest, failing if the folder is not a backup.
pub fn read_manifest(dir: &Path) -> Result<Value> {
    let p = dir.join("manifest.json");
    let text = std::fs::read_to_string(&p).with_context(|| {
        format!(
            "{} is not a gh-backup folder (no manifest.json)",
            dir.display()
        )
    })?;
    let v: Value = serde_json::from_str(&text)?;
    if v["format"] != "gh-backup/1" {
        bail!("unknown backup format in {}", p.display());
    }
    Ok(v)
}
