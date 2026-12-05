//! gh-backup desktop app: see your backed-up repos at a glance, add and remove
//! them, freeze their backups, and run checks and backups with one click.
//!
//! Uses the same config file (gh-backup.toml), backup folder and status file
//! as the command-line tool, so the two can be used side by side.

// No console window behind the app on Windows, in debug builds too.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod logfile;
mod model;
mod settings;
mod worker;

use eframe::egui::{self, Align, Color32, Id, Layout, RichText, ScrollArea, TextEdit, Ui, Vec2};
use egui_extras::{Column, TableBuilder};
use gh_backup::config;
use gh_backup::repo_ref::RepoRef;
use model::{Health, Row, Snapshot};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use worker::{Job, JobKind, Level, Msg, TestKind, Worker};

fn main() -> eframe::Result {
    // Optional: `gh-backup-gui --config path/to/gh-backup.toml`
    let args: Vec<String> = std::env::args().collect();
    let cfg_arg = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    logfile::init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("gh-backup")
            .with_inner_size([1180.0, 720.0])
            .with_min_inner_size([760.0, 420.0]),
        ..Default::default()
    };
    let res = eframe::run_native(
        "gh-backup",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, cfg_arg)))),
    );
    match &res {
        Ok(()) => logfile::write("==== closed normally ===="),
        Err(e) => logfile::write(&format!("==== stopped with an error: {e} ====")),
    }
    res
}

struct LogLine {
    at: chrono::DateTime<chrono::Local>,
    level: Level,
    text: String,
}

