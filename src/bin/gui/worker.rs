//! Background thread that runs checks and backups one job at a time, so the
//! window never freezes. Talks to the window through two channels.

use gh_backup::config::Config;
use gh_backup::github::GitHub;
use gh_backup::monitor::RepoCheck;
use gh_backup::repo_ref::RepoRef;
use gh_backup::runner::{self, Event};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

#[derive(Clone, Debug)]
pub enum JobKind {
    /// Ask GitHub whether these repos are still up (no backup).
    Check(Vec<RepoRef>),
    /// Back up one repo now (even without checking first).
    Backup(RepoRef),
    /// Check everything, then back up every repo that is up and not frozen.
    RunAll,
}

pub struct Job {
    pub kind: JobKind,
    pub cfg: Config,
    pub backup_dir: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Good,
    Warn,
    Error,
}

pub enum Msg {
    /// A repo is being worked on (Some) or no longer (None).
    Busy(String, Option<&'static str>),
    Log(Level, String),
    /// Job finished: reload what's on disk.
    Finished,
}

pub struct Worker {
    pub jobs: Sender<Job>,
    pub msgs: Receiver<Msg>,
}

pub fn start(ctx: eframe::egui::Context) -> Worker {
    let (job_tx, job_rx) = channel::<Job>();
    let (msg_tx, msg_rx) = channel::<Msg>();
    std::thread::Builder::new()
        .name("gh-backup-worker".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            let send = |m: Msg| {
                let _ = msg_tx.send(m);
                ctx.request_repaint();
            };
            while let Ok(job) = job_rx.recv() {
                rt.block_on(run_job(job, &send));
                send(Msg::Finished);
            }
        })
        .expect("worker thread");
    Worker {
        jobs: job_tx,
        msgs: msg_rx,
    }
}

async fn run_job(job: Job, send: &(dyn Fn(Msg) + Sync)) {
    let gh = match GitHub::new(job.cfg.github_token()) {
        Ok(g) => g,
        Err(e) => return send(Msg::Log(Level::Error, format!("{e:#}"))),
    };
    let dir = &job.backup_dir;
    let mut on_event = |e: Event| handle_event(e, send);
    match job.kind {
        JobKind::Check(repos) => {
            for r in &repos {
                send(Msg::Busy(r.key(), Some("Checking…")));
            }
            match runner::check(&job.cfg, &gh, dir, &repos).await {
                Ok(checks) => {
                    for c in checks {
                        log_check(&c, send);
                    }
                }
                Err(e) => send(Msg::Log(Level::Error, format!("Check failed: {e:#}"))),
            }
            for r in &repos {
                send(Msg::Busy(r.key(), None));
            }
        }
        JobKind::Backup(repo) => {
            runner::backup_one(&gh, &repo, dir, &mut on_event).await;
        }
        JobKind::RunAll => {
            send(Msg::Log(Level::Info, "Checking all repositories…".into()));
            match runner::run_pass(&job.cfg, &gh, dir, &mut on_event).await {
                Ok(r) => send(Msg::Log(
                    if r.failed == 0 {
                        Level::Good
                    } else {
                        Level::Warn
                    },
                    format!(
                        "Pass finished: {} of {} backed up{}",
                        r.backed_up,
                        r.total,
                        if r.failed > 0 {
                            format!(", {} with problems", r.failed)
                        } else {
                            String::new()
                        }
                    ),
                )),
                Err(e) => send(Msg::Log(Level::Error, format!("{e:#}"))),
            }
        }
    }
}

fn log_check(c: &RepoCheck, send: &(dyn Fn(Msg) + Sync)) {
    use gh_backup::monitor::RepoStatus::*;
    let name = c.repo.full_name();
    let (lvl, text) = match &c.status {
        Up => (Level::Good, format!("{name} is up")),
        Moved { to } => (Level::Warn, format!("{name} moved to {to}")),
        Unknown { reason } => (Level::Warn, format!("Couldn't check {name}: {reason}")),
        down => (Level::Error, format!("{name} is DOWN: {}", down.describe())),
    };
    send(Msg::Log(lvl, text));
    if let Some(err) = &c.alert_error {
        send(Msg::Log(
            Level::Error,
            format!("Discord alert for {name} failed: {err}"),
        ));
    }
}

fn handle_event(e: Event, send: &(dyn Fn(Msg) + Sync)) {
    match e {
        Event::BadUrl { url, error } => {
            send(Msg::Log(Level::Error, format!("Skipped {url}: {error}")))
        }
        Event::Checked { check, .. } => log_check(&check, send),
        Event::Skipped { repo, why } => send(Msg::Log(
            Level::Warn,
            format!("{repo} not backed up, last backup kept: {why}"),
        )),
        Event::Frozen { repo } => send(Msg::Log(
            Level::Info,
            format!("{repo} is frozen, backup left as it is"),
        )),
        Event::BackupStarted { repo } => {
            send(Msg::Busy(repo.key(), Some("Backing up…")));
            send(Msg::Log(Level::Info, format!("Backing up {repo}…")));
        }
        Event::BackupDone { repo, summary: s } => {
            send(Msg::Busy(repo.key(), None));
            send(Msg::Log(
                Level::Good,
                format!(
                    "Backed up {repo}: {} branches, {} tags, {} pull requests, {} releases",
                    s.branches, s.tags, s.pulls, s.releases
                ),
            ));
            for w in s.warnings {
                send(Msg::Log(Level::Warn, format!("{repo}: {w}")));
            }
        }
        Event::BackupFailed { repo, error } => {
            send(Msg::Busy(repo.key(), None));
            send(Msg::Log(
                Level::Error,
                format!("Backup of {repo} failed: {error}"),
            ));
        }
    }
}
