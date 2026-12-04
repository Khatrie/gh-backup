//! Incremental backups: work out whether anything changed since the last
//! backup, and reuse what didn't change instead of downloading it again.
//!
//! - Before anything is downloaded, a cheap "survey" reads the remote refs
//!   (`git ls-remote`), the pull request list (with each one's `updated_at`),
//!   the release list and the repo description. Its fingerprint is saved in
//!   the manifest; if the next survey gives the same fingerprint, the backup is
//!   current and nothing is downloaded.
//! - Otherwise the git history starts from the previous bundle and only new
//!   commits are fetched; pull requests whose `updated_at` didn't change and
//!   release files with the same id and size are copied (hard-linked when
//!   possible) from the previous backup.

use crate::forge::{ForgeKind, Remote};
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;

/// What the host says right now, read before deciding whether to back up.
pub struct Survey {
    pub meta: Value,
    /// Sorted `sha ref` lines of the refs that go into the bundle.
    pub refs: Vec<String>,
    pub pulls: Vec<Value>,
    pub releases: Vec<Value>,
}

/// Does a ref go into the bundle?
pub fn bundled_ref(name: &str) -> bool {
    name.starts_with("refs/heads/")
        || name.starts_with("refs/tags/")
        || (name.starts_with("refs/pull/") && name.ends_with("/head"))
        || (name.starts_with("refs/merge-requests/") && name.ends_with("/head"))
}

pub async fn survey(remote: &Remote) -> Result<Survey> {
    let repo = &remote.repo;
    let key = repo.key();
    let steps = crate::backup::steps_for(remote);
    let say = |phase: &str, frac: Option<f32>, detail: String| {
        crate::backup::report(&key, 1, steps, phase, frac, detail)
    };
    say("Checking for changes", None, "repository details".into());
    let meta = match &remote.api {
        Some(api) => {
            crate::say!("[{repo}] reading repository details");
            api.get_json(&remote.repo_path())
                .await
                .context("could not read repository details")?
        }
        None => serde_json::json!({ "clone_url": repo.clone_url(), "web_url": repo.web_url() }),
    };
    crate::say!("[{repo}] reading branches and tags");
    say("Checking for changes", None, "branches and tags".into());
    let out = crate::git::run(
        &["ls-remote", &repo.clone_url()],
        None,
        remote.git_auth.as_ref(),
    )
    .await
    .context("could not list the repo's branches and tags")?;
    let mut refs: Vec<String> = out
        .lines()
        .filter_map(|l| {
            let (sha, name) = l.split_once('\t')?;
            bundled_ref(name).then(|| format!("{sha} {name}"))
        })
        .collect();
    refs.sort();

    let (pulls, releases) = match &remote.api {
        Some(api) => {
            let word = remote.kind.pr_word();
            crate::say!("[{repo}] listing {word}");
            let base = remote.repo_path();
            let list_path = match remote.kind {
                ForgeKind::GitLab => {
                    format!("{base}/merge_requests?state=all&order_by=created_at&sort=asc")
                }
                ForgeKind::Gitea => format!("{base}/pulls?state=all&sort=oldest"),
                _ => format!("{base}/pulls?state=all&sort=created&direction=asc"),
            };
            let pulls = api
                .get_all_with_progress(&list_path, &mut |page, last, items| {
                    let frac = last.map(|l| page as f32 / l.max(1) as f32);
                    say(
                        "Checking for changes",
                        frac,
                        match last {
                            Some(l) => format!("{word}: page {page} of {l} ({items} so far)"),
                            None => format!("{word}: {items} so far"),
                        },
                    );
                })
                .await
                .with_context(|| format!("could not list {word}"))?;
            say("Checking for changes", Some(1.0), "releases".into());
            let releases = api
                .get_all(&format!("{base}/releases"))
                .await
                .context("could not list releases")?;
            (pulls, releases)
        }
        None => (Vec::new(), Vec::new()),
    };
    Ok(Survey {
        meta,
        refs,
        pulls,
        releases,
    })
}

impl Survey {
    /// A short, stable hash of everything a backup would contain. Equal
    /// fingerprints mean the backup on disk is still current.
    pub fn fingerprint(&self, kind: ForgeKind) -> String {
        let mut h = Fnv::new();
        h.add("gh-backup fingerprint v1");
        for r in &self.refs {
            h.add(r);
        }
        let m = &self.meta;
        for k in [
            "description",
            "default_branch",
            "homepage",
            "website",
            "topics",
        ] {
            h.add(&m[k].to_string());
        }
        let num = if kind == ForgeKind::GitLab {
            "iid"
        } else {
            "number"
        };
        for p in &self.pulls {
            h.add(&format!("pr {} {} {}", p[num], p["updated_at"], p["state"]));
        }
        for r in &self.releases {
            h.add(&format!(
                "rel {} {} {} {} {} {} {}",
                r["id"],
                r["tag_name"],
                r["name"],
                r["body"],
                r["description"],
                r["draft"],
                r["prerelease"]
            ));
            let assets = r["assets"]
                .as_array()
                .or(r["assets"]["links"].as_array())
                .cloned()
                .unwrap_or_default();
            for a in assets {
                h.add(&format!(
                    "asset {} {} {} {} {}",
                    a["id"], a["name"], a["size"], a["updated_at"], a["url"]
                ));
            }
        }
        format!("{:016x}", h.0)
    }
}

/// FNV-1a 64: stable across program versions and platforms, unlike std's hasher.
struct Fnv(u64);
impl Fnv {
    fn new() -> Self {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
    fn add(&mut self, s: &str) {
        for b in s.bytes().chain(std::iter::once(0u8)) {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

/// Puts a copy of `src` at `dst`: a hard link when possible (instant, no
/// extra disk space), else a real copy.
pub fn link_or_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    std::fs::copy(src, dst).map(|_| ())
}

/// `link_or_copy` for a whole folder.
pub fn link_or_copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            link_or_copy_dir(&e.path(), &to)?;
        } else {
            link_or_copy(&e.path(), &to)?;
        }
    }
    Ok(())
}
