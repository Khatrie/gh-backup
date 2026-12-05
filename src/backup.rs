//! Creates one backup of a repository: git history as a bundle plus every pull
//! request as JSON and readable Markdown. The previous backup is replaced only
//! after the new one is complete.

use crate::forge::{ForgeKind, Remote};
use crate::git;
use crate::github::GitHub;
use crate::repo_ref::RepoRef;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Backups made before December 2026 hold the history as this single file.
pub const BUNDLE: &str = "repo.bundle";
/// The history: a bare git repository (all branches, tags and PR heads).
pub const HISTORY: &str = "repo.git";

pub struct Summary {
    pub path: PathBuf,
    pub branches: usize,
    pub tags: usize,
    pub pulls: usize,
    pub releases: usize,
    pub release_files: usize,
    pub warnings: Vec<String>,
    /// Nothing changed since the last backup, so nothing was downloaded and
    /// the backup on disk was kept as it is.
    pub unchanged: bool,
}

pub async fn backup_repo(remote: &Remote, backup_root: &Path) -> Result<Summary> {
    let repo = &remote.repo;
    tokio::fs::create_dir_all(backup_root)
        .await
        .with_context(|| format!("could not create backup folder {}", backup_root.display()))?;
    let final_dir = backup_root.join(repo.dir_name());

    // Has anything changed since the last backup?
    let survey = crate::incremental::survey(remote).await?;
    let fingerprint = survey.fingerprint(remote.kind);
    let previous = read_manifest(&final_dir).ok();
    if let Some(m) = &previous
        && m["fingerprint"].as_str() == Some(fingerprint.as_str())
    {
        crate::say!("[{repo}] unchanged since the last backup; nothing downloaded");
        mark_up_to_date(&final_dir, m)?;
        let n = |k: &str| m[k].as_u64().unwrap_or(0) as usize;
        return Ok(Summary {
            path: final_dir,
            branches: n("branches"),
            tags: n("tags"),
            pulls: n("pull_requests"),
            releases: n("releases"),
            release_files: n("release_files"),
            warnings: Vec::new(),
            unchanged: true,
        });
    }
    let previous_dir = previous.is_some().then_some(final_dir.as_path());

    // The link was changed since the last backup: remember the old history's
    // branch tips, to make sure the new link really is the same repo.
    let check_from = previous.as_ref().and_then(crate::relocate::pending_check);
    let old_tips = match (&check_from, &previous) {
        (Some(_), Some(m)) => {
            crate::relocate::old_tips(&final_dir.join(HISTORY), m["default_branch"].as_str())
        }
        _ => Vec::new(),
    };

    let partial = backup_root.join(format!(".{}.partial", repo.dir_name()));
    if partial.exists() {
        tokio::fs::remove_dir_all(&partial).await?;
    }
    tokio::fs::create_dir_all(&partial).await?;

    let mut result = build_backup(remote, &survey, &fingerprint, previous_dir, &partial).await;
    if result.is_ok()
        && let Some(from) = &check_from
        && !crate::relocate::history_continues(&partial.join(HISTORY), &old_tips).await?
    {
        result = Err(anyhow::anyhow!(
            "the new link's history doesn't contain any branch or tag from the existing backup \
             (made from {from}), so it looks like a different repository. Nothing was replaced. \
             If the history really was rewritten, change the link again with the history check \
             turned off"
        ));
    }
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
            Err(e.context("the previous backup (if any) was kept"))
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

/// Updates the manifest of a backup that is still current (nothing changed).
fn mark_up_to_date(dir: &Path, manifest: &Value) -> Result<()> {
    let mut m = manifest.clone();
    m["up_to_date_at"] = json!(now_rfc3339());
    let tmp = dir.join("manifest.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&m)?)?;
    std::fs::rename(&tmp, dir.join("manifest.json"))?;
    Ok(())
}

async fn build_backup(
    remote: &Remote,
    survey: &crate::incremental::Survey,
    fingerprint: &str,
    previous: Option<&Path>,
    dir: &Path,
) -> Result<Summary> {
    let repo = &remote.repo;
    let mut warnings = Vec::new();
    let started = now_rfc3339();

    let meta = &survey.meta;
    let info = RepoInfo::from_meta(remote.kind, meta);
    write_json(&dir.join("repo.json"), meta).await?;

    // Git history: a bare git folder. With a previous backup it starts as a
    // hard-linked copy of the old one (instant, no extra disk space) and only
    // new commits are fetched; nothing is unpacked or repacked.
    let mirror = dir.join(HISTORY);
    let steps = steps_for(remote);
    let key = repo.key();
    report(&key, 2, steps, "Connecting", None, String::new());
    fetch_history(remote, previous, &mirror, steps).await?;

    // Read the ref names from the files rather than with `git for-each-ref`:
    // one git process less, and that one failed without a message on Windows.
    let refs = git::list_refs(&mirror)?.join("\n");
    let branches = refs
        .lines()
        .filter(|r| r.starts_with("refs/heads/"))
        .count();
    let tags = refs.lines().filter(|r| r.starts_with("refs/tags/")).count();
    if refs.lines().next().is_none() {
        warnings.push("repository has no commits yet".into());
    }

    // Pull requests and releases (not for plain git hosts). PR commit lists
    // and diffs the server fails to send are rebuilt from the history.
    let pulls_dir = dir.join("pulls");
    tokio::fs::create_dir_all(&pulls_dir).await?;
    let (pull_count, rel) = match &remote.api {
        Some(api) => {
            let n = save_pulls(
                remote,
                api,
                &survey.pulls,
                previous,
                &mirror,
                &pulls_dir,
                &mut warnings,
            )
            .await?;
            crate::say!("[{repo}] saving releases");
            let rel =
                crate::releases::save_release_list(remote, &survey.releases, previous, dir).await?;
            (n, rel)
        }
        None => {
            warnings.push(format!(
                "{} is not a GitHub, GitLab, Gitea or Forgejo server (or it couldn't be recognised), \
                 so only the git history was backed up; set its type under [hosts] if this is wrong",
                repo.host
            ));
            write_json(&pulls_dir.join("index.json"), &json!([])).await?;
            (
                0,
                crate::releases::Saved {
                    releases: 0,
                    assets: 0,
                    bytes: 0,
                },
            )
        }
    };
    warnings.sort();

    let manifest = json!({
        "format": "gh-backup/2",
        "history": HISTORY,
        "tool_version": env!("CARGO_PKG_VERSION"),
        "source": repo.web_url(),
        "host": repo.host,
        "forge": remote.kind.as_str(),
        "canonical_name": info.canonical,
        "default_branch": info.default_branch,
        "description": info.description,
        "homepage": info.homepage,
        "topics": info.topics,
        "private": info.private,
        "started_at": started,
        "finished_at": now_rfc3339(),
        "branches": branches,
        "tags": tags,
        "pull_requests": pull_count,
        "releases": rel.releases,
        "release_files": rel.assets,
        "release_bytes": rel.bytes,
        "warnings": warnings,
        "fingerprint": fingerprint,
    });
    let mut manifest = manifest;
    let earlier = previous
        .and_then(|p| read_manifest(p).ok())
        .map(|m| crate::relocate::previous_sources(&m))
        .unwrap_or_default();
    if !earlier.is_empty() {
        manifest["previous_sources"] = json!(earlier);
    }
    write_json(&dir.join("manifest.json"), &manifest).await?;
    tokio::fs::write(
        dir.join("RESTORE.md"),
        restore_readme(
            repo,
            remote.kind,
            info.default_branch.as_str().unwrap_or("main"),
        ),
    )
    .await?;

    Ok(Summary {
        path: dir.to_path_buf(),
        branches,
        tags,
        pulls: pull_count,
        releases: rel.releases,
        release_files: rel.assets,
        warnings,
        unchanged: false,
    })
}

/// The refs a backup keeps: branches, tags, and each PR's head commit (GitHub
/// and Gitea keep them under refs/pull/N/head, GitLab under
/// refs/merge-requests/N/head), so even PRs from deleted forks stay
/// restorable. Generated merge refs are left out.
const REFSPECS: [&str; 4] = [
    "+refs/heads/*:refs/heads/*",
    "+refs/tags/*:refs/tags/*",
    "+refs/pull/*/head:refs/pull/*/head",
    "+refs/merge-requests/*/head:refs/merge-requests/*/head",
];

/// Fills the bare repo `mirror` with the repo's history, downloading only
/// what the previous backup doesn't have.
async fn fetch_history(
    remote: &Remote,
    previous: Option<&Path>,
    mirror: &Path,
    steps: u8,
) -> Result<()> {
    let repo = &remote.repo;
    let key = repo.key();
    let mirror_s = mirror.to_string_lossy().to_string();
    let url = repo.clone_url();

    // Start from the previous backup when there is one.
    let mut seeded = false;
    if let Some(prev) = previous {
        let prev_git = prev.join(HISTORY);
        let prev_bundle = prev.join(BUNDLE);
        if prev_git.is_dir() {
            report(
                &key,
                2,
                steps,
                "Reusing the previous backup",
                None,
                String::new(),
            );
            let (src, dst) = (prev_git.clone(), mirror.to_path_buf());
            seeded = tokio::task::spawn_blocking(move || {
                crate::incremental::link_or_copy_dir(&src, &dst)
            })
            .await?
            .is_ok();
        } else if prev_bundle.exists() {
            // One-time move from the old single-file format.
            crate::say!("[{repo}] converting the previous backup from repo.bundle to a git folder");
            seeded = git::run_with_progress(
                &[
                    "clone",
                    "--mirror",
                    "--progress",
                    &prev_bundle.to_string_lossy(),
                    &mirror_s,
                ],
                None,
                None,
                &mut |line| {
                    if let Some((_, frac, _)) = crate::log::parse_git_progress(line) {
                        report(
                            &key,
                            2,
                            steps,
                            "Converting the previous backup",
                            Some(frac),
                            String::new(),
                        );
                    }
                },
            )
            .await
            .is_ok();
            if seeded {
                // A clone from a bundle names its branches as remote branches
                // of "origin"; the fetch below puts everything in place.
                let _ = git::run(&["remote", "remove", "origin"], Some(mirror), None).await;
            }
        }
        if !seeded {
            let _ = tokio::fs::remove_dir_all(mirror).await;
        }
    }
    if seeded {
        crate::say!("[{repo}] fetching only what's new since the last backup");
    } else {
        crate::say!("[{repo}] downloading full git history");
        git::run(&["init", "--bare", "--quiet", &mirror_s], None, None).await?;
    }

    let mut args = vec!["fetch", "--prune", "--progress", "--no-tags", &url];
    args.extend(REFSPECS);
    git::run_with_progress(&args, Some(mirror), remote.git_auth.as_ref(), &mut |line| {
        if let Some((phase, frac, detail)) = crate::log::parse_git_progress(line) {
            report(&key, 2, steps, &phase, Some(frac), detail);
        }
    })
    .await
    .context("git fetch failed")?;
    report(
        &key,
        2,
        steps,
        "Downloading history",
        Some(1.0),
        String::new(),
    );
    // Keeps the folder tidy over many updates (only acts when needed).
    let _ = git::run(&["gc", "--auto", "--quiet"], Some(mirror), None).await;
    Ok(())
}

/// Writes the history of a backup as one `.bundle` file (for sharing or
/// moving). Works for both backup formats. Returns the file written.
pub async fn export_bundle(backup_dir: &Path, out: &Path, progress_key: &str) -> Result<PathBuf> {
    let git_dir = backup_dir.join(HISTORY);
    let old = backup_dir.join(BUNDLE);
    if !git_dir.is_dir() {
        if old.exists() {
            tokio::fs::copy(&old, out).await?;
            return Ok(out.to_path_buf());
        }
        bail!("{} has no git history to export", backup_dir.display());
    }
    if let Some(d) = out.parent() {
        tokio::fs::create_dir_all(d).await?;
    }
    let out_s = out.to_string_lossy().to_string();
    git::run_with_progress(
        &["bundle", "create", "--progress", &out_s, "--all"],
        Some(&git_dir),
        None,
        &mut |line| {
            if let Some((_, frac, _)) = crate::log::parse_git_progress(line) {
                crate::log::progress(crate::log::Progress {
                    key: progress_key.to_string(),
                    step: 1,
                    steps: 1,
                    phase: "Writing the bundle".into(),
                    fraction: Some(frac),
                    detail: String::new(),
                });
            }
        },
    )
    .await
    .context("git bundle create failed")?;
    git::run(
        &["bundle", "verify", "--quiet", &out_s],
        Some(&git_dir),
        None,
    )
    .await
    .context("the bundle failed verification")?;
    crate::log::progress_clear(progress_key);
    Ok(out.to_path_buf())
}

/// "HTTP 500 Internal Server Error" for a server error, else the error text.
fn short_error(e: &anyhow::Error) -> String {
    match e.downcast_ref::<crate::github::HttpError>() {
        Some(h) => format!("HTTP {}", h.status),
        None => format!("{e:#}"),
    }
}

/// Sends a progress update for this repo's backup (shown as a progress bar
/// in the desktop app).
/// How many progress steps a backup has: checking for changes, history,
/// and (with an API) pull requests and releases.
pub(crate) fn steps_for(remote: &Remote) -> u8 {
    if remote.api.is_some() { 4 } else { 2 }
}

pub(crate) fn report(
    key: &str,
    step: u8,
    steps: u8,
    phase: &str,
    fraction: Option<f32>,
    detail: String,
) {
    crate::log::progress(crate::log::Progress {
        key: key.to_string(),
        step,
        steps,
        phase: phase.to_string(),
        fraction,
        detail,
    });
}

/// The repository details every host has, under their GitHub names.
struct RepoInfo {
    canonical: String,
    default_branch: Value,
    description: Value,
    homepage: Value,
    topics: Value,
    private: Value,
}

impl RepoInfo {
    fn from_meta(kind: ForgeKind, m: &Value) -> Self {
        match kind {
            ForgeKind::GitLab => RepoInfo {
                canonical: m["path_with_namespace"].as_str().unwrap_or_default().into(),
                default_branch: m["default_branch"].clone(),
                description: m["description"].clone(),
                homepage: Value::Null,
                topics: m["topics"].clone(),
                private: json!(m["visibility"].as_str().is_some_and(|v| v != "public")),
            },
            _ => RepoInfo {
                canonical: m["full_name"].as_str().unwrap_or_default().into(),
                default_branch: m["default_branch"].clone(),
                description: m["description"].clone(),
                // Gitea/Forgejo call it "website".
                homepage: if m["homepage"].is_null() {
                    m["website"].clone()
                } else {
                    m["homepage"].clone()
                },
                topics: m["topics"].clone(),
                private: m["private"].clone(),
            },
        }
    }
}

/// Saves every pull request (merge request on GitLab) into `pulls_dir`.
/// Returns how many there were.
async fn save_pulls(
    remote: &Remote,
    api: &GitHub,
    list: &[Value],
    previous: Option<&Path>,
    mirror: &Path,
    pulls_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<usize> {
    let repo = &remote.repo;
    let word = remote.kind.pr_word();
    let key = repo.key();
    let base = remote.repo_path();
    let number_key = if remote.kind == ForgeKind::GitLab {
        "iid"
    } else {
        "number"
    };

    // PRs whose updated_at is the same as in the previous backup are copied
    // from it instead of downloaded again.
    let old_updated: std::collections::HashMap<u64, String> = previous
        .and_then(|p| std::fs::read_to_string(p.join("pulls/index.json")).ok())
        .and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|e| Some((e["number"].as_u64()?, e["updated_at"].as_str()?.to_string())))
        .collect();
    let mut reused = 0usize;
    let mut to_fetch = Vec::new();
    for (i, pr) in list.iter().enumerate() {
        if i % 50 == 0 {
            report(
                &key,
                3,
                4,
                &format!("Checking {word} against the last backup"),
                Some(i as f32 / list.len().max(1) as f32),
                format!("{i} / {}", list.len()),
            );
        }
        let number = pr[number_key]
            .as_u64()
            .context("pull request without a number")?;
        let same = pr["updated_at"]
            .as_str()
            .is_some_and(|u| old_updated.get(&number).map(String::as_str) == Some(u));
        // A PR saved without its commit list last time (server error) is
        // fetched again so the gap gets filled.
        let old_dir = previous
            .map(|p| p.join("pulls").join(number.to_string()))
            .filter(|d| {
                std::fs::read_to_string(d.join("commits.json"))
                    .map(|t| t.trim() != "[]")
                    .unwrap_or(remote.kind == ForgeKind::GitLab)
            });
        if same
            && let Some(old_dir) = old_dir.filter(|d| d.is_dir())
            && crate::incremental::link_or_copy_dir(&old_dir, &pulls_dir.join(number.to_string()))
                .is_ok()
        {
            reused += 1;
        } else {
            to_fetch.push(number);
        }
    }
    if reused > 0 {
        crate::say!(
            "[{repo}] {reused} {word} unchanged (copied from the last backup), {} to download",
            to_fetch.len()
        );
    } else {
        crate::say!("[{repo}] saving {} {word}", list.len());
    }
    let total = to_fetch.len();

    // The client caps requests in flight; this just keeps a bounded number
    // of PRs open at once.
    let sem = Arc::new(Semaphore::new(api.parallel() * 2));
    let mut set = JoinSet::new();
    for number in to_fetch {
        let api = api.clone();
        let base = base.clone();
        let kind = remote.kind;
        let pr_dir = pulls_dir.join(number.to_string());
        let sem = sem.clone();
        let mirror = mirror.to_path_buf();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await;
            match kind {
                ForgeKind::GitLab => save_merge_request(&api, &base, number, &pr_dir).await,
                _ => save_pull(&api, kind, &base, number, &pr_dir, &mirror).await,
            }
        });
    }
    let mut done = 0;
    while let Some(res) = set.join_next().await {
        warnings.extend(res??);
        done += 1;
        report(
            &key,
            3,
            4,
            &format!("Saving {word}"),
            Some(done as f32 / total.max(1) as f32),
            if reused > 0 {
                format!("{done} / {total} changed ({reused} unchanged)")
            } else {
                format!("{done} / {total}")
            },
        );
        if done % 25 == 0 {
            crate::say!("[{repo}]   {done}/{total} {word} saved");
        }
    }
    let index: Vec<Value> = list.iter().map(|pr| index_entry(remote.kind, pr)).collect();
    write_json(&pulls_dir.join("index.json"), &Value::Array(index)).await?;
    Ok(list.len())
}

