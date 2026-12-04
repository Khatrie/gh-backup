//! Which kind of server a repo lives on, and an API client for it.
//!
//! - GitHub (github.com, or GitHub Enterprise when set in `[hosts]`)
//! - Gitea and Forgejo (Codeberg and most self-hosted forges)
//! - GitLab (gitlab.com and self-hosted)
//! - Plain git: anything else that `git clone` can read. Only the history is
//!   backed up, since there is no pull request or release API to read.
//!
//! Hosts other than github.com, gitlab.com and codeberg.org are detected by
//! asking the server (Gitea/Forgejo answer `/api/v1/version`, GitLab answers
//! `/api/v4/...`). `[hosts."<host>"] type = ...` skips the detection.

use crate::config::Config;
use crate::git::GitAuth;
use crate::github::{AuthStyle, GitHub};
use crate::repo_ref::RepoRef;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    #[serde(rename = "github")]
    GitHub,
    #[serde(rename = "gitlab")]
    GitLab,
    #[serde(alias = "forgejo")]
    Gitea,
    /// Plain git, no API.
    #[serde(rename = "git", alias = "plain")]
    Plain,
}

impl ForgeKind {
    pub const ALL: [ForgeKind; 4] = [
        ForgeKind::GitHub,
        ForgeKind::GitLab,
        ForgeKind::Gitea,
        ForgeKind::Plain,
    ];

    /// The value written in the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            ForgeKind::GitHub => "github",
            ForgeKind::GitLab => "gitlab",
            ForgeKind::Gitea => "gitea",
            ForgeKind::Plain => "git",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ForgeKind::GitHub => "GitHub",
            ForgeKind::GitLab => "GitLab",
            ForgeKind::Gitea => "Gitea / Forgejo",
            ForgeKind::Plain => "Plain git (history only)",
        }
    }

    /// What a pull request is called there.
    pub fn pr_word(self) -> &'static str {
        match self {
            ForgeKind::GitLab => "merge requests",
            _ => "pull requests",
        }
    }
}

/// A repo with its host type, API client and git credentials.
#[derive(Clone)]
pub struct Remote {
    pub repo: RepoRef,
    pub kind: ForgeKind,
    /// None for plain git.
    pub api: Option<GitHub>,
    pub git_auth: Option<GitAuth>,
}

impl Remote {
    /// Works out the host type (asking the server if needed) and builds the
    /// client. Fails only if the server can't be reached at all.
    pub async fn connect(cfg: &Config, repo: &RepoRef) -> Result<Remote> {
        let token = cfg.token_for(&repo.host);
        let hint = cfg.host(&repo.host).and_then(|h| h.kind);
        let kind = detect(repo, hint, token.as_deref()).await?;
        Self::with_kind(cfg, repo, kind)
    }

    /// Builds the client for a known host type, without asking the server.
    pub fn with_kind(cfg: &Config, repo: &RepoRef, kind: ForgeKind) -> Result<Remote> {
        let token = cfg.token_for(&repo.host);
        let base = repo.base_url();
        let api = match kind {
            ForgeKind::Plain => None,
            k => Some(
                GitHub::for_host(
                    token.clone(),
                    &api_base(repo, k, cfg.monitor.github_api_base.as_deref()),
                    match k {
                        ForgeKind::GitHub => AuthStyle::Bearer,
                        ForgeKind::Gitea => AuthStyle::Token,
                        _ => AuthStyle::PrivateToken,
                    },
                    std::slice::from_ref(&base),
                )?
                .with_parallel(cfg.backup.parallel()),
            ),
        };
        Ok(Remote {
            repo: repo.clone(),
            kind,
            api,
            git_auth: token.map(|t| GitAuth::for_host(&base, kind == ForgeKind::GitHub, &t)),
        })
    }

    pub fn has_token(&self) -> bool {
        self.git_auth.is_some()
    }

    /// API path of the repo itself: `/repos/o/n` or `/projects/<id>`.
    pub fn repo_path(&self) -> String {
        repo_api_path(&self.repo, self.kind)
    }
}

pub fn repo_api_path(repo: &RepoRef, kind: ForgeKind) -> String {
    match kind {
        ForgeKind::GitLab => format!("/projects/{}", url_encode(&repo.path())),
        _ => format!("/repos/{}/{}", repo.owner, repo.name),
    }
}

/// API root for a host type. `github_override` replaces api.github.com (tests).
pub fn api_base(repo: &RepoRef, kind: ForgeKind, github_override: Option<&str>) -> String {
    let base = repo.base_url();
    match kind {
        ForgeKind::GitHub if repo.is_github() => github_override
            .unwrap_or(crate::monitor::DEFAULT_GITHUB_API)
            .trim_end_matches('/')
            .to_string(),
        ForgeKind::GitHub => format!("{base}/api/v3"),
        ForgeKind::Gitea => format!("{base}/api/v1"),
        ForgeKind::GitLab => format!("{base}/api/v4"),
        ForgeKind::Plain => base,
    }
}

