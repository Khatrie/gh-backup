//! Releases: save each release's details and downloadable files, and recreate
//! them on a new GitHub, Gitea or Forgejo repo.

use crate::forge::{ForgeKind, Remote};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct Saved {
    pub releases: usize,
    pub assets: usize,
    pub bytes: u64,
}

/// Folder name for a release: its tag, made safe for file systems. Drafts
/// without a tag use their id.
pub fn folder_name(release: &Value) -> String {
    let tag = release["tag_name"].as_str().unwrap_or("");
    let safe: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_matches('.').to_string();
    if safe.is_empty() {
        format!("untagged-{}", release["id"])
    } else {
        safe
    }
}

fn safe_file_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"/\:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim_matches(['.', ' ']).to_string();
    if s.is_empty() { "asset".into() } else { s }
}

/// Saves every release into `dir/releases/<tag>/` with `release.json` and its
/// files under `assets/`. `releases/index.json` lists them all.
pub async fn save_releases(remote: &Remote, dir: &Path) -> Result<Saved> {
    let Some(gh) = &remote.api else {
        anyhow::bail!("no API for {}", remote.repo);
    };
    let list = gh
        .get_all(&format!("{}/releases", remote.repo_path()))
        .await
        .context("could not list releases")?;
    save_release_list(remote, &list, None, dir).await
}