struct App {
    cfg_arg: Option<PathBuf>,
    snap: Snapshot,
    worker: Worker,
    /// Repo key -> what's happening to it right now.
    busy: HashMap<String, &'static str>,
    /// Backup progress per repo key, while a backup runs.
    progress: HashMap<String, gh_backup::log::Progress>,
    /// Repos whose latest backup attempt failed (this session): when, and why.
    failed: HashMap<String, (chrono::DateTime<chrono::Utc>, String)>,
    /// Jobs sent to the worker and not finished yet.
    pending_jobs: usize,
    log: Vec<LogLine>,
    selected: Option<String>,
    add_text: String,
    add_error: Option<String>,
    filter: String,
    confirm_remove: Option<RepoRef>,
    remove_files_too: bool,
    /// Open "Change link" window, if any.
    change_link: Option<ChangeLinkForm>,
    auto_run: bool,
    next_auto: Instant,
    /// Open Settings window, if any.
    settings: Option<settings::Form>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, cfg_arg: Option<PathBuf>) -> Self {
        let snap = model::load(cfg_arg.as_deref(), None);
        let mut app = Self {
            worker: worker::start(cc.egui_ctx.clone()),
            cfg_arg,
            snap,
            busy: HashMap::new(),
            progress: HashMap::new(),
            failed: HashMap::new(),
            pending_jobs: 0,
            log: Vec::new(),
            selected: None,
            add_text: String::new(),
            add_error: None,
            filter: String::new(),
            confirm_remove: None,
            remove_files_too: false,
            change_link: None,
            auto_run: false,
            next_auto: Instant::now(),
            settings: None,
        };
        app.info(format!(
            "Config: {}{}",
            app.snap.config_path.display(),
            if app.snap.config_exists {
                ""
            } else {
                " (will be created when you add a repo)"
            }
        ));
        app.auto_run = app.snap.cfg.gui.auto_run;
        // A status check is one cheap API call per repo, so do it on open.
        if app.snap.cfg.gui.check_on_start && !app.auto_run {
            app.check_all();
        }
        app
    }

    fn reload(&mut self) {
        self.snap = model::load(self.cfg_arg.as_deref(), Some(&self.snap.cfg));
    }

    fn push_log(&mut self, level: Level, text: String) {
        let tag = match level {
            Level::Info => "info ",
            Level::Good => "ok   ",
            Level::Warn => "WARN ",
            Level::Error => "ERROR",
        };
        logfile::write(&format!("{tag} {text}"));
        self.log.push(LogLine {
            at: chrono::Local::now(),
            level,
            text,
        });
        if self.log.len() > 1000 {
            self.log.drain(..200);
        }
    }
    fn info(&mut self, text: String) {
        self.push_log(Level::Info, text);
    }
    fn error(&mut self, text: String) {
        self.push_log(Level::Error, text);
    }

    fn send(&mut self, kind: JobKind) {
        let job = Job {
            kind,
            cfg: self.snap.cfg.clone(),
            backup_dir: self.snap.backup_dir.clone(),
        };
        if self.worker.jobs.send(job).is_ok() {
            self.pending_jobs += 1;
        }
    }

    fn mark_queued(&mut self, repo: &RepoRef) {
        self.busy.entry(repo.key()).or_insert("Waiting…");
    }

    fn check_all(&mut self) {
        let repos: Vec<RepoRef> = self.snap.rows.iter().map(|r| r.repo.clone()).collect();
        if repos.is_empty() {
            return;
        }
        repos.iter().for_each(|r| self.mark_queued(r));
        self.send(JobKind::Check(repos));
    }

    fn check_one(&mut self, repo: RepoRef) {
        self.mark_queued(&repo);
        self.send(JobKind::Check(vec![repo]));
    }

    fn backup_one(&mut self, repo: RepoRef) {
        self.mark_queued(&repo);
        self.send(JobKind::Backup(repo));
    }

    fn run_all(&mut self) {
        if self.snap.rows.is_empty() {
            return;
        }
        let repos: Vec<RepoRef> = self.snap.rows.iter().map(|r| r.repo.clone()).collect();
        repos.iter().for_each(|r| self.mark_queued(r));
        self.send(JobKind::RunAll);
    }

    fn add_repo(&mut self) {
        let text = self.add_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        match config::add_repo(&self.snap.config_path, &text) {
            Ok(repo) => {
                self.info(format!("Added {repo}"));
                self.add_text.clear();
                self.add_error = None;
                self.reload();
                self.selected = Some(repo.key());
                self.check_one(repo);
            }
            Err(e) => self.add_error = Some(format!("{e:#}")),
        }
    }

    fn remove_repo(&mut self, repo: &RepoRef, delete_files: bool) {
        match config::remove_repo(&self.snap.config_path, repo) {
            Ok(_) => {
                let mut msg = format!("Removed {repo} from the list");
                if delete_files {
                    let p = self.snap.backup_dir.join(repo.dir_name());
                    match std::fs::remove_dir_all(&p) {
                        Ok(()) => msg.push_str(" and deleted its backup"),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => self.error(format!("Couldn't delete {}: {e}", p.display())),
                    }
                } else {
                    msg.push_str(" (its backup files were kept)");
                }
                self.info(msg);
                if self.selected.as_deref() == Some(&repo.key()) {
                    self.selected = None;
                }
                self.reload();
            }
            Err(e) => self.error(format!("Couldn't remove {repo}: {e:#}")),
        }
    }

    fn change_link(&mut self, repo: &RepoRef, new_url: &str, check_history: bool) -> bool {
        match gh_backup::relocate::change_source(
            &self.snap.config_path,
            &self.snap.backup_dir,
            repo,
            new_url,
            check_history,
        ) {
            Ok(c) => {
                let mut msg = format!("{} now backs up from {}", c.old, c.new.web_url());
                if c.renamed {
                    msg.push_str(&format!(
                        " (backup folder renamed to {})",
                        c.folder.file_name().unwrap_or_default().to_string_lossy()
                    ));
                }
                self.info(msg);
                let (old_key, new_key) = (c.old.key(), c.new.key());
                self.failed.remove(&old_key);
                if self.selected.as_deref() == Some(&old_key) {
                    self.selected = Some(new_key);
                }
                self.reload();
                let frozen = self
                    .snap
                    .rows
                    .iter()
                    .any(|r| r.key() == c.new.key() && r.frozen);
                if frozen {
                    self.info(format!(
                        "{} is frozen, so its backup stays as it is until you unfreeze it",
                        c.new
                    ));
                    self.check_one(c.new);
                } else {
                    if c.had_backup {
                        self.info(format!(
                            "Updating {} from the new link: only what's new is downloaded",
                            c.new
                        ));
                    }
                    self.check_one(c.new.clone());
                    self.backup_one(c.new);
                }
                true
            }
            Err(e) => {
                self.error(format!("Couldn't change the link of {repo}: {e:#}"));
                if let Some(f) = &mut self.change_link {
                    f.error = Some(format!("{e:#}"));
                }
                false
            }
        }
    }

    fn set_frozen(&mut self, repo: &RepoRef, frozen: bool) {
        match config::set_frozen(&self.snap.config_path, repo, frozen) {
            Ok(()) => {
                self.info(if frozen {
                    format!("Froze {repo}: its backup won't be updated until you unfreeze it")
                } else {
                    format!("Unfroze {repo}: it will be backed up again")
                });
                self.reload();
            }
            Err(e) => self.error(format!("Couldn't change {repo}: {e:#}")),
        }
    }

    fn drain_worker(&mut self) {
        while let Ok(m) = self.worker.msgs.try_recv() {
            match m {
                Msg::Busy(key, Some(what)) => {
                    self.busy.insert(key, what);
                }
                Msg::Busy(key, None) => {
                    self.busy.remove(&key);
                }
                Msg::Log(l, t) => self.push_log(l, t),
                Msg::Progress(key, Some(p)) => {
                    self.progress.insert(key, p);
                }
                Msg::Progress(key, None) => {
                    self.progress.remove(&key);
                }
                Msg::BackupResult(key, Ok(())) => {
                    self.failed.remove(&key);
                }
                Msg::BackupResult(key, Err(e)) => {
                    self.failed.insert(key, (chrono::Utc::now(), e));
                }
                Msg::TestResult(kind, res) => {
                    if let Some(f) = &mut self.settings {
                        let slot = match kind {
                            TestKind::GitHub => Some(&mut f.github_test),
                            TestKind::Discord => Some(&mut f.discord_test),
                            TestKind::Host(i) => f.host_tests.get_mut(i),
                        };
                        if let Some(slot) = slot {
                            *slot = settings::TestState::Done(res);
                        }
                    }
                }
                Msg::Finished => {
                    self.pending_jobs = self.pending_jobs.saturating_sub(1);
                    if self.pending_jobs == 0 {
                        self.busy.clear();
                        self.progress.clear();
                    }
                    self.reload();
                }
            }
        }
    }

    fn open_settings(&mut self) {
        self.settings = Some(settings::Form::new(config::Settings::from_config(
            &self.snap.cfg,
        )));
    }

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(form) = &mut self.settings else {
            return;
        };
        let env = settings::EnvOverrides::read();
        let colors = settings::Colors {
            good: GREEN,
            bad: RED,
            warn: AMBER,
        };
        let mut outcome = settings::Outcome::None;
        let resp = egui::Modal::new(Id::unique("settings")).show(ctx, |ui| {
            outcome = form.ui(ui, &env, colors);
        });
        // Clicking outside or Esc closes only when nothing would be lost.
        if resp.should_close() && !form.changed() {
            outcome = settings::Outcome::Cancel;
        }
        match outcome {
            settings::Outcome::None => {}
            settings::Outcome::Cancel => self.settings = None,
            settings::Outcome::TestGitHub => {
                form.github_test = settings::TestState::Running;
                self.worker
                    .test_github(form.s.github_token.trim().to_string());
            }
            settings::Outcome::TestHost(i) => {
                if let (Some(h), Some(t)) = (form.s.hosts.get(i), form.host_tests.get_mut(i)) {
                    *t = settings::TestState::Running;
                    self.worker
                        .test_host(i, h.host.clone(), h.kind, h.token.trim().to_string());
                }
            }
            settings::Outcome::TestDiscord => {
                form.discord_test = settings::TestState::Running;
                let dc = gh_backup::discord::DiscordConfig {
                    bot_token: Some(form.s.discord_bot_token.trim().to_string()),
                    channel_id: Some(form.s.discord_channel_id.trim().to_string()),
                    mention: None,
                    api_base: self.snap.cfg.discord.api_base.clone(),
                };
                self.worker.test_discord(dc);
            }
            settings::Outcome::OpenConfigFile => {
                let p = self.snap.config_path.clone();
                if !p.exists() {
                    let _ = config::save_settings(&p, &form.s);
                    self.reload();
                }
                if let Err(e) = model::open_path(&p) {
                    self.error(format!("Couldn't open the config file: {e}"));
                }
            }
            settings::Outcome::Save => {
                let s = form.s.clone();
                match config::save_settings(&self.snap.config_path, &s) {
                    Ok(()) => {
                        self.settings = None;
                        self.reload();
                        self.push_log(
                            Level::Good,
                            format!("Settings saved to {}", self.snap.config_path.display()),
                        );
                    }
                    Err(e) => self.error(format!("Couldn't save settings: {e:#}")),
                }
            }
        }
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(self.snap.cfg.monitor.interval_secs.max(60))
    }
}

