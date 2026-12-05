//! Repo health monitor: asks each repo's host (GitHub, GitLab, Gitea/Forgejo
//! API, or plain `git ls-remote`) whether it is still reachable and posts a
//! Discord alert when its status changes. For hosts other than github.com, the
//! whole server going offline also counts as down.
//!
//! Only status *changes* alert (up -> down, down -> up, renamed), so a repo
//! that stays down doesn't spam the channel every run. Last known status is
//! kept in a small JSON state file (gh-backup puts it at
//! `<backup_dir>/monitor-state.json`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::discord::{Alert, DiscordNotifier, Severity};

pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";

/// The `[monitor]` table of gh-backup.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MonitorConfig {
    /// How often `gh-backup daemon` runs a pass. Default: 1 hour.
    pub interval_secs: u64,
    /// When a repo first looks down, wait this long and check again before
    /// alerting, to ride out GitHub blips. 0 disables. Default: 60s.
    pub recheck_delay_secs: u64,
    /// Only for tests; defaults to the real GitHub API.
    pub github_api_base: Option<String>,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            interval_secs: 3600,
            recheck_delay_secs: 60,
            github_api_base: None,
        }
    }
}

/// A repository to watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub repo: crate::repo_ref::RepoRef,
    /// Where the latest local backup lives, if known. Shown in the alert.
    pub backup_path: Option<PathBuf>,
}

impl RepoRef {
    /// A github.com repo.
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self::from_repo(crate::repo_ref::RepoRef::github(
            &owner.into(),
            &name.into(),
        ))
    }
    pub fn from_repo(repo: crate::repo_ref::RepoRef) -> Self {
        Self {
            repo,
            backup_path: None,
        }
    }
    /// `owner/name` on GitHub, `host/owner/name` elsewhere.
    pub fn full_name(&self) -> String {
        self.repo.to_string()
    }
    pub fn key(&self) -> String {
        self.repo.key()
    }
    pub fn html_url(&self) -> String {
        self.repo.web_url()
    }
}

/// What the host said about a repo on one check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepoStatus {
    /// Reachable.
    Up,
    /// 404: deleted, made private, or (if a token is used) the token lost access.
    NotFound,
    /// GitHub blocked access, e.g. a DMCA takedown (HTTP 451) or ToS action.
    Blocked { reason: String },
    /// The API reports `"disabled": true`.
    Disabled,
    /// The host redirected to a different owner/name (renamed or transferred).
    Moved { to: String },
    /// The whole server (not github.com) isn't answering, while the internet
    /// otherwise works: connection refused, timeouts, DNS gone, 502/503/504.
    HostDown { reason: String },
    /// Couldn't tell (rate limit, network error, 5xx). Never alerts and
    /// never overwrites the last known status.
    Unknown { reason: String },
}

impl RepoStatus {
    pub fn is_down(&self) -> bool {
        matches!(
            self,
            RepoStatus::NotFound
                | RepoStatus::Blocked { .. }
                | RepoStatus::Disabled
                | RepoStatus::HostDown { .. }
        )
    }
    /// Safe to run a backup now?
    pub fn is_up(&self) -> bool {
        matches!(self, RepoStatus::Up | RepoStatus::Moved { .. })
    }
    /// One-line, human-readable explanation of this status.
    pub fn describe(&self) -> String {
        match self {
            RepoStatus::Up => "reachable".into(),
            RepoStatus::NotFound => {
                "The host returns 404 Not Found. The repo was deleted, made private, or taken down."
                    .into()
            }
            RepoStatus::Blocked { reason } => {
                format!("The host has blocked access to this repo ({reason}).")
            }
            RepoStatus::Disabled => "The host reports this repo as disabled.".into(),
            RepoStatus::Moved { to } => {
                format!("The host now redirects this repo to {to} (renamed or transferred).")
            }
            RepoStatus::HostDown { reason } => {
                format!(
                    "The server isn't responding ({reason}). The whole site may be down or taken offline."
                )
            }
            RepoStatus::Unknown { reason } => format!("unknown ({reason})"),
        }
    }
}

