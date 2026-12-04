//! `gh-backup.toml` config file.

use crate::repo_ref::RepoRef;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    /// Where backups go. Default: a `backups` folder next to the program.
    pub backup_dir: Option<PathBuf>,
    #[serde(default)]
    pub github: GitHubConfig,
    #[serde(default)]
    pub repos: Vec<RepoEntry>,
    #[serde(default)]
    pub discord: crate::discord::DiscordConfig,
    #[serde(default)]
    pub monitor: crate::monitor::MonitorConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GitHubConfig {
    pub token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoEntry {
    pub url: String,
    /// Frozen repos are still checked (and alert on Discord if they go down),
    /// but are never backed up, so their current backup stays exactly as it is.
    #[serde(default)]
    pub frozen: bool,
}

/// Folder holding the running executable.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Config path: the one given, else `gh-backup.toml` in the current folder,
/// else next to the program.
pub fn resolve_path(given: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = given {
        return Some(p.to_path_buf());
    }
    [
        PathBuf::from("gh-backup.toml"),
        exe_dir().join("gh-backup.toml"),
    ]
    .into_iter()
    .find(|p| p.exists())
}

/// Where to save config changes: the existing config file, else a new
/// `gh-backup.toml` next to the program.
pub fn write_path(given: Option<&Path>) -> PathBuf {
    resolve_path(given).unwrap_or_else(|| exe_dir().join("gh-backup.toml"))
}

pub fn load(given: Option<&Path>) -> Result<(Config, Option<PathBuf>)> {
    match resolve_path(given) {
        Some(p) => {
            let text = std::fs::read_to_string(&p)
                .with_context(|| format!("could not read {}", p.display()))?;
            let cfg: Config =
                toml::from_str(&text).with_context(|| format!("{} is not valid", p.display()))?;
            Ok((cfg, Some(p)))
        }
        None => Ok((Config::default(), None)),
    }
}

impl Config {
    /// Backup folder: `--out` wins, then the config value (relative to the config
    /// file), then `<program folder>/backups`.
    pub fn backup_dir(&self, cli_out: Option<&Path>, config_path: Option<&Path>) -> PathBuf {
        if let Some(o) = cli_out {
            return o.to_path_buf();
        }
        if let Some(d) = &self.backup_dir {
            if d.is_relative()
                && let Some(base) = config_path.and_then(Path::parent)
            {
                return base.join(d);
            }
            return d.clone();
        }
        exe_dir().join("backups")
    }

    /// GITHUB_TOKEN env wins over the config file.
    pub fn github_token(&self) -> Option<String> {
        std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| self.github.token.clone().filter(|t| !t.trim().is_empty()))
    }
}

// ---------------------------------------------------------------------------
// Editing the config file in place (keeps the user's comments and layout).

const NEW_FILE_HEADER: &str =
    "# gh-backup configuration. See gh-backup.example.toml for every option.\n";

fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => NEW_FILE_HEADER.to_string(),
        Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
    };
    text.parse()
        .with_context(|| format!("{} is not valid", path.display()))
}

fn write_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string())?;
    std::fs::rename(&tmp, path).with_context(|| format!("could not write {}", path.display()))
}

fn repos_table(doc: &mut toml_edit::DocumentMut) -> Result<&mut toml_edit::ArrayOfTables> {
    if !doc.contains_key("repos") {
        doc.insert(
            "repos",
            toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()),
        );
    }
    doc["repos"]
        .as_array_of_tables_mut()
        .ok_or_else(|| anyhow::anyhow!("`repos` in the config must be a list of [[repos]] tables"))
}

fn same_repo(table: &toml_edit::Table, repo: &RepoRef) -> bool {
    table
        .get("url")
        .and_then(|v| v.as_str())
        .and_then(|u| RepoRef::parse(u).ok())
        .is_some_and(|r| r.key() == repo.key())
}

/// Adds a repo to the config file (creating the file if needed). Fails if it
/// is already listed. Returns the parsed repo.
pub fn add_repo(path: &Path, url: &str) -> Result<RepoRef> {
    let repo = RepoRef::parse(url)?;
    let mut doc = read_doc(path)?;
    let repos = repos_table(&mut doc)?;
    if repos.iter().any(|t| same_repo(t, &repo)) {
        anyhow::bail!("{repo} is already in the list");
    }
    let mut t = toml_edit::Table::new();
    t.insert(
        "url",
        toml_edit::value(format!("https://github.com/{repo}")),
    );
    repos.push(t);
    write_doc(path, &doc)?;
    Ok(repo)
}

/// Removes a repo from the config file. Backups on disk are not touched.
/// Returns false if it wasn't listed.
pub fn remove_repo(path: &Path, repo: &RepoRef) -> Result<bool> {
    let mut doc = read_doc(path)?;
    let repos = repos_table(&mut doc)?;
    let before = repos.len();
    repos.retain(|t| !same_repo(t, repo));
    let removed = repos.len() != before;
    if removed {
        write_doc(path, &doc)?;
    }
    Ok(removed)
}

/// Freezes or unfreezes a repo in the config file.
pub fn set_frozen(path: &Path, repo: &RepoRef, frozen: bool) -> Result<()> {
    let mut doc = read_doc(path)?;
    let repos = repos_table(&mut doc)?;
    let t = repos
        .iter_mut()
        .find(|t| same_repo(t, repo))
        .ok_or_else(|| anyhow::anyhow!("{repo} is not in the config"))?;
    if frozen {
        t.insert("frozen", toml_edit::value(true));
    } else {
        t.remove("frozen");
    }
    write_doc(path, &doc)
}
