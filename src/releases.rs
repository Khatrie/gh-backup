//! Releases: save each release's details and downloadable files, and recreate
//! them on a new GitHub repo.

use crate::github::GitHub;
use crate::repo_ref::RepoRef;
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
pub async fn save_releases(gh: &GitHub, repo: &RepoRef, dir: &Path) -> Result<Saved> {
    let list = gh
        .get_all(&format!("/repos/{}/{}/releases", repo.owner, repo.name))
        .await
        .context("could not list releases")?;
    let root = dir.join("releases");
    tokio::fs::create_dir_all(&root).await?;
    let mut saved = Saved {
        releases: list.len(),
        assets: 0,
        bytes: 0,
    };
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
            println!(
                "[{repo}]   release {}: downloading {} files",
                rel["tag_name"].as_str().unwrap_or("?"),
                assets.len()
            );
        }
        for a in &assets {
            let name = safe_file_name(a["name"].as_str().unwrap_or("asset"));
            let url = a["url"].as_str().context("release asset without url")?;
            let n = gh
                .download(url, &adir.join(&name))
                .await
                .with_context(|| format!("could not download release file {name}"))?;
            saved.assets += 1;
            saved.bytes += n;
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
    tokio::fs::write(
        root.join("index.json"),
        serde_json::to_string_pretty(&Value::Array(index))?,
    )
    .await?;
    Ok(saved)
}

/// Recreates the backed-up releases (oldest first) with their files on `target`.
/// Tags must already be pushed. Releases whose tag already has a release are skipped.
pub async fn restore_releases(gh: &GitHub, backup_dir: &Path, target: &RepoRef) -> Result<()> {
    let index_path = backup_dir.join("releases/index.json");
    let Ok(text) = std::fs::read_to_string(&index_path) else {
        return Ok(()); // backup made before releases were supported, or none
    };
    let index: Vec<Value> = serde_json::from_str(&text)?;
    if index.is_empty() {
        return Ok(());
    }
    let existing: std::collections::HashSet<String> = gh
        .get_all(&format!("/repos/{}/{}/releases", target.owner, target.name))
        .await?
        .iter()
        .filter_map(|r| r["tag_name"].as_str().map(String::from))
        .collect();
    println!("Recreating {} releases on {target}", index.len());
    // GitHub lists newest first; create oldest first so ordering looks right.
    for entry in index.iter().rev() {
        let folder = entry["folder"].as_str().unwrap_or_default();
        let rdir = backup_dir.join("releases").join(folder);
        let rel: Value =
            serde_json::from_str(&std::fs::read_to_string(rdir.join("release.json"))?)?;
        let tag = rel["tag_name"].as_str().unwrap_or_default().to_string();
        if existing.contains(&tag) {
            println!("  {tag}: already exists, skipped");
            continue;
        }
        let body = json!({
            "tag_name": tag,
            "target_commitish": rel["target_commitish"],
            "name": rel["name"],
            "body": rel["body"],
            "draft": rel["draft"],
            "prerelease": rel["prerelease"],
            // Don't let GitHub move the "Latest" badge around while restoring old ones.
            "make_latest": "false",
        });
        let created = match gh
            .post_json(
                &format!("/repos/{}/{}/releases", target.owner, target.name),
                &body,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("  {tag}: could not recreate: {e}");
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
            let url = format!("{upload_base}?name={}", url_encode(&name));
            match gh.upload(&url, bytes, "application/octet-stream").await {
                Ok(_) => {}
                Err(e) => eprintln!("  {tag}: could not upload {name}: {e}"),
            }
        }
        println!("  {tag} -> {}", created["html_url"].as_str().unwrap_or("?"));
    }
    // Mark the release that was "Latest" on the original repo.
    if let Some(latest) = index
        .iter()
        .find(|r| r["draft"] != true && r["prerelease"] != true)
    {
        let tag = latest["tag_name"].as_str().unwrap_or_default();
        if let Ok(rel) = gh
            .get_json(&format!(
                "/repos/{}/{}/releases/tags/{}",
                target.owner,
                target.name,
                url_encode(tag)
            ))
            .await
        {
            let _ = gh
                .patch_json(
                    &format!(
                        "/repos/{}/{}/releases/{}",
                        target.owner, target.name, rel["id"]
                    ),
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