/// Detected host types, with when they were detected. Kept for an hour.
static DETECTED: Mutex<Option<HashMap<String, (ForgeKind, std::time::Instant)>>> = Mutex::new(None);
const DETECT_TTL: Duration = Duration::from_secs(3600);

/// Host type for a repo: from the config hint, well-known hosts, or by asking
/// the server. Results are remembered for an hour. Fails if
/// the server can't be reached.
pub async fn detect(
    repo: &RepoRef,
    hint: Option<ForgeKind>,
    token: Option<&str>,
) -> Result<ForgeKind> {
    if let Some(k) = hint {
        return Ok(k);
    }
    match repo.host.as_str() {
        "github.com" => return Ok(ForgeKind::GitHub),
        "gitlab.com" => return Ok(ForgeKind::GitLab),
        "codeberg.org" => return Ok(ForgeKind::Gitea),
        _ => {}
    }
    let cache_key = repo.base_url();
    if let Some(k) = DETECTED
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&cache_key).copied())
        .filter(|(_, at)| at.elapsed() < DETECT_TTL)
        .map(|(k, _)| k)
    {
        return Ok(k);
    }
    let kind = probe(repo, token).await?;
    DETECTED
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(cache_key, (kind, std::time::Instant::now()));
    Ok(kind)
}

async fn probe(repo: &RepoRef, token: Option<&str>) -> Result<ForgeKind> {
    let http = reqwest::Client::builder()
        .user_agent(concat!("gh-backup/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(20))
        .build()?;
    let base = repo.base_url();

    // Gitea and Forgejo: public version endpoint, e.g. {"version":"1.22.0"}.
    let r = http.get(format!("{base}/api/v1/version")).send().await?;
    if r.status().is_success()
        && let Ok(v) = r.json::<serde_json::Value>().await
        && v["version"].is_string()
    {
        return Ok(ForgeKind::Gitea);
    }

    // GitLab: the project endpoint answers 200, or 401/404 with
    // {"message":"404 Project Not Found"} style JSON.
    let mut req = http.get(format!(
        "{base}/api/v4/projects/{}",
        url_encode(&repo.path())
    ));
    if let Some(t) = token {
        req = req.header("PRIVATE-TOKEN", t);
    }
    if let Ok(r) = req.send().await {
        let status = r.status().as_u16();
        if let Ok(v) = r.json::<serde_json::Value>().await {
            let msg = v["message"].as_str().unwrap_or("");
            if (status == 200 && v["path_with_namespace"].is_string())
                || ((status == 401 || status == 404)
                    && (msg.starts_with("401") || msg.starts_with("404")))
            {
                return Ok(ForgeKind::GitLab);
            }
        }
    }
    Ok(ForgeKind::Plain)
}

pub fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Checks a token against a host's API and returns who it signs in as.
pub async fn test_token(host: &str, kind: Option<ForgeKind>, token: &str) -> Result<String> {
    let probe_repo = RepoRef {
        host: crate::config::host_name(host),
        owner: "x".into(),
        name: "x".into(),
        scheme: "https".into(),
    };
    let kind = detect(&probe_repo, kind, Some(token)).await?;
    let mut cfg = Config::default();
    cfg.hosts.insert(
        probe_repo.host.clone(),
        crate::config::HostConfig {
            token: Some(token.into()),
            kind: Some(kind),
        },
    );
    if probe_repo.is_github() {
        cfg.github.token = Some(token.into());
    }
    let remote = Remote::with_kind(&cfg, &probe_repo, kind)?;
    let Some(api) = remote.api else {
        anyhow::bail!(
            "{} doesn't look like GitHub, GitLab, Gitea or Forgejo, so only git history can be backed up; \
             the token is used for git only and can't be tested here",
            probe_repo.host
        );
    };
    let user = api.get_json("/user").await.map_err(|e| {
        if crate::github::is_status(&e, reqwest::StatusCode::UNAUTHORIZED) {
            anyhow::anyhow!(
                "{} rejected the token (it may be wrong, expired or revoked)",
                probe_repo.host
            )
        } else {
            e
        }
    })?;
    let who = user["login"]
        .as_str()
        .or(user["username"].as_str())
        .unwrap_or("?");
    Ok(format!(
        "Works: {} ({}), signed in as {who}",
        probe_repo.host,
        kind.label()
    ))
}
