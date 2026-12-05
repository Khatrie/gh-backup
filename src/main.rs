use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use gh_backup::config::{self, Config};
use gh_backup::discord::DiscordNotifier;
use gh_backup::repo_ref::RepoRef;
use gh_backup::runner::{self, Event};
use gh_backup::{backup, restore};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// Back up git repositories from GitHub, GitLab, Gitea/Forgejo or any git host
/// (full history, pull requests and releases), restore them elsewhere, and get
/// a Discord alert if one goes down.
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
    /// or `gh-backup backup https://git.example.com/owner/repo`
    Backup {
        /// Link to the repo on any git host, or owner/repo for GitHub
        url: String,
    },
    /// One pass over the repos in the config: check each is up (alerting on Discord
    /// if one went down), then back up the ones that are up. Good for cron.
    Run,
    /// Like `run`, repeated every `[monitor] interval_secs` (default 1 hour)
    Daemon,
    /// Push a backup to a new, empty repository
    Restore {
        /// The backup folder (contains repo.git and manifest.json)
        backup: PathBuf,
        /// Where to push: a link to a new repo on any host, owner/repo (GitHub), or a local path
        #[arg(long)]
        to: String,
        /// Also push each pull request's code as a branch named pr/<number>
        #[arg(long)]
        pr_branches: bool,
        /// Also reopen the open pull requests on the new GitHub/Gitea/Forgejo repo (implies --pr-branches)
        #[arg(long)]
        recreate_prs: bool,
        /// Don't recreate releases (they are recreated by default on GitHub)
        #[arg(long)]
        no_releases: bool,
    },
    /// Show the backups in the backup folder
    List,
    /// Write a backup's git history as one .bundle file (to copy or send somewhere)
    Export {
        /// The backup folder
        backup: PathBuf,
        /// File to write (default: <backup folder>.bundle next to it)
        #[arg(long = "file")]
        file: Option<PathBuf>,
    },
    /// The repo moved to a new link: point its existing backup at the new one, so
    /// the next backup only downloads what's new instead of starting over
    ChangeSource {
        /// The repo's current link (as listed in the config), or its backup folder name
        from: String,
        /// The new link
        to: String,
        /// Don't check that the new link has the same history (for a repo whose
        /// history was rewritten on purpose)
        #[arg(long)]
        no_history_check: bool,
    },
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

    match cli.command {
        Command::Backup { url } => {
            let repo = RepoRef::parse(&url)?;
            if repo.is_github() {
                warn_no_token(&cfg);
            }
            let ok = backup_one(&cfg, &repo, &backup_dir).await;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Run => {
            warn_no_token(&cfg);
            let ok = run_pass(&cfg, &backup_dir).await?;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Daemon => {
            warn_no_token(&cfg);
            let every = cfg.monitor.interval_secs.max(60);
            println!("Running every {every}s. Press Ctrl+C to stop.");
            loop {
                if let Err(e) = run_pass(&cfg, &backup_dir).await {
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
            restore::restore(&cfg, &backup, &to, &opts).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Export { backup: b, file } => {
            let out = file.unwrap_or_else(|| default_export_path(&b));
            let written = backup::export_bundle(&b, &out, "").await?;
            println!("Wrote {}", written.display());
            println!(
                "Restore from it with: git clone --mirror \"{}\" restored.git",
                written.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::List => {
            list_backups(&backup_dir);
            Ok(ExitCode::SUCCESS)
        }
        Command::ChangeSource {
            from,
            to,
            no_history_check,
        } => {
            let old = match RepoRef::parse(&from) {
                Ok(r) => r,
                // A backup folder name: read the link from its manifest.
                Err(e) => {
                    let dir = backup_dir.join(&from);
                    let dir = if dir.is_dir() {
                        dir
                    } else {
                        PathBuf::from(&from)
                    };
                    match backup::read_manifest(&dir)
                        .ok()
                        .and_then(|m| m["source"].as_str().map(str::to_string))
                    {
                        Some(src) => RepoRef::parse(&src)?,
                        None => return Err(e),
                    }
                }
            };
            let write_to = config::write_path(cli.config.as_deref());
            let c = gh_backup::relocate::change_source(
                &write_to,
                &backup_dir,
                &old,
                &to,
                !no_history_check,
            )?;
            println!("{} now backs up from {}", c.old, c.new.web_url());
            if c.in_config {
                println!("  updated {}", write_to.display());
            } else {
                println!("  (it isn't in the config's list; only its backup folder was updated)");
            }
            if c.renamed {
                println!("  backup folder renamed to {}", c.folder.display());
            }
            if c.had_backup {
                println!(
                    "  the next backup reuses what's already saved and only downloads what's new{}",
                    if no_history_check {
                        ""
                    } else {
                        "; it first checks the new link has the same history"
                    }
                );
            } else {
                println!("  there was no backup on disk yet; the next backup is a full one");
            }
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

/// One monitoring + backup pass over the config's repos, printing progress.
/// Returns false if any repo failed to back up.
async fn run_pass(cfg: &Config, backup_dir: &Path) -> Result<bool> {
    if cfg.repos.is_empty() {
        bail!("no [[repos]] in the config file; see gh-backup.example.toml");
    }
    let r = runner::run_pass(cfg, backup_dir, &mut print_event).await?;
    println!("{} of {} repositories backed up", r.backed_up, r.total);
    Ok(r.failed == 0)
}

async fn backup_one(cfg: &Config, repo: &RepoRef, dir: &Path) -> bool {
    runner::backup_one(cfg, repo, dir, &mut print_event).await
}

fn print_event(e: Event) {
    match e {
        Event::BadUrl { url, error } => eprintln!("skipping {url}: {error}"),
        Event::Checked { .. } | Event::BackupStarted { .. } => {}
        Event::Skipped { repo, why } => println!("[{repo}] skipped, last backup kept: {why}"),
        Event::Frozen { repo } => println!("[{repo}] frozen, last backup kept"),
        Event::BackupDone { repo, summary: s } if s.unchanged => {
            println!(
                "[{repo}] unchanged since the last backup, nothing downloaded -> {}",
                s.path.display()
            );
        }
        Event::BackupDone { repo, summary: s } => {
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
        }
        Event::BackupFailed { repo, error } => eprintln!("[{repo}] error: {error}"),
    }
}

/// `<parent>/<folder name>.bundle`
fn default_export_path(b: &Path) -> PathBuf {
    let name = b
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "backup".into());
    b.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{name}.bundle"))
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

/// Warns once when GitHub repos will be backed up without a GitHub token.
fn warn_no_token(cfg: &Config) {
    let any_github = cfg.repos.is_empty()
        || cfg
            .repos
            .iter()
            .any(|r| RepoRef::parse(&r.url).is_ok_and(|r| r.is_github()));
    if any_github && cfg.github_token().is_none() {
        eprintln!(
            "note: no GITHUB_TOKEN set. Public repos still work, but GitHub allows only 60 API calls an hour \
             without one (about 6 per pull request), and private repos need it."
        );
    }
}
