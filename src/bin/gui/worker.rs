//! Background thread that runs checks and backups one job at a time, so the
//! window never freezes. Talks to the window through two channels.

use gh_backup::config::Config;
use gh_backup::discord::{DiscordConfig, DiscordNotifier};
use gh_backup::github::GitHub;
use gh_backup::monitor::RepoCheck;
use gh_backup::repo_ref::RepoRef;
use gh_backup::runner::{self, Event};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

#[derive(Clone, Debug)]
pub enum JobKind {
    /// Ask each repo's host whether it is still up (no backup).
    Check(Vec<RepoRef>),
    /// Back up one repo now (even without checking first).
    Backup(RepoRef),
    /// Write a repo's backed-up history as one .bundle file in `<backup folder>/exports`.
    Export(RepoRef),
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
    /// A backup ended: Ok, or the error. (key, result)
    BackupResult(String, Result<(), String>),
    /// A repo's backup progress (None: finished, remove the bar).
    Progress(String, Option<gh_backup::log::Progress>),
    /// Result of a "Test" button in Settings.
    TestResult(TestKind, Result<String, String>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TestKind {
    GitHub,
    Discord,
    /// Row `i` of "Other git hosts".
    Host(usize),
}

pub struct Worker {
    pub jobs: Sender<Job>,
    pub msgs: Receiver<Msg>,
    msg_tx: Sender<Msg>,
    ctx: eframe::egui::Context,
}

impl Worker {
    /// Runs a settings test on its own thread so it never waits behind a long backup.
    pub fn test_github(&self, token: String) {
        self.spawn_test(TestKind::GitHub, async move {
            let gh = GitHub::new(Some(token)).map_err(|e| format!("{e:#}"))?;
            let user = gh.get_json("/user").await.map_err(|e| {
                let e = format!("{e:#}");
                if e.contains("401") {
                    "GitHub rejected the token (it may be wrong, expired or revoked)".to_string()
                } else {
                    e
                }
            })?;
            Ok(format!(
                "Works: signed in as {}",
                user["login"].as_str().unwrap_or("?")
            ))
        });
    }

    pub fn test_host(
        &self,
        i: usize,
        host: String,
        kind: Option<gh_backup::forge::ForgeKind>,
        token: String,
    ) {
        self.spawn_test(TestKind::Host(i), async move {
            gh_backup::forge::test_token(&host, kind, &token)
                .await
                .map_err(|e| format!("{e:#}"))
        });
    }

    pub fn test_discord(&self, cfg: DiscordConfig) {
        self.spawn_test(TestKind::Discord, async move {
            let n = DiscordNotifier::new(&cfg).map_err(|e| format!("{e:#}"))?;
            n.send_test().await.map_err(|e| format!("{e:#}"))?;
            Ok("Works: a test message was posted in the channel".into())
        });
    }

    fn spawn_test(
        &self,
        kind: TestKind,
        fut: impl std::future::Future<Output = Result<String, String>> + Send + 'static,
    ) {
        let tx = self.msg_tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(fut));
            let _ = tx.send(Msg::TestResult(kind, res));
            ctx.request_repaint();
        });
    }
}

pub fn start(ctx: eframe::egui::Context) -> Worker {
    let (job_tx, job_rx) = channel::<Job>();
    let (msg_tx, msg_rx) = channel::<Msg>();
    let worker = Worker {
        jobs: job_tx,
        msgs: msg_rx,
        msg_tx: msg_tx.clone(),
        ctx: ctx.clone(),
    };
    // Progress from backups and checks ("cloning full git history", retries,
    // rate-limit waits) goes to the Activity panel too.
    {
        let tx = msg_tx.clone();
        let ctx = ctx.clone();
        gh_backup::log::set_sink(move |level, line| {
            let level = match level {
                gh_backup::log::Level::Info => Level::Info,
                gh_backup::log::Level::Warn => Level::Warn,
            };
            let _ = tx.send(Msg::Log(level, line.to_string()));
            ctx.request_repaint();
        });
    }
    {
        let tx = msg_tx.clone();
        let ctx = ctx.clone();
        gh_backup::log::set_progress_sink(move |p, key| {
            let _ = tx.send(Msg::Progress(key.to_string(), p.cloned()));
            ctx.request_repaint();
        });
    }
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
                // A bug in one job must not kill the worker (the app would then
                // never finish another job). The crash itself is in the log file.
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rt.block_on(run_job(job, &send))
                }));
                if res.is_err() {
                    send(Msg::Log(
                        Level::Error,
                        "Internal error: the job stopped unexpectedly. Details are in gh-backup-gui.log (Log file button)."
                            .into(),
                    ));
                }
                send(Msg::Finished);
            }
        })
        .expect("worker thread");
    worker
}

async fn run_job(job: Job, send: &(dyn Fn(Msg) + Sync)) {
    let dir = &job.backup_dir;
    let mut on_event = |e: Event| handle_event(e, send);
    match job.kind {
        JobKind::Check(repos) => {
            for r in &repos {
                send(Msg::Busy(r.key(), Some("Checking…")));
            }
            match runner::check(&job.cfg, dir, &repos).await {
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
            runner::backup_one(&job.cfg, &repo, dir, &mut on_event).await;
        }
        JobKind::Export(repo) => {
            let key = repo.key();
            send(Msg::Busy(key.clone(), Some("Exporting…")));
            let out = dir.join("exports").join(format!(
                "{}-{}.bundle",
                repo.dir_name(),
                chrono::Local::now().format("%Y-%m-%d")
            ));
            match gh_backup::backup::export_bundle(&dir.join(repo.dir_name()), &out, &key).await {
                Ok(p) => {
                    send(Msg::Log(
                        Level::Good,
                        format!("Exported {repo} as one file: {}", p.display()),
                    ));
                    let _ = crate::model::open_path(p.parent().unwrap_or(dir));
                }
                Err(e) => send(Msg::Log(
                    Level::Error,
                    format!("Export of {repo} failed: {e:#}"),
                )),
            }
            send(Msg::Busy(key, None));
        }
        JobKind::RunAll => {
            send(Msg::Log(Level::Info, "Checking all repositories…".into()));
            match runner::run_pass(&job.cfg, dir, &mut on_event).await {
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
            send(Msg::BackupResult(repo.key(), Ok(())));
            if s.unchanged {
                send(Msg::Log(
                    Level::Good,
                    format!("{repo} is unchanged since the last backup; nothing downloaded"),
                ));
                return;
            }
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
            send(Msg::BackupResult(repo.key(), Err(error.clone())));
            send(Msg::Log(
                Level::Error,
                format!("Backup of {repo} failed: {error}"),
            ));
        }
    }
}