/// Like [`save_releases`] with the list already read. Files whose release
/// and size match the `previous` backup are copied from it, not downloaded.
pub async fn save_release_list(
    remote: &Remote,
    list: &[Value],
    previous: Option<&Path>,
    dir: &Path,
) -> Result<Saved> {
    let repo = &remote.repo;
    let Some(gh) = &remote.api else {
        anyhow::bail!("no API for {repo}");
    };
    let list: Vec<Value> = list.iter().map(|r| normalize(remote.kind, r)).collect();
    // The previous backup's releases by tag: (folder, release.json).
    let old: std::collections::HashMap<String, (std::path::PathBuf, Value)> = previous
        .and_then(|p| {
            let text = std::fs::read_to_string(p.join("releases/index.json")).ok()?;
            let index: Vec<Value> = serde_json::from_str(&text).ok()?;
            Some(
                index
                    .iter()
                    .filter_map(|e| {
                        let folder = p.join("releases").join(e["folder"].as_str()?);
                        let rel: Value = serde_json::from_str(
                            &std::fs::read_to_string(folder.join("release.json")).ok()?,
                        )
                        .ok()?;
                        Some((e["tag_name"].as_str()?.to_string(), (folder, rel)))
                    })
                    .collect(),
            )
        })
        .unwrap_or_default();
    let mut reused_files = 0usize;
    let root = dir.join("releases");
    tokio::fs::create_dir_all(&root).await?;
    let mut saved = Saved {
        releases: list.len(),
        assets: 0,
        bytes: 0,
    };
    // Progress across all files: by bytes when sizes are known, else by count.
    let key = repo.key();
    let total_files: usize = list
        .iter()
        .map(|r| r["assets"].as_array().map_or(0, |a| a.len()))
        .sum();
    let total_bytes: u64 = list
        .iter()
        .flat_map(|r| r["assets"].as_array().cloned().unwrap_or_default())
        .filter_map(|a| a["size"].as_u64())
        .sum();
    let started = std::time::Instant::now();
    let mut bytes_before = 0u64;
    let mut file_no = 0usize;
    crate::backup::report(
        &key,
        4,
        4,
        "Saving releases",
        if total_files == 0 {
            Some(1.0)
        } else {
            Some(0.0)
        },
        String::new(),
    );
    let mut index = Vec::new();
    let mut used = std::collections::HashSet::new();
    for rel in &list {
        let mut folder = folder_name(rel);
        if !used.insert(folder.to_lowercase()) {
            folder = format!("{folder}-{}", rel["id"]);
            used.insert(folder.to_lowercase());
        }
        let rdir = root.join(&folder);
        let adir = rdir.join("assets");
        tokio::fs::create_dir_all(&adir).await?;
        tokio::fs::write(
            rdir.join("release.json"),
            serde_json::to_string_pretty(rel)?,
        )
        .await?;
        let assets = rel["assets"].as_array().cloned().unwrap_or_default();
        if !assets.is_empty() {
            crate::say!(
                "[{repo}]   release {}: downloading {} files",
                rel["tag_name"].as_str().unwrap_or("?"),
                assets.len()
            );
        }
        let old_rel = rel["tag_name"].as_str().and_then(|t| old.get(t));
        for a in &assets {
            let name = safe_file_name(a["name"].as_str().unwrap_or("asset"));
            // Same file as last time? (same name and id, and same size or link)
            if let Some((old_folder, old_json)) = old_rel {
                let old_file = old_folder.join("assets").join(&name);
                let same = old_json["assets"].as_array().is_some_and(|olds| {
                    olds.iter().any(|o| {
                        o["name"] == a["name"]
                            && o["id"] == a["id"]
                            && o["size"] == a["size"]
                            && o["url"] == a["url"]
                            && o["updated_at"] == a["updated_at"]
                    })
                });
                let size_ok = std::fs::metadata(&old_file)
                    .is_ok_and(|m| a["size"].as_u64().is_none_or(|s| s == m.len()));
                if same
                    && size_ok
                    && crate::incremental::link_or_copy(&old_file, &adir.join(&name)).is_ok()
                {
                    let n = std::fs::metadata(&old_file).map(|m| m.len()).unwrap_or(0);
                    file_no += 1;
                    reused_files += 1;
                    saved.assets += 1;
                    saved.bytes += n;
                    bytes_before += n;
                    continue;
                }
            }
            // GitHub: API url (needs the octet-stream Accept). Gitea/Forgejo:
            // browser_download_url. GitLab links: direct_asset_url or url.
            let url = a["url"]
                .as_str()
                .filter(|_| remote.kind == ForgeKind::GitHub)
                .or(a["browser_download_url"].as_str())
                .or(a["direct_asset_url"].as_str())
                .or(a["url"].as_str())
                .context("release asset without url")?;
            file_no += 1;
            let label = format!("Downloading release files ({file_no} of {total_files})");
            let n = gh
                .download_with_progress(url, &adir.join(&name), &mut |got, size| {
                    let so_far = bytes_before + got;
                    let secs = started.elapsed().as_secs_f64().max(0.5);
                    let speed = crate::log::human_bytes((so_far as f64 / secs) as u64);
                    let (frac, detail) = if total_bytes > 0 {
                        (
                            so_far as f32 / total_bytes as f32,
                            format!(
                                "{} / {}, {speed}/s",
                                crate::log::human_bytes(so_far),
                                crate::log::human_bytes(total_bytes)
                            ),
                        )
                    } else {
                        let within = size.map_or(0.0, |s| got as f32 / s.max(1) as f32);
                        (
                            (file_no as f32 - 1.0 + within) / total_files.max(1) as f32,
                            format!("{}, {speed}/s", crate::log::human_bytes(so_far)),
                        )
                    };
                    crate::backup::report(&key, 4, 4, &label, Some(frac.min(1.0)), detail);
                })
                .await
                .with_context(|| format!("could not download release file {name}"))?;
            saved.assets += 1;
            saved.bytes += n;
            bytes_before += n;
        }
        index.push(json!({
            "folder": folder,
            "tag_name": rel["tag_name"],
            "name": rel["name"],
            "draft": rel["draft"],
            "prerelease": rel["prerelease"],
            "published_at": rel["published_at"],
            "assets": assets.iter().map(|a| a["name"].clone()).collect::<Vec<_>>(),
        }));
    }
    if reused_files > 0 {
        crate::say!(
            "[{repo}] {reused_files} release files unchanged (copied from the last backup)"
        );
    }
    tokio::fs::write(
        root.join("index.json"),
        serde_json::to_string_pretty(&Value::Array(index))?,
    )
    .await?;
    Ok(saved)
}

/// Gives a GitLab release the GitHub field names the rest of the code uses
/// (the original fields are kept too). GitHub and Gitea already match.
fn normalize(kind: ForgeKind, r: &Value) -> Value {
    if kind != ForgeKind::GitLab {
        return r.clone();
    }
    let mut v = r.clone();
    v["body"] = r["description"].clone();
    v["target_commitish"] = r["commit"]["id"].clone();
    v["draft"] = json!(false);
    v["prerelease"] = json!(r["upcoming_release"].as_bool().unwrap_or(false));
    v["published_at"] = r["released_at"].clone();
    // Source archives are generated from the tag, so only links are files.
    v["assets"] = r["assets"]["links"].clone();
    v
}