/// One line of `pulls/index.json`, the same shape for every host.
fn index_entry(kind: ForgeKind, pr: &Value) -> Value {
    if kind == ForgeKind::GitLab {
        let state = match pr["state"].as_str() {
            Some("opened") => "open",
            _ => "closed",
        };
        return json!({
            "number": pr["iid"],
            "title": pr["title"],
            "state": state,
            "merged_at": pr["merged_at"],
            "draft": pr["draft"].as_bool().or(pr["work_in_progress"].as_bool()),
            "user": pr["author"]["username"],
            "base": pr["target_branch"],
            "head": pr["source_branch"],
            "head_sha": pr["sha"],
            "created_at": pr["created_at"],
            "updated_at": pr["updated_at"],
        });
    }
    json!({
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
        "updated_at": pr["updated_at"],
    })
}

/// Saves one pull request (GitHub or Gitea/Forgejo): details, comments,
/// reviews, commits and diff.
async fn save_pull(
    api: &GitHub,
    kind: ForgeKind,
    base: &str,
    n: u64,
    dir: &Path,
    mirror: &Path,
) -> Result<Vec<String>> {
    tokio::fs::create_dir_all(dir).await?;
    let mut warnings = Vec::new();
    let pull = api.get_json(&format!("{base}/pulls/{n}")).await?;
    // Both GitHub and Gitea report the comment counts on the PR itself, which
    // saves a request per PR when there are none (big repos have thousands).
    let none = |key: &str| pull[key].as_u64() == Some(0);
    // The rest is independent: ask for it all at once (the client still caps
    // how many requests are in flight).
    let comments_fut = async {
        if none("comments") {
            Ok(Vec::new())
        } else {
            api.get_all(&format!("{base}/issues/{n}/comments")).await
        }
    };
    let reviews_fut = async {
        let reviews = api.get_all(&format!("{base}/pulls/{n}/reviews")).await?;
        let review_comments = if none("review_comments") {
            Vec::new()
        } else if kind == ForgeKind::Gitea {
            // Gitea lists inline comments per review.
            let mut all = Vec::new();
            for r in &reviews {
                if r["comments_count"].as_u64() == Some(0) {
                    continue;
                }
                if let Some(id) = r["id"].as_u64() {
                    all.extend(
                        api.get_all(&format!("{base}/pulls/{n}/reviews/{id}/comments"))
                            .await?,
                    );
                }
            }
            all
        } else {
            api.get_all(&format!("{base}/pulls/{n}/comments")).await?
        };
        anyhow::Ok((reviews, review_comments))
    };
    let commits_path = if kind == ForgeKind::Gitea {
        format!("{base}/pulls/{n}/commits?verification=false&files=false")
    } else {
        format!("{base}/pulls/{n}/commits")
    };
    let diff_fut = async {
        if kind == ForgeKind::Gitea {
            api.get_text(&format!("{base}/pulls/{n}.diff"), "text/plain")
                .await
        } else {
            api.get_text(&format!("{base}/pulls/{n}"), "application/vnd.github.diff")
                .await
        }
    };
    let (comments, reviews, commits_res, diff) = tokio::join!(
        comments_fut,
        reviews_fut,
        api.get_all(&commits_path),
        diff_fut
    );
    let comments = comments?;
    let (reviews, review_comments) = reviews?;
    let commits = match commits_res {
        Ok(c) => c,
        Err(e) => {
            // The server already retried a few times. Rebuild the list from the
            // PR's commits in the history instead; full error only in the log.
            crate::warn_line!("PR #{n}: commit list failed: {e:#}");
            match local_pr_commits(mirror, n, &pull).await {
                Ok(c) => {
                    warnings.push(format!(
                        "PR #{n}: server error ({}) listing commits, rebuilt from the history",
                        short_error(&e)
                    ));
                    c
                }
                Err(e2) => {
                    crate::warn_line!("PR #{n}: rebuilding the commit list failed: {e2:#}");
                    warnings.push(format!(
                        "PR #{n}: server error ({}) listing commits; its code is in the bundle",
                        short_error(&e)
                    ));
                    Vec::new()
                }
            }
        }
    };
    match diff {
        Ok(diff) => tokio::fs::write(dir.join("diff.patch"), diff).await?,
        // GitHub refuses diffs over 20,000 lines or 300 files. Save the per-file
        // list instead; the full code is still in the bundle under refs/pull/N/head.
        Err(e)
            if kind == ForgeKind::GitHub
                && crate::github::is_status(&e, reqwest::StatusCode::NOT_ACCEPTABLE) =>
        {
            let files = api.get_all(&format!("{base}/pulls/{n}/files")).await?;
            write_json(&dir.join("files.json"), &Value::Array(files)).await?;
            warnings.push(format!(
                "PR #{n}: diff too large for GitHub to send; saved files.json instead (code is in the bundle)"
            ));
        }
        Err(e) => {
            crate::warn_line!("PR #{n}: diff failed: {e:#}");
            match local_pr_diff(mirror, n, &pull).await {
                Ok(d) => {
                    tokio::fs::write(dir.join("diff.patch"), d).await?;
                    warnings.push(format!(
                        "PR #{n}: server error ({}) for the diff, rebuilt from the history",
                        short_error(&e)
                    ));
                }
                Err(_) => warnings.push(format!(
                    "PR #{n}: diff not saved ({}); its code is in the bundle",
                    short_error(&e)
                )),
            }
        }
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

/// The commit a PR starts from: its merge base if the server gave one, else
/// its base commit, else the base branch.
fn pr_base(pull: &Value) -> String {
    pull["merge_base"]
        .as_str()
        .or(pull["base"]["sha"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "refs/heads/{}",
                pull["base"]["ref"].as_str().unwrap_or("main")
            )
        })
}

/// A PR's commits read from the local history (`base..refs/pull/N/head`),
/// in the same shape the API uses (sha, commit.author, commit.message).
async fn local_pr_commits(mirror: &Path, n: u64, pull: &Value) -> Result<Vec<Value>> {
    let range = format!("{}..refs/pull/{n}/head", pr_base(pull));
    let out = git::run(
        &[
            "log",
            "--reverse",
            "--format=%H%x1f%an%x1f%ae%x1f%aI%x1f%cn%x1f%ce%x1f%cI%x1f%B%x1e",
            &range,
        ],
        Some(mirror),
        None,
    )
    .await?;
    Ok(out
        .split('\u{1e}')
        .filter_map(|rec| {
            let f: Vec<&str> = rec.trim_start_matches('\n').splitn(8, '\u{1f}').collect();
            if f.len() < 8 {
                return None;
            }
            Some(json!({
                "sha": f[0],
                "commit": {
                    "author": {"name": f[1], "email": f[2], "date": f[3]},
                    "committer": {"name": f[4], "email": f[5], "date": f[6]},
                    "message": f[7].trim_end(),
                },
                "source": "rebuilt from the git history by gh-backup",
            }))
        })
        .collect())
}

/// A PR's diff from the local history (`git diff base...refs/pull/N/head`).
async fn local_pr_diff(mirror: &Path, n: u64, pull: &Value) -> Result<String> {
    let range = format!("{}...refs/pull/{n}/head", pr_base(pull));
    git::run(&["diff", &range], Some(mirror), None).await
}

/// Saves one GitLab merge request: details, notes (comments), commits and diff.
async fn save_merge_request(api: &GitHub, base: &str, n: u64, dir: &Path) -> Result<Vec<String>> {
    tokio::fs::create_dir_all(dir).await?;
    let mut warnings = Vec::new();
    let mr = api.get_json(&format!("{base}/merge_requests/{n}")).await?;
    let notes = api
        .get_all(&format!(
            "{base}/merge_requests/{n}/notes?sort=asc&order_by=created_at"
        ))
        .await?;
    let commits = match api
        .get_all(&format!("{base}/merge_requests/{n}/commits"))
        .await
    {
        Ok(c) => c,
        Err(e) => {
            warnings.push(format!("MR !{n}: commit list not saved ({e})"));
            Vec::new()
        }
    };
    // raw_diffs is newer (GitLab 17.x); fall back to rebuilding it from /diffs.
    match api
        .get_text(
            &format!("{base}/merge_requests/{n}/raw_diffs"),
            "text/plain",
        )
        .await
    {
        Ok(d) => tokio::fs::write(dir.join("diff.patch"), d).await?,
        Err(_) => match api
            .get_all(&format!("{base}/merge_requests/{n}/diffs"))
            .await
        {
            Ok(files) => {
                let mut patch = String::new();
                for f in &files {
                    let old = f["old_path"].as_str().unwrap_or("");
                    let new = f["new_path"].as_str().unwrap_or("");
                    patch.push_str(&format!(
                        "diff --git a/{old} b/{new}\n--- a/{old}\n+++ b/{new}\n"
                    ));
                    patch.push_str(f["diff"].as_str().unwrap_or(""));
                    if !patch.ends_with('\n') {
                        patch.push('\n');
                    }
                }
                tokio::fs::write(dir.join("diff.patch"), patch).await?;
            }
            Err(e) => warnings.push(format!("MR !{n}: diff not saved ({e})")),
        },
    }
    write_json(&dir.join("merge_request.json"), &mr).await?;
    write_json(&dir.join("notes.json"), &Value::Array(notes.clone())).await?;
    write_json(&dir.join("commits.json"), &Value::Array(commits)).await?;

    // Same readable view as GitHub PRs: map GitLab names onto GitHub's.
    let user = |v: &Value| json!({ "login": v["username"] });
    let pull = json!({
        "number": mr["iid"],
        "title": mr["title"],
        "user": user(&mr["author"]),
        "state": if mr["state"] == "opened" { "open" } else { "closed" },
        "merged_at": mr["merged_at"],
        "head": { "label": mr["source_branch"] },
        "base": { "ref": mr["target_branch"] },
        "created_at": mr["created_at"],
        "html_url": mr["web_url"],
        "body": mr["description"],
    });
    let mut comments = Vec::new();
    let mut review_comments = Vec::new();
    for note in notes.iter().filter(|n| n["system"] != true) {
        if note["position"].is_object() {
            review_comments.push(json!({
                "user": user(&note["author"]),
                "path": note["position"]["new_path"],
                "line": note["position"]["new_line"],
                "original_line": note["position"]["old_line"],
                "created_at": note["created_at"],
                "body": note["body"],
            }));
        } else {
            comments.push(json!({
                "user": user(&note["author"]),
                "created_at": note["created_at"],
                "body": note["body"],
            }));
        }
    }
    let md = conversation_markdown(&pull, &comments, &[], &review_comments);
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
        if s(&r["state"]).eq_ignore_ascii_case("pending")
            || s(&r["state"]).eq_ignore_ascii_case("request_review")
        {
            continue;
        }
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
        // GitHub: line/original_line. Gitea/Forgejo: position/original_position.
        let line = c["line"]
            .as_u64()
            .or(c["original_line"].as_u64())
            .or(c["position"].as_u64().filter(|&p| p > 0))
            .or(c["original_position"].as_u64().filter(|&p| p > 0))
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

fn restore_readme(repo: &RepoRef, kind: ForgeKind, default_branch: &str) -> String {
    let source = repo.web_url();
    let host = kind.label();
    let prs = if kind == ForgeKind::Plain {
        "This host has no pull request API, so only the git history is saved.".to_string()
    } else {
        format!("Pull requests were saved through the {host} API.")
    };
    format!(
        r#"# Backup of {repo}

This folder is a complete backup of {source} ({host}). {prs}

| File | What it holds |
|---|---|
| `repo.git/` | The git history: every branch, every tag and the head commit of every pull request. A normal (bare) git repository. |
| `repo.json` | Repository settings and description as the server reported them. |
| `pulls/index.json` | One line per pull request (merge request on GitLab). |
| `pulls/<number>/` | `pull.json` (details; `merge_request.json` on GitLab), comments, reviews, `commits.json`, `diff.patch`, and `conversation.md` (readable view). |
| `releases/<tag>/` | `release.json` (title, notes, flags) and `assets/` with every file attached to the release. |
| `manifest.json` | When the backup was made and what it contains. |

## Restore with gh-backup (easiest)

1. Create a new, empty repository on GitHub, Gitea, Forgejo, GitLab or any git host. Do not add a README.
2. Run:

```
gh-backup restore "<this folder>" --to https://HOST/NEW_OWNER/NEW_REPO
```

That pushes all branches and tags. On GitHub, Gitea and Forgejo it also
recreates the releases with their files (skip with `--no-releases`) and copies
the description. Add `--pr-branches` to also push each pull request's code as
a branch named `pr/<number>`, and `--recreate-prs` to reopen the open pull
requests (GitHub, Gitea and Forgejo) with their original description and
conversation. Put a token that can write to the new repo in the config
(`[github] token`, or `[hosts."HOST"] token` for other hosts).

## Restore with plain git (no gh-backup needed)

```
cd repo.git
git push https://HOST/NEW_OWNER/NEW_REPO.git 'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*'
# optional: pull request code as branches pr/<number>
git push https://HOST/NEW_OWNER/NEW_REPO.git 'refs/pull/*/head:refs/heads/pr/*'
# (for a GitLab backup: 'refs/merge-requests/*/head:refs/heads/pr/*')
```

Do not use `git push --mirror`: most hosts reject the pull request refs.

To get a normal working copy instead: `git clone repo.git my-checkout`
(checks out `{default_branch}`).

To have the history as one file (to copy or send somewhere):
`gh-backup export "<this folder>"`, or "Export as one file" in the desktop app.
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
    if v["format"] != "gh-backup/1" && v["format"] != "gh-backup/2" {
        bail!("unknown backup format in {}", p.display());
    }
    Ok(v)
}
