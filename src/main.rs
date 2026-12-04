use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use gh_backup::config::{self, Config};
use gh_backup::discord::DiscordNotifier;
use gh_backup::github::GitHub;
use gh_backup::repo_ref::RepoRef;
use gh_backup::{backup, monitor, restore};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// Back up GitHub repositories (full git history and pull requests), restore them
/// elsewhere, and get a Discord alert if one goes down.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Config file (default: gh-backup.toml in the current folder or next to the program)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Folder to store backups in (default: backup_dir from the config, else `backups` next to the program)
    #[arg(long, short, global = true)]
    out: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Back up one repository now, e.g. `gh-backup backup https://github.com/owner/repo`
    Backup {
        /// GitHub link or owner/repo
        url: String,
    },
    /// One pass over the repos in the config: check each is up (alerting on Discord
    /// if one went down), then back up the ones that are up. Good for cron.
    Run,
    /// Like `run`, repeated every `[monitor] interval_secs` (default 1 hour)
    Daemon,
    /// Push a backup to a new, empty repository
    Restore {
        /// The backup folder (contains repo.bundle and manifest.json)
        backup: PathBuf,
        /// Where to push: a GitHub link, owner/repo, or any git remote URL
        #[arg(long)]
        to: String,
        /// Also push each pull request's code as a branch named pr/<number>
        #[arg(long)]
        pr_branches: bool,
        /// Also reopen the open pull requests on the new GitHub repo (implies --pr-branches)
        #[arg(long)]
        recreate_prs: bool,
        /// Don't recreate releases (they are recreated by default on GitHub)
        #[arg(long)]
        no_releases: bool,
    },
    /// Show the backups in the backup folder
    List,
    /// Post a test message to the Discord channel from the config
    DiscordTest,
}

#[tokio::main]
async fn main() -> ExitCode {
    match real_main().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let (cfg, cfg_path) = config::load(cli.config.as_deref())?;
    let backup_dir = cfg.backup_dir(cli.out.as_deref(), cfg_path.as_deref());
    let gh = GitHub::new(cfg.github_token())?;

    match cli.command {
        Command::Backup { url } => {
            let repo = RepoRef::parse(&url)?;
            warn_no_token(&gh);
            let ok = backup_one(&gh, &repo, &backup_dir).await;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Run => {
            warn_no_token(&gh);
            let ok = run_pass(&cfg, &gh, &backup_dir).await?;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Daemon => {
            warn_no_token(&gh);
            let every = cfg.monitor.interval_secs.max(60);
            println!("Running every {every}s. Press Ctrl+C to stop.");
            loop {
                if let Err(e) = run_pass(&cfg, &gh, &backup_dir).await {
                    eprintln!("error: {e:#}");
                }
                println!("Next pass in {every}s");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(every)) => {}
                    _ = tokio::signal::ctrl_c() => { println!("Stopping."); return Ok(ExitCode::SUCCESS); }
                }
            }
        }
        Command::Restore {
            backup,
            to,
            pr_branches,
            recreate_prs,
            no_releases,
        } => {
            let opts = restore::RestoreOptions {
                pr_branches,
                recreate_prs,
                releases: !no_releases,
            };
            restore::restore(&gh, &backup, &to, &opts).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::List => {
            list_backups(&backup_dir);
            Ok(ExitCode::SUCCESS)
        }
        Command::DiscordTest => {
            let Some(dc) = cfg.discord.resolve() else {
                bail!(
                    "Discord is not set up: add bot_token and channel_id under [discord] (or set DISCORD_BOT_TOKEN and DISCORD_CHANNEL_ID)"
                );
            };
            DiscordNotifier::new(&dc)?.send_test().await?;
            println!("Test message sent.");
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// One monitoring + backup pass over the config's repos. Returns false if any
/// repo failed to back up.
async fn run_pass(cfg: &Config, gh: &GitHub, backup_dir: &Path) -> Result<bool> {
    if cfg.repos.is_empty() {
        bail!("no [[repos]] in the config file; see gh-backup.example.toml");
    }
    let mut repos = Vec::new();
    let mut failed = 0;
    for entry in &cfg.repos {
        match RepoRef::parse(&entry.url) {
            Ok(r) => repos.push(r),
            Err(e) => {
                eprintln!("skipping {}: {e}", entry.url);
                failed += 1;
            }
        }
    }

    // Check reachability first; alert on changes; skip repos that are down so
    // their last good backup is kept.
    let watched: Vec<monitor::RepoRef> = repos
        .iter()
        .map(|r| {
            let mut m = monitor::RepoRef::new(&r.owner, &r.name);
            let p = backup_dir.join(r.dir_name());
            if p.join("manifest.json").exists() {
                m.backup_path = Some(p);
            }
            m
        })
        .collect();
    let notifier = match cfg.discord.resolve() {
        Some(dc) => Some(DiscordNotifier::new(&dc)?),
        None => None,
    };
    std::fs::create_dir_all(backup_dir)?;
    let checks = monitor::run_check(
        &cfg.monitor,
        gh.token(),
        notifier.as_ref(),
        &watched,
        &backup_dir.join("monitor-state.json"),
    )
    .await?;

    let mut done = 0;
    for (repo, check) in repos.iter().zip(&checks) {
        if !check.status.is_up() {
            let why = match &check.status {
                monitor::RepoStatus::Unknown { reason } => format!("could not check it ({reason})"),
                other => format!("{other:?}"),
            };
            println!("[{repo}] skipped, last backup kept: {why}");
            if check.status.is_down() {
                continue; // down is reported by the monitor, not a backup failure
            }
            failed += 1;
            continue;
        }
        if backup_one(gh, repo, backup_dir).await {
            done += 1;
        } else {
            failed += 1;
        }
    }
    println!("{done} of {} repositories backed up", cfg.repos.len());
    Ok(failed == 0)
}

async fn backup_one(gh: &GitHub, repo: &RepoRef, dir: &Path) -> bool {
    match backup::backup_repo(gh, repo, dir).await {
        Ok(s) => {
            println!(
                "[{repo}] done: {} branches, {} tags, {} pull requests, {} releases ({} files) -> {}",
                s.branches,
                s.tags,
                s.pulls,
                s.releases,
                s.release_files,
                s.path.display()
            );
            for w in &s.warnings {
                println!("[{repo}] note: {w}");
            }
            true
        }
        Err(e) => {
            eprintln!("[{repo}] error: {e:#}");
            false
        }
    }
}

fn list_backups(backup_dir: &Path) {
    println!("Backups in {}", backup_dir.display());
    let mut found = 0;
    if let Ok(rd) = std::fs::read_dir(backup_dir) {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if let Ok(m) = backup::read_manifest(&e.path()) {
                found += 1;
                println!(
                    "  {:<40} {}  {} branches, {} tags, {} PRs, {} releases",
                    m["source"]
                        .as_str()
                        .unwrap_or("?")
                        .trim_start_matches("https://github.com/"),
                    m["finished_at"].as_str().unwrap_or("?"),
                    m["branches"],
                    m["tags"],
                    m["pull_requests"],
                    m["releases"].as_u64().unwrap_or(0)
                );
            }
        }
    }
    if found == 0 {
        println!("  (none yet)");
    }
}

fn warn_no_token(gh: &GitHub) {
    if !gh.has_token() {
        eprintln!(
            "note: no GITHUB_TOKEN set. Public repos still work, but GitHub allows only 60 API calls an hour \
             without one (about 6 per pull request), and private repos need it."
        );
    }
}
