//! `gh-backup.toml` config file.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Deserialize)]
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

#[derive(Debug, Default, Deserialize)]
pub struct GitHubConfig {
    pub token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RepoEntry {
    pub url: String,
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