/// Result of checking one repo during a pass.
#[derive(Debug, Clone)]
pub struct RepoCheck {
    pub repo: RepoRef,
    pub status: RepoStatus,
    /// Some(..) if this pass found a change worth alerting about.
    pub alert: Option<Severity>,
    /// Error posting to Discord, if the alert failed. The change will be
    /// retried on the next pass because the state file isn't updated.
    pub alert_error: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    repos: BTreeMap<String, Entry>,
}

/// Last known status of one repo, as saved in the state file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub status: RepoStatus,
    /// Unix seconds when this status was first seen.
    pub since: u64,
    /// Unix seconds of the last check (including checks that couldn't tell).
    pub last_checked: u64,
    /// Set when the last check couldn't tell (rate limit, network error);
    /// `status` then still holds the last status that was known for sure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Every repo's last known status from the state file, keyed by lowercase
/// `owner/name`. Empty if the file doesn't exist yet.
pub fn known_statuses(state_file: &Path) -> Result<BTreeMap<String, Entry>> {
    Ok(load_state(state_file)?.repos)
}

/// Drops a repo's saved status (after its link changed), so the next check
/// starts fresh instead of alerting about the old link.
pub fn forget(state_file: &Path, key: &str) -> Result<()> {
    let mut state = load_state(state_file)?;
    if state.repos.remove(&key.to_lowercase()).is_some() {
        save_state(state_file, &state)?;
    }
    Ok(())
}

pub struct GitHubChecker {
    http: reqwest::Client,
    api_base: String,
    token: Option<String>,
}

impl GitHubChecker {
    pub fn new(cfg: &MonitorConfig, token: Option<&str>) -> Result<Self> {
        Self::with_base(
            cfg.github_api_base
                .clone()
                .unwrap_or_else(|| DEFAULT_GITHUB_API.to_string()),
            token,
        )
    }

    fn with_base(api_base: String, token: Option<&str>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("gh-backup/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            api_base: api_base.trim_end_matches('/').to_string(),
            token: token.filter(|t| !t.is_empty()).map(str::to_string),
        })
    }

    pub async fn check(&self, repo: &RepoRef) -> RepoStatus {
        let url = format!(
            "{}/repos/{}/{}",
            self.api_base, repo.repo.owner, repo.repo.name
        );
        let mut req = self
            .http
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                return RepoStatus::Unknown {
                    reason: format!("network error: {e}"),
                };
            }
        };
        let status = resp.status().as_u16();
        let rate_left = resp
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let message = body["message"].as_str().unwrap_or("").to_string();
        let block_reason = body["block"]["reason"].as_str().map(str::to_string);
        let path = repo.repo.path();

        match status {
            200 => {
                if body["disabled"].as_bool() == Some(true) {
                    return RepoStatus::Disabled;
                }
                match body["full_name"].as_str() {
                    Some(full) if !full.eq_ignore_ascii_case(&path) => RepoStatus::Moved {
                        to: full.to_string(),
                    },
                    Some(_) => RepoStatus::Up,
                    None => RepoStatus::Unknown {
                        reason: "unexpected response from GitHub".into(),
                    },
                }
            }
            404 => RepoStatus::NotFound,
            451 => RepoStatus::Blocked {
                reason: block_reason
                    .unwrap_or_else(|| "HTTP 451, unavailable for legal reasons".into()),
            },
            403 | 429
                if rate_left.as_deref() == Some("0")
                    || message.to_lowercase().contains("rate limit") =>
            {
                RepoStatus::Unknown {
                    reason: "GitHub rate limit hit; set a GitHub token to raise it".into(),
                }
            }
            403 if message.to_lowercase().contains("access blocked") || block_reason.is_some() => {
                RepoStatus::Blocked {
                    reason: block_reason.unwrap_or(message),
                }
            }
            401 => RepoStatus::Unknown {
                reason: "GitHub token rejected (401)".into(),
            },
            s => RepoStatus::Unknown {
                reason: format!("GitHub returned HTTP {s} {message}")
                    .trim()
                    .to_string(),
            },
        }
    }
}