/// Recreates the backed-up releases (oldest first) with their files on `target`
/// (GitHub, Gitea or Forgejo). Tags must already be pushed. Releases whose tag
/// already has a release are skipped.
pub async fn restore_releases(target: &Remote, backup_dir: &Path) -> Result<()> {
    let Some(gh) = &target.api else {
        anyhow::bail!("no API for {}", target.repo);
    };
    if !matches!(target.kind, ForgeKind::GitHub | ForgeKind::Gitea) {
        crate::say!(
            "note: releases can only be recreated on GitHub, Gitea and Forgejo; their files are in {}",
            backup_dir.join("releases").display()
        );
        return Ok(());
    }
    let is_gitea = target.kind == ForgeKind::Gitea;
    let base = target.repo_path();
    let repo_label = target.repo.to_string();
    let index_path = backup_dir.join("releases/index.json");
    let Ok(text) = std::fs::read_to_string(&index_path) else {
        return Ok(()); // backup made before releases were supported, or none
    };
    let index: Vec<Value> = serde_json::from_str(&text)?;
    if index.is_empty() {
        return Ok(());
    }
    let existing: std::collections::HashSet<String> = gh
        .get_all(&format!("{base}/releases"))
        .await?
        .iter()
        .filter_map(|r| r["tag_name"].as_str().map(String::from))
        .collect();
    crate::say!("Recreating {} releases on {repo_label}", index.len());
    // GitHub lists newest first; create oldest first so ordering looks right.
    for entry in index.iter().rev() {
        let folder = entry["folder"].as_str().unwrap_or_default();
        let rdir = backup_dir.join("releases").join(folder);
        let rel: Value =
            serde_json::from_str(&std::fs::read_to_string(rdir.join("release.json"))?)?;
        let tag = rel["tag_name"].as_str().unwrap_or_default().to_string();
        if existing.contains(&tag) {
            crate::say!("  {tag}: already exists, skipped");
            continue;
        }
        let mut body = json!({
            "tag_name": tag,
            "target_commitish": rel["target_commitish"],
            "name": rel["name"],
            "body": rel["body"],
            "draft": rel["draft"],
            "prerelease": rel["prerelease"],
            // Don't let GitHub move the "Latest" badge around while restoring old ones.
            "make_latest": "false",
        });
        if is_gitea {
            body.as_object_mut().unwrap().remove("make_latest");
            if body["body"].is_null() {
                body["body"] = json!("");
            }
        }
        let created = match gh.post_json(&format!("{base}/releases"), &body).await {
            Ok(v) => v,
            Err(e) => {
                crate::warn_line!("  {tag}: could not recreate: {e}");
                continue;
            }
        };
        let upload_base = created["upload_url"].as_str().unwrap_or_default();
        let upload_base = upload_base
            .split('{')
            .next()
            .unwrap_or_default()
            .to_string();
        let mut files: Vec<PathBuf> = std::fs::read_dir(rdir.join("assets"))
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file())
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        for f in files {
            let name = f.file_name().unwrap().to_string_lossy().to_string();
            let bytes = tokio::fs::read(&f).await?;
            let res = if is_gitea {
                let url = format!(
                    "{base}/releases/{}/assets?name={}",
                    created["id"],
                    url_encode(&name)
                );
                gh.upload_form(&url, "attachment", &name, bytes).await
            } else {
                let url = format!("{upload_base}?name={}", url_encode(&name));
                gh.upload(&url, bytes, "application/octet-stream").await
            };
            match res {
                Ok(_) => {}
                Err(e) => crate::warn_line!("  {tag}: could not upload {name}: {e}"),
            }
        }
        crate::say!("  {tag} -> {}", created["html_url"].as_str().unwrap_or("?"));
    }
    // Mark the release that was "Latest" on the original repo (GitHub only;
    // Gitea shows the newest one as latest by itself).
    if is_gitea {
        return Ok(());
    }
    if let Some(latest) = index
        .iter()
        .find(|r| r["draft"] != true && r["prerelease"] != true)
    {
        let tag = latest["tag_name"].as_str().unwrap_or_default();
        if let Ok(rel) = gh
            .get_json(&format!("{base}/releases/tags/{}", url_encode(tag)))
            .await
        {
            let _ = gh
                .patch_json(
                    &format!("{base}/releases/{}", rel["id"]),
                    &json!({ "make_latest": "true" }),
                )
                .await;
        }
    }
    Ok(())
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_are_safe() {
        assert_eq!(
            folder_name(&json!({"tag_name": "v1.2.3", "id": 1})),
            "v1.2.3"
        );
        assert_eq!(
            folder_name(&json!({"tag_name": "release/2024 beta", "id": 1})),
            "release_2024_beta"
        );
        assert_eq!(folder_name(&json!({"tag_name": "", "id": 7})), "untagged-7");
        assert_eq!(
            folder_name(&json!({"tag_name": "..", "id": 8})),
            "untagged-8"
        );
        assert_eq!(safe_file_name("a:b/c.zip"), "a_b_c.zip");
    }
}
