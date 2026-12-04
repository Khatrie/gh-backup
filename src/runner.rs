//! One monitoring + backup pass over the repos in the config. Shared by the
//! command line (`run`, `daemon`) and the desktop app, which report progress
//! differently, so every step is reported through an [`Event`] callback.

use crate::backup::{self, Summary};
use crate::config::Config;
use crate::discord::DiscordNotifier;
use crate::forge::Remote;
use crate::monitor::{self, RepoCheck, RepoStatus};
use crate::repo_ref::RepoRef;
use anyhow::{Result, bail};
use std::path::Path;

/// Something that happened during a pass.
pub enum Event {
    /// A config entry whose URL couldn't be read.
    BadUrl {
        url: String,
        error: String,
    },
    /// The host was asked whether the repo is still there.
    Checked {
        repo: RepoRef,
        check: RepoCheck,
    },
    /// Not backed up because it's down or couldn't be checked; the last backup is kept.
    Skipped {
        repo: RepoRef,
        why: String,
    },
    /// Not backed up because it's frozen.
    Frozen {
        repo: RepoRef,
    },
    BackupStarted {
        repo: RepoRef,
    },
    BackupDone {
        repo: RepoRef,
        summary: Summary,
    },
    BackupFailed {
        repo: RepoRef,
        error: String,
    },
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PassResult {
    pub total: usize,
    pub backed_up: usize,
    /// Backups that failed, unreadable URLs, and repos that couldn't be checked.
    pub failed: usize,
}

/// The `monitor::RepoRef` for a repo, with its backup path filled in if one exists.
pub fn watched(repo: &RepoRef, backup_dir: &Path) -> monitor::RepoRef {
    let mut m = monitor::RepoRef::from_repo(repo.clone());
    let p = backup_dir.join(repo.dir_name());
    if p.join("manifest.json").exists() {
        m.backup_path = Some(p);
    }
    m
}

/// Checks the given repos (alerting on Discord about status changes, if set
/// up) and updates `<backup_dir>/monitor-state.json`. Doesn't back anything up.
pub async fn check(cfg: &Config, backup_dir: &Path, repos: &[RepoRef]) -> Result<Vec<RepoCheck>> {
    let watched: Vec<_> = repos.iter().map(|r| watched(r, backup_dir)).collect();
    let notifier = match cfg.discord.resolve() {
        Some(dc) => Some(DiscordNotifier::new(&dc)?),
        None => None,
    };
    std::fs::create_dir_all(backup_dir)?;
    monitor::run_check_all(
        cfg,
        notifier.as_ref(),
        &watched,
        &backup_dir.join("monitor-state.json"),
    )
    .await
}

/// Check every repo in the config, then back up the ones that are up and not
/// frozen. Down repos are skipped so their last good backup is kept.
pub async fn run_pass(
    cfg: &Config,
    backup_dir: &Path,
    on_event: &mut (dyn FnMut(Event) + Send),
) -> Result<PassResult> {
    if cfg.repos.is_empty() {
        bail!("no repositories in the config file yet");
    }
    let mut result = PassResult {
        total: cfg.repos.len(),
        ..Default::default()
    };
    let mut repos = Vec::new();
    for entry in &cfg.repos {
        match RepoRef::parse(&entry.url) {
            Ok(r) => repos.push((r, entry.frozen)),
            Err(e) => {
                on_event(Event::BadUrl {
                    url: entry.url.clone(),
                    error: format!("{e}"),
                });
                result.failed += 1;
            }
        }
    }

    let refs: Vec<RepoRef> = repos.iter().map(|(r, _)| r.clone()).collect();
    let checks = check(cfg, backup_dir, &refs).await?;

    for ((repo, frozen), check) in repos.iter().zip(checks) {
        let status = check.status.clone();
        on_event(Event::Checked {
            repo: repo.clone(),
            check,
        });
        if !status.is_up() {
            let why = match &status {
                RepoStatus::Unknown { reason } => format!("could not check it ({reason})"),
                other => other.describe(),
            };
            on_event(Event::Skipped {
                repo: repo.clone(),
                why,
            });
            if !status.is_down() {
                result.failed += 1; // down is reported by the monitor, not a failure
            }
            continue;
        }
        if *frozen {
            on_event(Event::Frozen { repo: repo.clone() });
            continue;
        }
        if backup_one(cfg, repo, backup_dir, on_event).await {
            result.backed_up += 1;
        } else {
            result.failed += 1;
        }
    }
    Ok(result)
}

/// Back up one repo now, reporting start and outcome. Returns true on success.
pub async fn backup_one(
    cfg: &Config,
    repo: &RepoRef,
    backup_dir: &Path,
    on_event: &mut (dyn FnMut(Event) + Send),
) -> bool {
    on_event(Event::BackupStarted { repo: repo.clone() });
    let res = match Remote::connect(cfg, repo).await {
        Ok(remote) => backup::backup_repo(&remote, backup_dir).await,
        Err(e) => Err(e.context(format!("could not reach {}", repo.host))),
    };
    crate::log::progress_clear(&repo.key());
    match res {
        Ok(summary) => {
            on_event(Event::BackupDone {
                repo: repo.clone(),
                summary,
            });
            true
        }
        Err(e) => {
            on_event(Event::BackupFailed {
                repo: repo.clone(),
                error: format!("{e:#}"),
            });
            false
        }
    }
}