// ---------------------------------------------------------------------------
// Drawing

const GREEN: Color32 = Color32::from_rgb(46, 160, 67);
const RED: Color32 = Color32::from_rgb(218, 54, 51);
const AMBER: Color32 = Color32::from_rgb(210, 153, 34);
const BLUE: Color32 = Color32::from_rgb(56, 139, 253);

fn muted(ui: &Ui) -> Color32 {
    ui.visuals().weak_text_color()
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.drain_worker();

        if self.auto_run && self.pending_jobs == 0 && Instant::now() >= self.next_auto {
            self.next_auto = Instant::now() + self.interval();
            self.run_all();
        }
        if self.auto_run {
            ui.ctx()
                .request_repaint_after(self.next_auto.saturating_duration_since(Instant::now()));
        }
        // Keep "5 min ago" labels fresh.
        ui.ctx().request_repaint_after(Duration::from_secs(30));

        egui::Panel::top("top")
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(12))
            .show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("log")
            .resizable(true)
            .default_size(150.0)
            .min_size(60.0)
            .show(ui, |ui| self.log_panel(ui));
        if self.selected.is_some() {
            egui::Panel::right("details")
                .resizable(true)
                .default_size(340.0)
                .min_size(260.0)
                .show(ui, |ui| self.details_panel(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| self.repo_table(ui));

        self.remove_dialog(ui.ctx());
        self.change_link_dialog(ui.ctx());
        self.settings_dialog(ui.ctx());
    }
}

