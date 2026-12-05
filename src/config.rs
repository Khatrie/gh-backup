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
    /// `[hosts."git.example.com"]`: tokens and types for git hosts other than github.com.
    #[serde(default)]
    pub hosts: std::collections::BTreeMap<String, HostConfig>,
    #[serde(default)]
    pub repos: Vec<RepoEntry>,
    #[serde(default)]
    pub discord: crate::discord::DiscordConfig,
    #[serde(default)]
    pub monitor: crate::monitor::MonitorConfig,
    #[serde(default)]
    pub gui: GuiConfig,
    #[serde(default)]
    pub backup: BackupConfig,
}

/// `[backup]`: how backups download.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BackupConfig {
    /// How many requests to a host run at the same time (1 to 32).
    pub parallel_downloads: usize,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            parallel_downloads: 8,
        }
    }
}

impl BackupConfig {
    pub fn parallel(&self) -> usize {
        self.parallel_downloads.clamp(1, 32)
    }
}

/// `[gui]`: desktop app preferences.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct GuiConfig {
    /// Start "Back up automatically" switched on.
    pub auto_run: bool,
    /// Check every repo's status when the app opens.
    pub check_on_start: bool,
}

impl Default for GuiConfig {
    fn default() -> Self {
        Self {
            auto_run: false,
            check_on_start: true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GitHubConfig {
    pub token: Option<String>,
}

/// One `[hosts."<host>"]` table.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct HostConfig {
    /// Access token for this host's API and git (read access is enough).
    pub token: Option<String>,
    /// `github` (GitHub Enterprise), `gitlab`, `gitea`/`forgejo` or `git`
    /// (plain git, no API). Detected automatically when left out.
    #[serde(rename = "type")]
    pub kind: Option<crate::forge::ForgeKind>,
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

    /// The `[hosts]` entry for a host, matched case-insensitively.
    pub fn host(&self, host: &str) -> Option<&HostConfig> {
        self.hosts
            .iter()
            .find(|(h, _)| h.trim().eq_ignore_ascii_case(host))
            .map(|(_, c)| c)
    }

    /// Token for a repo's host: the GitHub token for github.com, else the
    /// `[hosts."<host>"] token`.
    pub fn token_for(&self, host: &str) -> Option<String> {
        if host == crate::repo_ref::GITHUB {
            return self.github_token();
        }
        self.host(host)
            .and_then(|h| h.token.clone())
            .filter(|t| !t.trim().is_empty())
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
    t.insert("url", toml_edit::value(repo.web_url()));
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

/// Points a listed repo at a new link, keeping its other settings (such as
/// `frozen`). Returns false if `old` isn't listed. Fails if `new` is already
/// listed as a different entry.
pub fn set_repo_url(path: &Path, old: &RepoRef, new: &RepoRef) -> Result<bool> {
    let mut doc = read_doc(path)?;
    let repos = repos_table(&mut doc)?;
    if old.key() != new.key() && repos.iter().any(|t| same_repo(t, new)) {
        anyhow::bail!("{new} is already in the list");
    }
    let Some(t) = repos.iter_mut().find(|t| same_repo(t, old)) else {
        return Ok(false);
    };
    t.insert("url", toml_edit::value(new.web_url()));
    write_doc(path, &doc)?;
    Ok(true)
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

/// The settings the desktop app edits. Empty strings mean "not set".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    pub github_token: String,
    pub discord_bot_token: String,
    pub discord_channel_id: String,
    pub discord_mention: String,
    pub interval_secs: u64,
    pub recheck_delay_secs: u64,
    /// Empty: the default `backups` folder next to the program.
    pub backup_dir: String,
    pub auto_run: bool,
    pub check_on_start: bool,
    /// Requests to a host at the same time.
    pub parallel_downloads: usize,
    /// Other git hosts, in the order shown.
    pub hosts: Vec<HostSetting>,
}

/// One row of "Other git hosts" in the desktop app.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostSetting {
    pub host: String,
    /// None: detect automatically.
    pub kind: Option<crate::forge::ForgeKind>,
    pub token: String,
}

impl Settings {
    /// What the config file currently says (environment variables not applied).
    pub fn from_config(cfg: &Config) -> Self {
        let s = |v: &Option<String>| v.clone().unwrap_or_default();
        Settings {
            github_token: s(&cfg.github.token),
            discord_bot_token: s(&cfg.discord.bot_token),
            discord_channel_id: s(&cfg.discord.channel_id),
            discord_mention: s(&cfg.discord.mention),
            interval_secs: cfg.monitor.interval_secs,
            recheck_delay_secs: cfg.monitor.recheck_delay_secs,
            backup_dir: cfg
                .backup_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            auto_run: cfg.gui.auto_run,
            check_on_start: cfg.gui.check_on_start,
            parallel_downloads: cfg.backup.parallel(),
            hosts: cfg
                .hosts
                .iter()
                .map(|(h, c)| HostSetting {
                    host: h.clone(),
                    kind: c.kind,
                    token: s(&c.token),
                })
                .collect(),
        }
    }
}

/// Writes the settings into the config file (creating it if needed), keeping
/// everything else in it. Empty values are removed from the file.
pub fn save_settings(path: &Path, s: &Settings) -> Result<()> {
    let mut doc = read_doc(path)?;
    fn set(doc: &mut toml_edit::DocumentMut, table: &str, key: &str, value: &str) -> Result<()> {
        let value = value.trim();
        if value.is_empty() && !doc.contains_key(table) {
            return Ok(());
        }
        let t = doc
            .entry(table)
            .or_insert_with(toml_edit::table)
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("`{table}` in the config must be a [{table}] table"))?;
        if value.is_empty() {
            t.remove(key);
        } else {
            t.insert(key, toml_edit::value(value));
        }
        Ok(())
    }
    set(&mut doc, "github", "token", &s.github_token)?;
    set(&mut doc, "discord", "bot_token", &s.discord_bot_token)?;
    set(&mut doc, "discord", "channel_id", &s.discord_channel_id)?;
    set(&mut doc, "discord", "mention", &s.discord_mention)?;
    let dir = s.backup_dir.trim();
    if dir.is_empty() {
        doc.remove("backup_dir");
    } else {
        // Keep it as a top-level key: put it before any [table].
        doc.insert("backup_dir", toml_edit::value(dir));
    }
    let m = doc
        .entry("monitor")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("`monitor` in the config must be a [monitor] table"))?;
    m.insert(
        "interval_secs",
        toml_edit::value(s.interval_secs.max(60) as i64),
    );
    m.insert(
        "recheck_delay_secs",
        toml_edit::value(s.recheck_delay_secs as i64),
    );
    let g = doc
        .entry("gui")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("`gui` in the config must be a [gui] table"))?;
    g.insert("auto_run", toml_edit::value(s.auto_run));
    g.insert("check_on_start", toml_edit::value(s.check_on_start));
    let b = doc
        .entry("backup")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("`backup` in the config must be a [backup] table"))?;
    b.insert(
        "parallel_downloads",
        toml_edit::value(s.parallel_downloads.clamp(1, 32) as i64),
    );
    save_hosts(&mut doc, &s.hosts)?;
    write_doc(path, &doc)
}

