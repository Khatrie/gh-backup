//! What the window shows: the repos from the config file joined with their last
//! known status (monitor-state.json) and their latest backup (manifest.json).

use chrono::{DateTime, Local, TimeZone, Utc};
use gh_backup::backup;
use gh_backup::config::{self, Config};
use gh_backup::monitor::{self, Entry, RepoStatus};
use gh_backup::repo_ref::RepoRef;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct Snapshot {
    pub cfg: Config,
    /// File that add/remove/freeze write to (may not exist yet).
    pub config_path: PathBuf,
    pub config_exists: bool,
    pub backup_dir: PathBuf,
    pub rows: Vec<Row>,
    /// Config entries whose URL couldn't be read.
    pub bad_urls: Vec<String>,
    /// Problems reading the config or state file.
    pub problems: Vec<String>,
}

pub struct Row {
    pub repo: RepoRef,
    pub frozen: bool,
    pub known: Option<Entry>,
    pub backup: Option<BackupInfo>,
    pub backup_path: PathBuf,
}

pub struct BackupInfo {
    pub finished_at: Option<DateTime<Utc>>,
    /// Last time a backup run found nothing had changed since `finished_at`.
    pub up_to_date_at: Option<DateTime<Utc>>,
    pub branches: u64,
    pub tags: u64,
    pub pulls: u64,
    pub releases: u64,
    pub release_files: u64,
    pub description: Option<String>,
    pub default_branch: Option<String>,
    pub warnings: Vec<String>,
    pub size_bytes: u64,
}

impl Row {
    pub fn key(&self) -> String {
        self.repo.key()
    }
}

/// Reads everything from disk. Never fails: problems are listed in `problems`.
pub fn load(cfg_arg: Option<&Path>, previous: Option<&Config>) -> Snapshot {
    let mut problems = Vec::new();
    let config_path = config::write_path(cfg_arg);
    let config_exists = config_path.exists();
    let cfg = match config::load(config_exists.then_some(config_path.as_path())) {
        Ok((c, _)) => c,
        Err(e) => {
            problems.push(format!("{e:#}"));
            previous.cloned().unwrap_or_default()
        }
    };
    let backup_dir = cfg.backup_dir(None, Some(&config_path));
    let known = match monitor::known_statuses(&backup_dir.join("monitor-state.json")) {
        Ok(k) => k,
        Err(e) => {
            problems.push(format!("{e:#}"));
            BTreeMap::new()
        }
    };

    let mut rows = Vec::new();
    let mut bad_urls = Vec::new();
    for entry in &cfg.repos {
        let Ok(repo) = RepoRef::parse(&entry.url) else {
            bad_urls.push(entry.url.clone());
            continue;
        };
        let backup_path = backup_dir.join(repo.dir_name());
        rows.push(Row {
            frozen: entry.frozen,
            known: known.get(&repo.key()).cloned(),
            backup: read_backup(&backup_path),
            backup_path,
            repo,
        });
    }
    Snapshot {
        cfg,
        config_path,
        config_exists,
        backup_dir,
        rows,
        bad_urls,
        problems,
    }
}

fn read_backup(dir: &Path) -> Option<BackupInfo> {
    let m = backup::read_manifest(dir).ok()?;
    let n = |k: &str| m[k].as_u64().unwrap_or(0);
    let s = |k: &str| m[k].as_str().filter(|v| !v.is_empty()).map(str::to_string);
    Some(BackupInfo {
        finished_at: m["finished_at"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc)),
        up_to_date_at: m["up_to_date_at"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc)),
        branches: n("branches"),
        tags: n("tags"),
        pulls: n("pull_requests"),
        releases: n("releases"),
        release_files: n("release_files"),
        description: s("description"),
        default_branch: s("default_branch"),
        warnings: m["warnings"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|w| w.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        size_bytes: dir_size(dir),
    })
}

fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => total += m.len(),
                Err(_) => {}
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------
// Formatting helpers

/// How the status column describes a repo.
pub enum Health {
    NotChecked,
    Up,
    Moved(String),
    Down(&'static str),
}

pub fn health(known: Option<&Entry>) -> Health {
    match known.map(|k| &k.status) {
        None | Some(RepoStatus::Unknown { .. }) => Health::NotChecked,
        Some(RepoStatus::Up) => Health::Up,
        Some(RepoStatus::Moved { to }) => Health::Moved(to.clone()),
        Some(RepoStatus::NotFound) => Health::Down("not found"),
        Some(RepoStatus::Blocked { .. }) => Health::Down("blocked"),
        Some(RepoStatus::Disabled) => Health::Down("disabled"),
        Some(RepoStatus::HostDown { .. }) => Health::Down("server offline"),
    }
}

pub fn unix_to_local(secs: u64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(secs as i64, 0).single()
}

/// "just now", "5 min ago", "3 h ago", "2 days ago".
pub fn ago(t: DateTime<Utc>) -> String {
    let secs = (Utc::now() - t).num_seconds();
    match secs {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        s if s < 2 * 86_400 => "yesterday".into(),
        s => format!("{} days ago", s / 86_400),
    }
}

pub fn exact(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local)
        .format("%a %d %b %Y, %H:%M")
        .to_string()
}

pub fn bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Opens a folder or file in the system file manager / default app.
pub fn open_path(p: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let mut cmd = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(p).spawn().map(|_| ())
}