/// Checks repos on any host: GitHub through [`GitHubChecker`], Gitea/Forgejo
/// and GitLab through their APIs, anything else with `git ls-remote`.
pub struct Checker {
    github: GitHubChecker,
    cfg: crate::config::Config,
    http: reqwest::Client,
}

/// Status codes meaning the server itself is unreachable (proxy/CDN errors
/// such as Cloudflare's 52x when the origin is offline).
fn host_down_status(code: u16) -> bool {
    matches!(code, 502..=504 | 520..=530)
}

impl Checker {
    pub fn new(cfg: &crate::config::Config) -> Result<Self> {
        Ok(Self {
            github: GitHubChecker::new(&cfg.monitor, cfg.github_token().as_deref())?,
            cfg: cfg.clone(),
            http: reqwest::Client::builder()
                .user_agent(concat!("gh-backup/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(30))
                .build()?,
        })
    }

    pub async fn check(&self, repo: &RepoRef) -> RepoStatus {
        if repo.repo.is_github() {
            return self.github.check(repo).await;
        }
        let status = self.check_other(repo).await;
        if let RepoStatus::HostDown { reason } = &status
            && !self.internet_works().await
        {
            return RepoStatus::Unknown {
                reason: format!("{reason}; but the internet seems to be down here too"),
            };
        }
        status
    }

    async fn check_other(&self, w: &RepoRef) -> RepoStatus {
        use crate::forge::{self, ForgeKind};
        let repo = &w.repo;
        let token = self.cfg.token_for(&repo.host);
        let hint = self.cfg.host(&repo.host).and_then(|h| h.kind);
        let kind = match forge::detect(repo, hint, token.as_deref()).await {
            Ok(k) => k,
            Err(e) => return host_error(&e),
        };
        if kind == ForgeKind::Plain {
            return self.check_with_git(repo, token.as_deref()).await;
        }
        let url = format!(
            "{}{}",
            forge::api_base(repo, kind, None),
            forge::repo_api_path(repo, kind)
        );
        let mut req = self.http.get(&url).header("Accept", "application/json");
        if let Some(t) = &token {
            req = match kind {
                ForgeKind::Gitea => req.header("Authorization", format!("token {t}")),
                ForgeKind::GitLab => req.header("PRIVATE-TOKEN", t),
                _ => req.bearer_auth(t),
            };
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return host_error(&e.into()),
        };
        let code = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let message = body["message"].as_str().unwrap_or("").to_string();
        let name_key = if kind == ForgeKind::GitLab {
            "path_with_namespace"
        } else {
            "full_name"
        };
        match code {
            200 => match body[name_key].as_str() {
                Some(full) if !full.eq_ignore_ascii_case(&repo.path()) => RepoStatus::Moved {
                    to: full.to_string(),
                },
                Some(_) => RepoStatus::Up,
                None => RepoStatus::Unknown {
                    reason: format!("unexpected response from {}", repo.host),
                },
            },
            404 => RepoStatus::NotFound,
            451 => RepoStatus::Blocked {
                reason: "HTTP 451, unavailable for legal reasons".into(),
            },
            401 | 403 if token.is_some() => RepoStatus::Unknown {
                reason: format!("{} rejected the token ({code})", repo.host),
            },
            // Without a token, a repo that turned private looks like this on some hosts.
            401 | 403 => RepoStatus::NotFound,
            c if host_down_status(c) => RepoStatus::HostDown {
                reason: format!("HTTP {c}"),
            },
            c => RepoStatus::Unknown {
                reason: format!("{} returned HTTP {c} {message}", repo.host)
                    .trim()
                    .to_string(),
            },
        }
    }

    /// Plain git hosts: does `git ls-remote` still work?
    async fn check_with_git(
        &self,
        repo: &crate::repo_ref::RepoRef,
        token: Option<&str>,
    ) -> RepoStatus {
        let auth = token.map(|t| crate::git::GitAuth::for_host(&repo.base_url(), false, t));
        let url = repo.clone_url();
        let res = tokio::time::timeout(
            Duration::from_secs(60),
            crate::git::run(&["ls-remote", "--heads", &url], None, auth.as_ref()),
        )
        .await;
        let err = match res {
            Ok(Ok(_)) => return RepoStatus::Up,
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => {
                return RepoStatus::HostDown {
                    reason: "git timed out".into(),
                };
            }
        };
        let low = err.to_lowercase();
        if low.contains("could not resolve host")
            || low.contains("failed to connect")
            || low.contains("connection refused")
            || low.contains("timed out")
            || low.contains("connection reset")
            || [" 502", " 503", " 504", " 52"]
                .iter()
                .any(|c| low.contains(&format!("returned error:{c}")))
        {
            RepoStatus::HostDown {
                reason: err.lines().last().unwrap_or("").trim().to_string(),
            }
        } else if low.contains("not found")
            || low.contains("404")
            || low.contains("does not appear to be a git repository")
            || low.contains("could not read username")
            || low.contains("authentication failed")
        {
            RepoStatus::NotFound
        } else {
            RepoStatus::Unknown { reason: err }
        }
    }

    /// Is the internet working from here? (So a dead Wi-Fi doesn't look like
    /// a dead server.) Asks the GitHub API, which is almost always up.
    async fn internet_works(&self) -> bool {
        self.http.head(&self.github.api_base).send().await.is_ok()
    }
}

/// A request that never got an answer: the server is unreachable.
fn host_error(e: &anyhow::Error) -> RepoStatus {
    let reason = e
        .chain()
        .last()
        .map(|c| c.to_string())
        .unwrap_or_else(|| e.to_string());
    let reason = if reason.to_lowercase().contains("dns") || reason.contains("resolve") {
        format!("its name no longer resolves: {reason}")
    } else {
        reason
    };
    RepoStatus::HostDown { reason }
}

/// Run one monitoring pass over `repos`.
///
/// Checks every repo, re-checks newly-down ones after `recheck_delay_secs`,
/// posts Discord alerts for status changes (if `discord` is Some), and saves
/// the state file. Returns every repo's status so the caller can skip
/// backing up repos that are down.
pub async fn run_check(
    cfg: &MonitorConfig,
    github_token: Option<&str>,
    discord: Option<&DiscordNotifier>,
    repos: &[RepoRef],
    state_file: &Path,
) -> Result<Vec<RepoCheck>> {
    let mut full = crate::config::Config {
        monitor: cfg.clone(),
        ..Default::default()
    };
    full.github.token = github_token.map(str::to_string);
    run_check_all(&full, discord, repos, state_file).await
}

/// Like [`run_check`], with the whole config so repos on any host can be
/// checked with their own tokens.
pub async fn run_check_all(
    full_cfg: &crate::config::Config,
    discord: Option<&DiscordNotifier>,
    repos: &[RepoRef],
    state_file: &Path,
) -> Result<Vec<RepoCheck>> {
    let cfg = &full_cfg.monitor;
    let checker = Checker::new(full_cfg)?;
    let mut state = load_state(state_file)?;

    let mut statuses = Vec::with_capacity(repos.len());
    for r in repos {
        statuses.push(checker.check(r).await);
    }

    // Re-check repos that newly look down, once, after a pause.
    let newly_down: Vec<usize> = (0..repos.len())
        .filter(|&i| {
            statuses[i].is_down()
                && state.repos.get(&repos[i].key()).map(|e| &e.status) != Some(&statuses[i])
        })
        .collect();
    if !newly_down.is_empty() && cfg.recheck_delay_secs > 0 {
        tokio::time::sleep(Duration::from_secs(cfg.recheck_delay_secs)).await;
        for &i in &newly_down {
            statuses[i] = checker.check(&repos[i]).await;
        }
    }

    let now = unix_now();
    let mut out = Vec::with_capacity(repos.len());
    for (repo, status) in repos.iter().zip(statuses) {
        let key = repo.key();
        let prev = state.repos.get(&key).cloned();

        if let RepoStatus::Unknown { reason } = &status {
            // Keep the last known status untouched; just note the failed check.
            crate::warn_line!("monitor: {}: couldn't check: {reason}", repo.full_name());
            if let Some(e) = state.repos.get_mut(&key) {
                e.last_checked = now;
                e.last_error = Some(reason.clone());
            }
            out.push(RepoCheck {
                repo: repo.clone(),
                status,
                alert: None,
                alert_error: None,
            });
            continue;
        }

        let alert = build_alert(repo, prev.as_ref(), &status, now);
        let mut alert_error = None;
        if let (Some(a), Some(d)) = (&alert, discord)
            && let Err(e) = d.send(a).await
        {
            crate::warn_line!("monitor: {}: Discord alert failed: {e:#}", repo.full_name());
            alert_error = Some(format!("{e:#}"));
        }

        // Don't record the change if the alert failed, so it retries next pass.
        if alert_error.is_none() {
            let since = match &prev {
                Some(p) if p.status == status => p.since,
                _ => now,
            };
            state.repos.insert(
                key,
                Entry {
                    status: status.clone(),
                    since,
                    last_checked: now,
                    last_error: None,
                },
            );
        }
        out.push(RepoCheck {
            repo: repo.clone(),
            status,
            alert: alert.map(|a| a.severity),
            alert_error,
        });
    }

    save_state(state_file, &state)?;
    Ok(out)
}

fn build_alert(
    repo: &RepoRef,
    prev: Option<&Entry>,
    now_status: &RepoStatus,
    now: u64,
) -> Option<Alert> {
    if prev.map(|p| &p.status) == Some(now_status) {
        return None;
    }
    let prev_status = prev.map(|p| &p.status);
    let mut fields = Vec::new();
    if let Some(p) = &repo.backup_path {
        fields.push(("Latest backup".to_string(), format!("`{}`", p.display())));
    }

    if now_status.is_down() {
        let first_seen = prev.is_none();
        let mut description = now_status.describe();
        if first_seen {
            description
                .push_str("\nIt was already unreachable the first time gh-backup checked it.");
        }
        fields.push(("Last checked".to_string(), format!("<t:{now}:f>")));
        return Some(Alert {
            severity: Severity::Down,
            title: format!("🔴 {} is down", repo.full_name()),
            url: Some(repo.html_url()),
            description,
            fields,
        });
    }

    match (now_status, prev_status) {
        (RepoStatus::Up, Some(p)) if p.is_down() => {
            let down_for = now.saturating_sub(prev.unwrap().since);
            fields.push(("Was down for".to_string(), human_duration(down_for)));
            Some(Alert {
                severity: Severity::Recovered,
                title: format!("🟢 {} is back", repo.full_name()),
                url: Some(repo.html_url()),
                description: "The repo is reachable again.".into(),
                fields,
            })
        }
        (RepoStatus::Moved { to }, _) => Some(Alert {
            severity: Severity::Info,
            title: format!("🟡 {} moved", repo.full_name()),
            url: Some(format!("{}/{to}", repo.repo.base_url())),
            description: format!(
                "{}\nBackups keep working through the redirect, but you may want to update the URL in gh-backup.toml.",
                now_status.describe()
            ),
            fields,
        }),
        _ => None,
    }
}

fn load_state(path: &Path) -> Result<State> {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_state(path: &Path, state: &State) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn human_duration(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, (secs % 86400) / 3600, (secs % 3600) / 60);
    match (d, h, m) {
        (0, 0, m) => format!("{m} min"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}