/// Writes `[hosts."<host>"]` tables: one per row with a host name, removing
/// hosts no longer listed. Rows without a token or type are dropped.
fn save_hosts(doc: &mut toml_edit::DocumentMut, rows: &[HostSetting]) -> Result<()> {
    let rows: Vec<&HostSetting> = rows
        .iter()
        .filter(|r| {
            !host_name(&r.host).is_empty() && (r.kind.is_some() || !r.token.trim().is_empty())
        })
        .collect();
    if rows.is_empty() && !doc.contains_key("hosts") {
        return Ok(());
    }
    let hosts = doc
        .entry("hosts")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("`hosts` in the config must be a [hosts] table"))?;
    hosts.set_implicit(true);
    let keep: Vec<String> = rows.iter().map(|r| host_name(&r.host)).collect();
    let old: Vec<String> = hosts.iter().map(|(k, _)| k.to_string()).collect();
    for k in old {
        if !keep.iter().any(|h| h.eq_ignore_ascii_case(&k)) {
            hosts.remove(&k);
        }
    }
    for r in rows {
        let name = host_name(&r.host);
        let existing = hosts
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&name))
            .map(|(k, _)| k.to_string());
        let key = existing.unwrap_or(name);
        let t = hosts
            .entry(&key)
            .or_insert_with(toml_edit::table)
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("[hosts.\"{key}\"] must be a table"))?;
        let token = r.token.trim();
        if token.is_empty() {
            t.remove("token");
        } else {
            t.insert("token", toml_edit::value(token));
        }
        match r.kind {
            Some(k) => {
                t.insert("type", toml_edit::value(k.as_str()));
            }
            None => {
                t.remove("type");
            }
        }
    }
    if hosts.is_empty() {
        doc.remove("hosts");
    }
    Ok(())
}

/// Accepts `git.example.com` or a pasted link like `https://git.example.com/x`.
pub fn host_name(input: &str) -> String {
    let s = input.trim();
    let s = s.split_once("://").map(|(_, r)| r).unwrap_or(s);
    let s = s.split('/').next().unwrap_or("");
    let s = s.rsplit('@').next().unwrap_or(s);
    s.to_ascii_lowercase()
}