impl App {
    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading(RichText::new("gh-backup").strong());
            ui.label(RichText::new("Git repository backups").color(muted(ui)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.pending_jobs > 0 {
                    ui.spinner();
                    ui.label(format!(
                        "Working… ({} job{} queued)",
                        self.pending_jobs,
                        if self.pending_jobs == 1 { "" } else { "s" }
                    ));
                }
            });
        });
        ui.add_space(6.0);

        // Add a repo
        ui.horizontal(|ui| {
            let edit = ui.add(
                TextEdit::singleline(&mut self.add_text)
                    .hint_text("Paste a repo link (GitHub, GitLab, Gitea, Forgejo or any git host) to back it up")
                    .desired_width(420.0),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if edit.changed() {
                self.add_error = None;
            }
            if ui
                .add_enabled(
                    !self.add_text.trim().is_empty(),
                    egui::Button::new("➕ Add repo"),
                )
                .clicked()
                || enter
            {
                self.add_repo();
            }
            if let Some(err) = &self.add_error {
                ui.label(RichText::new(err).color(RED));
            }
        });
        ui.add_space(4.0);

        // Actions
        ui.horizontal(|ui| {
            let has_rows = !self.snap.rows.is_empty();
            if ui
                .add_enabled(has_rows, egui::Button::new("🔄 Check all"))
                .on_hover_text(
                    "Ask each repo's host whether it is still up. Doesn't back anything up.",
                )
                .clicked()
            {
                self.check_all();
            }
            if ui
                .add_enabled(has_rows, egui::Button::new("💾 Back up all now"))
                .on_hover_text(
                    "Check every repo, then back up the ones that are up and not frozen. \
                     Down repos keep their last backup.",
                )
                .clicked()
            {
                self.run_all();
            }
            let every = model_interval_text(self.interval());
            let was = self.auto_run;
            ui.checkbox(
                &mut self.auto_run,
                format!("Back up automatically every {every} while open"),
            )
            .on_hover_text("Set the interval with [monitor] interval_secs in the config file.");
            if self.auto_run && !was {
                self.next_auto = Instant::now();
            }
            if self.auto_run && self.pending_jobs == 0 {
                let left = self.next_auto.saturating_duration_since(Instant::now());
                ui.label(
                    RichText::new(format!("next run in {}", model_interval_text(left)))
                        .color(muted(ui)),
                );
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .button("📁 Backup folder")
                    .on_hover_text(self.snap.backup_dir.display().to_string())
                    .clicked()
                {
                    let _ = std::fs::create_dir_all(&self.snap.backup_dir);
                    if let Err(e) = model::open_path(&self.snap.backup_dir) {
                        self.error(format!("Couldn't open the folder: {e}"));
                    }
                }
                if ui
                    .button("⚙ Settings")
                    .on_hover_text("Tokens, Discord alerts and schedule")
                    .clicked()
                {
                    self.open_settings();
                }
                if ui.button("⟳").on_hover_text("Reload from disk").clicked() {
                    self.reload();
                }
            });
        });

        // Warnings
        let token = self.snap.cfg.github_token().is_some()
            || !self.snap.rows.iter().any(|r| r.repo.is_github());
        let discord = self.snap.cfg.discord.resolve().is_some();
        if !token || !discord || !self.snap.problems.is_empty() || !self.snap.bad_urls.is_empty() {
            ui.add_space(6.0);
        }
        for p in &self.snap.problems {
            ui.label(RichText::new(format!("⚠ {p}")).color(RED));
        }
        for u in &self.snap.bad_urls {
            ui.label(
                RichText::new(format!(
                    "⚠ Can't read the repo link \"{u}\" in the config file"
                ))
                .color(AMBER),
            );
        }
        if !token {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(
                    "⚠ No GitHub token set. Public repos work, but GitHub allows only 60 requests an hour \
                     without one, and private repos need it.",
                ).color(AMBER));
                if ui.small_button("Add a token").clicked() {
                    self.open_settings();
                }
            });
        }
        if !discord {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(
                        "ℹ Discord alerts are off, so you won't be told when a repo goes down.",
                    )
                    .color(muted(ui)),
                );
                if ui.small_button("Set up Discord").clicked() {
                    self.open_settings();
                }
            });
        }
    }

    fn repo_table(&mut self, ui: &mut Ui) {
        if self.snap.rows.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                ui.heading("No repositories yet");
                ui.add_space(6.0);
                ui.label("Paste a repo link above and press Add repo to start backing it up.");
            });
            return;
        }

        // Summary + filter
        let (mut up, mut down, mut moved, mut unchecked, mut frozen) = (0, 0, 0, 0, 0);
        for r in &self.snap.rows {
            match model::health(r.known.as_ref()) {
                Health::Up => up += 1,
                Health::Down(_) => down += 1,
                Health::Moved(_) => moved += 1,
                Health::NotChecked => unchecked += 1,
            }
            if r.frozen {
                frozen += 1;
            }
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{} repositories", self.snap.rows.len())).strong());
            chip(ui, &format!("{up} up"), GREEN);
            if down > 0 {
                chip(ui, &format!("{down} down"), RED);
            }
            if moved > 0 {
                chip(ui, &format!("{moved} moved"), AMBER);
            }
            if unchecked > 0 {
                chip(ui, &format!("{unchecked} not checked"), muted(ui));
            }
            if frozen > 0 {
                chip(ui, &format!("{frozen} frozen"), BLUE);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    TextEdit::singleline(&mut self.filter)
                        .hint_text("🔍 Filter")
                        .desired_width(180.0),
                );
            });
        });
        ui.add_space(6.0);

        let filter = self.filter.trim().to_lowercase();
        let visible: Vec<usize> = (0..self.snap.rows.len())
            .filter(|&i| filter.is_empty() || self.snap.rows[i].key().contains(&filter))
            .collect();

        let mut actions: Vec<Action> = Vec::new();
        let row_h = 30.0;
        // With the details panel open, its buttons replace the row buttons.
        let compact = self.selected.is_some();
        // Otherwise the text in a row grabs the click meant to select the row.
        ui.style_mut().interaction.selectable_labels = false;
        let mut headers = vec![
            "Repository",
            "Status",
            "Last checked",
            "Last backup",
            "Size",
            "Freeze",
        ];
        if !compact {
            headers.push("");
        }
        {
            let mut tb = TableBuilder::new(ui)
                .striped(true)
                .sense(egui::Sense::click())
                .cell_layout(Layout::left_to_right(Align::Center))
                .column(
                    Column::initial(230.0)
                        .at_least(140.0)
                        .clip(true)
                        .resizable(true),
                )
                .column(
                    Column::initial(200.0)
                        .at_least(110.0)
                        .clip(true)
                        .resizable(true),
                )
                .column(Column::initial(105.0).at_least(80.0).resizable(true))
                .column(Column::initial(105.0).at_least(80.0).resizable(true))
                .column(Column::initial(70.0).at_least(55.0))
                .column(Column::initial(65.0).at_least(60.0));
            if !compact {
                tb = tb.column(Column::remainder().at_least(260.0));
            }
            tb.header(24.0, |mut h| {
                for t in headers {
                    h.col(|ui| {
                        ui.label(RichText::new(t).strong());
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, visible.len(), |mut tr| {
                    let row = &self.snap.rows[visible[tr.index()]];
                    let key = row.key();
                    let busy = self.busy.get(&key).copied();
                    tr.set_selected(self.selected.as_deref() == Some(key.as_str()));

                    tr.col(|ui| {
                        ui.label(RichText::new(row.repo.to_string()).strong());
                    });
                    tr.col(|ui| status_cell(ui, row, busy, self.progress.get(&key)));
                    tr.col(|ui| {
                        match row
                            .known
                            .as_ref()
                            .and_then(|k| model::unix_to_local(k.last_checked))
                        {
                            Some(t) => {
                                let t = t.to_utc();
                                ui.label(model::ago(t)).on_hover_text(model::exact(t));
                            }
                            None => {
                                ui.label(RichText::new("never").color(muted(ui)));
                            }
                        }
                    });
                    let failed = self.failed.get(&key);
                    tr.col(|ui| {
                        let current = row
                            .backup
                            .as_ref()
                            .and_then(|b| b.up_to_date_at.max(b.finished_at));
                        match current {
                            Some(t) => {
                                let mut hover = model::exact(t);
                                if let Some(b) = &row.backup
                                    && b.up_to_date_at.is_some_and(|u| Some(u) > b.finished_at)
                                    && let Some(f) = b.finished_at
                                {
                                    hover = format!(
                                        "Checked {}: nothing had changed since the backup taken {}",
                                        model::exact(t),
                                        model::exact(f)
                                    );
                                }
                                ui.label(model::ago(t)).on_hover_text(hover);
                            }
                            None if row.backup.is_some() => {
                                ui.label("yes");
                            }
                            None => {
                                ui.label(RichText::new("none yet").color(muted(ui)));
                            }
                        }
                        if let Some((when, err)) = failed {
                            ui.label(RichText::new("⚠ last try failed").color(RED))
                                .on_hover_text(format!(
                                    "The backup attempt {} failed, so the backup shown is the older one.\n\n{err}",
                                    model::ago(*when)
                                ));
                        }
                    });
                    tr.col(|ui| {
                        if let Some(b) = &row.backup {
                            ui.label(model::bytes(b.size_bytes));
                        } else {
                            ui.label(RichText::new("–").color(muted(ui)));
                        }
                    });
                    tr.col(|ui| {
                        let mut f = row.frozen;
                        if ui
                            .add_enabled(busy.is_none(), egui::Checkbox::without_text(&mut f))
                            .on_hover_text(FREEZE_HELP)
                            .changed()
                        {
                            actions.push(Action::Freeze(row.repo.clone(), f));
                        }
                    });
                    if !compact {
                        tr.col(|ui| {
                            let idle = busy.is_none();
                            if ui
                                .add_enabled(idle, egui::Button::new("Check"))
                                .on_hover_text("Check status now")
                                .clicked()
                            {
                                actions.push(Action::Check(row.repo.clone()));
                            }
                            if ui
                                .add_enabled(idle && !row.frozen, egui::Button::new("Back up"))
                                .on_hover_text(if row.frozen {
                                    "Frozen: unfreeze to back it up"
                                } else {
                                    "Back up now"
                                })
                                .clicked()
                            {
                                actions.push(Action::Backup(row.repo.clone()));
                            }
                            if ui
                                .add_enabled(row.backup.is_some(), egui::Button::new("Open"))
                                .on_hover_text("Open its backup folder")
                                .clicked()
                            {
                                actions.push(Action::Open(row.backup_path.clone()));
                            }
                            if ui
                                .add_enabled(idle, egui::Button::new("Remove"))
                                .on_hover_text("Remove from the list")
                                .clicked()
                            {
                                actions.push(Action::AskRemove(row.repo.clone()));
                            }
                        });
                    }

                    if tr.response().clicked() {
                        actions.push(Action::Select(key));
                    }
                });
            });
        }

        for a in actions {
            self.apply(a);
        }
    }

    fn apply(&mut self, a: Action) {
        match a {
            Action::Select(k) => {
                self.selected = if self.selected.as_deref() == Some(&k) {
                    None
                } else {
                    Some(k)
                }
            }
            Action::Check(r) => self.check_one(r),
            Action::Backup(r) => self.backup_one(r),
            Action::Export(r) => {
                self.mark_queued(&r);
                self.send(JobKind::Export(r));
            }
            Action::Freeze(r, f) => self.set_frozen(&r, f),
            Action::Open(p) => {
                if let Err(e) = model::open_path(&p) {
                    self.error(format!("Couldn't open {}: {e}", p.display()));
                }
            }
            Action::AskRemove(r) => {
                self.remove_files_too = false;
                self.confirm_remove = Some(r);
            }
            Action::AskChangeLink(r, suggested) => {
                self.change_link = Some(ChangeLinkForm {
                    text: suggested.unwrap_or_default(),
                    repo: r,
                    check_history: true,
                    error: None,
                });
            }
        }
    }

    fn details_panel(&mut self, ui: &mut Ui) {
        let Some(row) = self
            .snap
            .rows
            .iter()
            .find(|r| Some(r.key()) == self.selected)
        else {
            self.selected = None;
            return;
        };
        let mut actions = Vec::new();
        let busy = self.busy.get(&row.key()).copied();
        ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new(row.repo.to_string()).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("✖").on_hover_text("Close").clicked() {
                        actions.push(Action::Select(row.key()));
                    }
                });
            });
            ui.hyperlink_to(
                row.repo
                    .web_url()
                    .trim_start_matches("https://")
                    .to_string(),
                row.repo.web_url(),
            );
            if let Some(d) = row.backup.as_ref().and_then(|b| b.description.as_ref()) {
                ui.label(RichText::new(d).italics().color(muted(ui)));
            }
            ui.add_space(10.0);

            section(ui, "Status");
            status_cell(ui, row, busy, self.progress.get(&row.key()));
            if let Some(p) = self.progress.get(&row.key()) {
                progress_details(ui, p);
            }
            if let Some(k) = &row.known {
                ui.label(k.status.describe());
                if let gh_backup::monitor::RepoStatus::Moved { to } = &k.status {
                    let new_link = format!("{}/{}", row.repo.base_url(), to);
                    if ui
                        .add_enabled(busy.is_none(), egui::Button::new("🔗 Use the new link"))
                        .on_hover_text(format!(
                            "Back up from {new_link} from now on, keeping the existing backup"
                        ))
                        .clicked()
                    {
                        actions.push(Action::AskChangeLink(row.repo.clone(), Some(new_link)));
                    }
                }
                kv(
                    ui,
                    "Since",
                    model::unix_to_local(k.since).map(|t| {
                        let t = t.to_utc();
                        format!("{} ({})", model::exact(t), model::ago(t))
                    }),
                );
                kv(
                    ui,
                    "Last checked",
                    model::unix_to_local(k.last_checked).map(|t| {
                        let t = t.to_utc();
                        format!("{} ({})", model::exact(t), model::ago(t))
                    }),
                );
                if let Some(e) = &k.last_error {
                    ui.label(
                        RichText::new(format!("⚠ Last check couldn't tell: {e}")).color(AMBER),
                    );
                }
            } else {
                ui.label(RichText::new("Not checked yet.").color(muted(ui)));
            }
            ui.add_space(10.0);

            section(ui, "Latest backup");
            if let Some((when, err)) = self.failed.get(&row.key()) {
                ui.label(
                    RichText::new(format!(
                        "⚠ The backup attempt {} failed. What's shown below is the previous good backup, which was kept.",
                        model::ago(*when)
                    ))
                    .color(RED),
                );
                ui.label(RichText::new(err).small().color(RED));
                ui.add_space(4.0);
            }
            match &row.backup {
                Some(b) => {
                    kv(
                        ui,
                        "Taken",
                        b.finished_at
                            .map(|t| format!("{} ({})", model::exact(t), model::ago(t))),
                    );
                    if let Some(u) = b.up_to_date_at.filter(|u| Some(*u) > b.finished_at) {
                        kv(
                            ui,
                            "Still current",
                            Some(format!(
                                "checked {} ({}), nothing had changed",
                                model::exact(u),
                                model::ago(u)
                            )),
                        );
                    }
                    kv(ui, "Branches", Some(b.branches.to_string()));
                    kv(ui, "Tags", Some(b.tags.to_string()));
                    kv(ui, "Pull requests", Some(b.pulls.to_string()));
                    kv(
                        ui,
                        "Releases",
                        Some(format!("{} ({} files)", b.releases, b.release_files)),
                    );
                    kv(ui, "Default branch", b.default_branch.clone());
                    kv(ui, "Size on disk", Some(model::bytes(b.size_bytes)));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Folder").color(muted(ui)));
                        ui.label(
                            RichText::new(row.backup_path.display().to_string())
                                .monospace()
                                .small(),
                        );
                    });
                    for w in &b.warnings {
                        // Older backups stored long server errors; keep the
                        // panel tidy and put the full text on hover.
                        let short: String = w.lines().next().unwrap_or("").chars().take(110).collect();
                        let cut = short.len() < w.len();
                        let r = ui.label(
                            RichText::new(format!("⚠ {short}{}", if cut { "…" } else { "" }))
                                .color(AMBER),
                        );
                        if cut {
                            r.on_hover_text(w);
                        }
                    }
                }
                None => {
                    ui.label(RichText::new("No backup yet.").color(muted(ui)));
                }
            }
            ui.add_space(10.0);

            section(ui, "Updates");
            let mut f = row.frozen;
            if ui
                .add_enabled(
                    busy.is_none(),
                    egui::Checkbox::new(&mut f, "❄ Freeze this backup"),
                )
                .changed()
            {
                actions.push(Action::Freeze(row.repo.clone(), f));
            }
            ui.label(RichText::new(FREEZE_HELP).small().color(muted(ui)));
            ui.add_space(10.0);

            ui.horizontal_wrapped(|ui| {
                let idle = busy.is_none();
                if ui
                    .add_enabled(idle, egui::Button::new("🔄 Check now"))
                    .clicked()
                {
                    actions.push(Action::Check(row.repo.clone()));
                }
                if ui
                    .add_enabled(idle && !row.frozen, egui::Button::new("💾 Back up now"))
                    .clicked()
                {
                    actions.push(Action::Backup(row.repo.clone()));
                }
                if ui
                    .add_enabled(row.backup.is_some(), egui::Button::new("📁 Open folder"))
                    .clicked()
                {
                    actions.push(Action::Open(row.backup_path.clone()));
                }
                if ui
                    .add_enabled(
                        idle && row.backup.is_some(),
                        egui::Button::new("📦 Export as one file"),
                    )
                    .on_hover_text(
                        "Writes the git history as a single .bundle file in the exports folder, \
                         to copy or send somewhere. Restore it with: git clone --mirror <file>",
                    )
                    .clicked()
                {
                    actions.push(Action::Export(row.repo.clone()));
                }
                if ui
                    .add_enabled(idle, egui::Button::new("🔗 Change link…"))
                    .on_hover_text(
                        "The repo moved to a new address? Point this backup at it. The existing \
                         backup is kept and the next one only downloads what's new.",
                    )
                    .clicked()
                {
                    actions.push(Action::AskChangeLink(row.repo.clone(), None));
                }
                if ui
                    .add_enabled(
                        idle,
                        egui::Button::new(RichText::new("🗑 Remove").color(RED)),
                    )
                    .clicked()
                {
                    actions.push(Action::AskRemove(row.repo.clone()));
                }
            });
        });
        for a in actions {
            self.apply(a);
        }
    }

    fn log_panel(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Activity").strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("Clear").clicked() {
                    self.log.clear();
                }
                if let Some(p) = logfile::path()
                    && ui
                        .small_button("Log file")
                        .on_hover_text(format!(
                            "Open {}: everything shown here, kept across runs, plus details of any crash",
                            p.display()
                        ))
                        .clicked()
                    && let Err(e) = model::open_path(&p)
                {
                    self.error(format!("Couldn't open the log file: {e}"));
                }
            });
        });
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for l in &self.log {
                    let color = match l.level {
                        Level::Info => ui.visuals().text_color(),
                        Level::Good => GREEN,
                        Level::Warn => AMBER,
                        Level::Error => RED,
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(l.at.format("%H:%M:%S").to_string())
                                .monospace()
                                .color(muted(ui)),
                        );
                        ui.label(RichText::new(&l.text).color(color));
                    });
                }
            });
    }

    fn remove_dialog(&mut self, ctx: &egui::Context) {
        let Some(repo) = self.confirm_remove.clone() else {
            return;
        };
        let mut close = false;
        let mut confirm = false;
        let path = self.snap.backup_dir.join(repo.dir_name());
        let has_backup = path.join("manifest.json").exists();
        let resp = egui::Modal::new(Id::unique("remove")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(format!("Remove {repo}?"));
            ui.add_space(6.0);
            ui.label("It will no longer be checked or backed up.");
            if has_backup {
                ui.add_space(6.0);
                ui.checkbox(&mut self.remove_files_too, "Also delete its backup files");
                if self.remove_files_too {
                    ui.label(
                        RichText::new(format!(
                            "This permanently deletes {} and can't be undone.",
                            path.display()
                        ))
                        .color(RED),
                    );
                } else {
                    ui.label(
                        RichText::new(format!("The backup in {} is kept.", path.display()))
                            .color(muted(ui)),
                    );
                }
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let label = if self.remove_files_too {
                    "Remove and delete backup"
                } else {
                    "Remove"
                };
                if ui.button(RichText::new(label).color(RED)).clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
        if resp.should_close() {
            close = true;
        }
        if confirm {
            let delete = self.remove_files_too;
            self.confirm_remove = None;
            self.remove_repo(&repo, delete);
        } else if close {
            self.confirm_remove = None;
        }
    }
}

/// The "Change link" window's state.
struct ChangeLinkForm {
    repo: RepoRef,
    text: String,
    check_history: bool,
    error: Option<String>,
}

impl App {
    fn change_link_dialog(&mut self, ctx: &egui::Context) {
        let Some(form) = self.change_link.as_mut() else {
            return;
        };
        let repo = form.repo.clone();
        let backup_dir = self.snap.backup_dir.clone();
        let has_backup = backup_dir
            .join(repo.dir_name())
            .join("manifest.json")
            .exists();
        let mut close = false;
        let mut confirm = false;
        let resp = egui::Modal::new(Id::unique("change-link")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.heading(format!("Change the link of {repo}"));
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Now:").color(muted(ui)));
                ui.label(RichText::new(repo.web_url()).monospace());
            });
            ui.add_space(4.0);
            ui.label("New link:");
            let edit = ui.add(
                egui::TextEdit::singleline(&mut form.text)
                    .hint_text("https://host/owner/repo")
                    .desired_width(f32::INFINITY),
            );
            if edit.changed() {
                form.error = None;
            }
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let parsed = (!form.text.trim().is_empty()).then(|| RepoRef::parse(&form.text));
            let mut valid = false;
            match &parsed {
                Some(Ok(new)) if new.key() == repo.key() && new.web_url() == repo.web_url() => {
                    ui.label(RichText::new("That's the link it already uses.").color(muted(ui)));
                    // Still allowed: lets the history check be turned off
                    // after it stopped a backup.
                    valid = has_backup;
                }
                Some(Ok(new)) => {
                    valid = true;
                    let mut what = format!("Will back up {new}");
                    if new.host != repo.host {
                        what.push_str(&format!(" (moved from {} to {})", repo.host, new.host));
                    }
                    ui.label(RichText::new(what).color(GREEN));
                    if has_backup && new.dir_name() != repo.dir_name() {
                        ui.label(
                            RichText::new(format!(
                                "Its backup folder will be renamed to {}",
                                new.dir_name()
                            ))
                            .small()
                            .color(muted(ui)),
                        );
                    }
                }
                Some(Err(e)) => {
                    ui.label(RichText::new(format!("{e:#}")).color(RED));
                }
                None => {}
            }
            ui.add_space(6.0);
            if has_backup {
                ui.label(
                    RichText::new(
                        "The existing backup is kept and reused: the next backup only downloads \
                         new commits, and pull requests and release files that haven't changed \
                         are copied from it.",
                    )
                    .small()
                    .color(muted(ui)),
                );
                ui.add_space(4.0);
                ui.checkbox(
                    &mut form.check_history,
                    "Make sure the new link has the same history (recommended)",
                );
                ui.label(
                    RichText::new(if form.check_history {
                        "If the new link turns out to be a different repository, the next backup \
                         stops and your current backup is left untouched."
                    } else {
                        "Only turn this off if the repo's history was rewritten on purpose: the \
                         next backup will replace the current one with whatever the new link has."
                    })
                    .small()
                    .color(if form.check_history { muted(ui) } else { AMBER }),
                );
            } else {
                ui.label(
                    RichText::new("There's no backup on disk yet, so this only changes the link.")
                        .small()
                        .color(muted(ui)),
                );
            }
            if let Some(e) = &form.error {
                ui.add_space(4.0);
                ui.label(RichText::new(e).color(RED));
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(valid, egui::Button::new("Change link"))
                    .clicked()
                    || (enter && valid)
                {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
        if resp.should_close() {
            close = true;
        }
        if confirm {
            let (text, check) = (form.text.trim().to_string(), form.check_history);
            if self.change_link(&repo, &text, check) {
                self.change_link = None;
            }
        } else if close {
            self.change_link = None;
        }
    }
}

const FREEZE_HELP: &str = "Frozen repos keep their current backup exactly as it is: they are still checked \
(and you still get a Discord alert if they go down), but never backed up again until you unfreeze them.";

enum Action {
    Select(String),
    Check(RepoRef),
    Backup(RepoRef),
    Freeze(RepoRef, bool),
    Open(PathBuf),
    AskRemove(RepoRef),
    /// Open "Change link", optionally with a link filled in.
    AskChangeLink(RepoRef, Option<String>),
    Export(RepoRef),
}

fn status_cell(
    ui: &mut Ui,
    row: &Row,
    busy: Option<&'static str>,
    progress: Option<&gh_backup::log::Progress>,
) {
    if let (Some(_), Some(p)) = (busy, progress) {
        let text = match p.fraction {
            Some(f) => format!("{}/{} {} {:.0}%", p.step, p.steps, p.phase, f * 100.0),
            None => format!("{}/{} {}…", p.step, p.steps, p.phase),
        };
        let bar = egui::ProgressBar::new(p.fraction.unwrap_or(0.0))
            .desired_width(ui.available_width().clamp(120.0, 260.0))
            .text(RichText::new(text).small())
            .animate(p.fraction.is_none());
        let r = ui.add(bar);
        if !p.detail.is_empty() {
            r.on_hover_text(&p.detail);
        }
        return;
    }
    if let Some(what) = busy {
        ui.spinner();
        ui.label(RichText::new(what).color(BLUE));
        return;
    }
    let (color, text) = match model::health(row.known.as_ref()) {
        Health::Up => (GREEN, "Up".to_string()),
        Health::Down(why) => (RED, format!("Down ({why})")),
        Health::Moved(to) => (AMBER, format!("Moved → {to}")),
        Health::NotChecked => (muted(ui), "Not checked".to_string()),
    };
    let r = ui.label(RichText::new(format!("● {text}")).color(color).strong());
    if let Some(k) = &row.known {
        r.on_hover_text(k.status.describe());
        if k.last_error.is_some() {
            ui.label(RichText::new("⚠").color(AMBER))
                .on_hover_text(format!(
                    "The last check couldn't tell: {}",
                    k.last_error.as_deref().unwrap_or("")
                ));
        }
    }
    if row.frozen {
        ui.label(RichText::new("❄").color(BLUE))
            .on_hover_text("Frozen: backup isn't updated");
    }
}

/// The larger progress view in the repo's details panel.
fn progress_details(ui: &mut Ui, p: &gh_backup::log::Progress) {
    ui.add_space(6.0);
    ui.label(RichText::new(format!("Step {} of {}: {}", p.step, p.steps, p.phase)).strong());
    let mut bar = egui::ProgressBar::new(p.fraction.unwrap_or(0.0))
        .desired_width(ui.available_width().min(420.0))
        .animate(p.fraction.is_none());
    if let Some(f) = p.fraction {
        bar = bar.show_percentage().text(format!("{:.0}%", f * 100.0));
    }
    ui.add(bar);
    if !p.detail.is_empty() {
        ui.label(RichText::new(&p.detail).small().color(muted(ui)));
    }
}

fn chip(ui: &mut Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.15))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).strong());
        });
}

fn section(ui: &mut Ui, title: &str) {
    ui.label(RichText::new(title).strong().size(15.0));
    ui.add_space(2.0);
}

fn kv(ui: &mut Ui, k: &str, v: Option<String>) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(110.0, 18.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.label(RichText::new(k).color(muted(ui)));
            },
        );
        ui.label(v.unwrap_or_else(|| "–".into()));
    });
}

fn model_interval_text(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        s if s < 90 => format!("{s} s"),
        s if s < 3600 * 2 && s % 3600 != 0 => format!("{} min", s.div_ceil(60)),
        s if s % 3600 == 0 => {
            let h = s / 3600;
            if h == 1 {
                "hour".into()
            } else {
                format!("{h} hours")
            }
        }
        s => format!("{:.1} hours", s as f64 / 3600.0),
    }
}
