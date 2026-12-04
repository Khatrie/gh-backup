//! The Settings window: GitHub token, tokens for other git hosts, Discord bot
//! and check interval, with
//! buttons to the pages where the tokens are made and to test them.

use base64::Engine;
use eframe::egui::{self, Color32, OpenUrl, RichText, TextEdit, Ui};
use gh_backup::config::{HostSetting, Settings};
use gh_backup::forge::ForgeKind;

const GITHUB_NEW_TOKEN: &str = "https://github.com/settings/personal-access-tokens/new";
const GITHUB_NEW_CLASSIC: &str =
    "https://github.com/settings/tokens/new?description=gh-backup&scopes=repo";
const DISCORD_PORTAL: &str = "https://discord.com/developers/applications";
const DISCORD_CHANNEL_ID_HELP: &str = "https://support.discord.com/hc/en-us/articles/206346498-Where-can-I-find-my-User-Server-Message-ID";
/// Send Messages (2048) + Embed Links (16384).
const DISCORD_BOT_PERMISSIONS: u32 = 18432;

pub struct Form {
    pub s: Settings,
    /// What was loaded, to tell whether anything changed.
    original: Settings,
    show_github: bool,
    show_discord: bool,
    pub github_test: TestState,
    pub discord_test: TestState,
    /// One per row of `s.hosts`.
    pub host_tests: Vec<TestState>,
    show_host: Vec<bool>,
}

#[derive(Default)]
pub enum TestState {
    #[default]
    Idle,
    Running,
    Done(Result<String, String>),
}

pub enum Outcome {
    None,
    Save,
    Cancel,
    TestGitHub,
    TestHost(usize),
    TestDiscord,
    OpenConfigFile,
}

impl Form {
    pub fn new(s: Settings) -> Self {
        Self {
            original: s.clone(),
            s,
            show_github: false,
            show_discord: false,
            github_test: TestState::Idle,
            discord_test: TestState::Idle,
            host_tests: Vec::new(),
            show_host: Vec::new(),
        }
    }

    /// "Other git hosts": one row per host with type, token and Test.
    fn hosts_ui(&mut self, ui: &mut Ui, colors: Colors) -> Option<Outcome> {
        let mut out = None;
        let n = self.s.hosts.len();
        self.host_tests.resize_with(n, TestState::default);
        self.show_host.resize(n, false);
        section(ui, "Other git hosts");
        ui.label(
            "Repos on GitLab, Gitea, Forgejo or any other git server work without setup when they are public.              Add a host here to give it a token (for private repos or higher limits), or to set its type if              it isn't recognised.",
        );
        ui.add_space(4.0);
        let mut remove = None;
        for i in 0..n {
            let id = ui.scope_id().with(("host", i));
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(520.0);
                let h: &mut HostSetting = &mut self.s.hosts[i];
                ui.horizontal(|ui| {
                    ui.label("Host");
                    ui.add(
                        TextEdit::singleline(&mut h.host)
                            .hint_text("git.example.com")
                            .desired_width(200.0),
                    );
                    egui::ComboBox::from_id_salt(id.with("kind"))
                        .selected_text(
                            h.kind
                                .map(ForgeKind::label)
                                .unwrap_or("Detect automatically"),
                        )
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut h.kind, None, "Detect automatically");
                            for k in ForgeKind::ALL {
                                let label = if k == ForgeKind::GitHub {
                                    "GitHub Enterprise"
                                } else {
                                    k.label()
                                };
                                ui.selectable_value(&mut h.kind, Some(k), label);
                            }
                        });
                    if ui
                        .small_button("🗑")
                        .on_hover_text("Remove this host")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                });
                secret_field(
                    ui,
                    &mut h.token,
                    &mut self.show_host[i],
                    "Access token (optional)",
                );
                ui.horizontal_wrapped(|ui| {
                    let host = gh_backup::config::host_name(&h.host);
                    if let Some(url) = new_token_url(&host, h.kind)
                        && ui
                            .button(format!("🌐 Create a token on {host}"))
                            .on_hover_text(&url)
                            .clicked()
                    {
                        open(ui, &url);
                    }
                    let can_test = !host.is_empty()
                        && !h.token.trim().is_empty()
                        && h.kind != Some(ForgeKind::Plain)
                        && !matches!(self.host_tests[i], TestState::Running);
                    if ui
                        .add_enabled(can_test, egui::Button::new("Test"))
                        .clicked()
                    {
                        out = Some(Outcome::TestHost(i));
                    }
                });
                test_line(ui, &self.host_tests[i], colors);
            });
        }
        if let Some(i) = remove {
            self.s.hosts.remove(i);
            self.host_tests.remove(i);
            self.show_host.remove(i);
        }
        if ui.button("➕ Add a host").clicked() {
            self.s.hosts.push(HostSetting::default());
        }
        hint(
            ui,
            "A read-only token is enough. Gitea/Forgejo: Settings > Applications > Generate New Token, with              repository and issue Read access. GitLab: Preferences > Access tokens, with the read_api and              read_repository scopes. Hosts without a token are saved only if a type is chosen.",
        );
        out
    }

    pub fn changed(&self) -> bool {
        self.s != self.original
    }

    pub fn ui(&mut self, ui: &mut Ui, env: &EnvOverrides, colors: Colors) -> Outcome {
        let mut out = Outcome::None;
        ui.set_width(560.0);
        ui.heading("Settings");
        ui.add_space(8.0);

        egui::ScrollArea::vertical()
            .max_height(ui.ctx().content_rect().height() - 160.0)
            .show(ui, |ui| {
                // ---- GitHub
                section(ui, "GitHub token");
                ui.label(
                    "Needed for private repos. Recommended for public ones too: without it GitHub \
                     allows only 60 requests an hour (a repo with many pull requests needs more).",
                );
                ui.add_space(4.0);
                secret_field(ui, &mut self.s.github_token, &mut self.show_github, "github_pat_… or ghp_…");
                if env.github {
                    ui.label(
                        RichText::new(
                            "The GITHUB_TOKEN environment variable is set on this computer, so it is used instead of this.",
                        )
                        .color(colors.warn),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("🌐 Create a token on GitHub")
                        .on_hover_text(GITHUB_NEW_TOKEN)
                        .clicked()
                    {
                        open(ui, GITHUB_NEW_TOKEN);
                    }
                    if ui
                        .small_button("or a classic token")
                        .on_hover_text(format!(
                            "{GITHUB_NEW_CLASSIC}\nSimpler: one 'repo' box, works for every repo you can see."
                        ))
                        .clicked()
                    {
                        open(ui, GITHUB_NEW_CLASSIC);
                    }
                    let can_test = !self.s.github_token.trim().is_empty()
                        && !matches!(self.github_test, TestState::Running);
                    if ui.add_enabled(can_test, egui::Button::new("Test")).clicked() {
                        out = Outcome::TestGitHub;
                    }
                });
                hint(
                    ui,
                    "On the GitHub page: give it a name, pick an expiry, under Repository access choose \
                     \"All repositories\" (or \"Public repositories\" if you only back up public ones), \
                     then under Permissions set Contents, Pull requests and Metadata to Read-only. \
                     Generate, copy the token and paste it above.",
                );
                test_line(ui, &self.github_test, colors);
                ui.add_space(14.0);

                // ---- Other hosts
                if let Some(o) = self.hosts_ui(ui, colors) {
                    out = o;
                }
                ui.add_space(14.0);

                // ---- Discord
                section(ui, "Discord alerts");
                ui.label("A Discord bot posts in a channel when a repo goes down, and again when it's back.");
                ui.add_space(4.0);
                ui.label(RichText::new("Bot token").strong());
                secret_field(ui, &mut self.s.discord_bot_token, &mut self.show_discord, "Bot token from the Developer Portal");
                let app_id = bot_application_id(&self.s.discord_bot_token);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("🌐 Open the Discord Developer Portal")
                        .on_hover_text(DISCORD_PORTAL)
                        .clicked()
                    {
                        open(ui, DISCORD_PORTAL);
                    }
                    let invite = app_id.as_ref().map(|id| {
                        format!(
                            "https://discord.com/oauth2/authorize?client_id={id}&scope=bot&permissions={DISCORD_BOT_PERMISSIONS}"
                        )
                    });
                    if ui
                        .add_enabled(invite.is_some(), egui::Button::new("➕ Add the bot to my server"))
                        .on_hover_text(match &invite {
                            Some(u) => u.clone(),
                            None => "Paste the bot token first".into(),
                        })
                        .on_disabled_hover_text("Paste the bot token first")
                        .clicked()
                        && let Some(u) = invite
                    {
                        open(ui, &u);
                    }
                });
                hint(
                    ui,
                    "In the portal: New Application, give it a name, then open Bot and press Reset Token. \
                     Copy the token and paste it above. Then press \"Add the bot to my server\" and pick your server.",
                );
                ui.add_space(6.0);

                ui.label(RichText::new("Channel ID").strong());
                ui.add(
                    TextEdit::singleline(&mut self.s.discord_channel_id)
                        .hint_text("e.g. 123456789012345678")
                        .desired_width(260.0),
                );
                let bad_channel = !self.s.discord_channel_id.trim().is_empty()
                    && !self.s.discord_channel_id.trim().chars().all(|c| c.is_ascii_digit());
                if bad_channel {
                    ui.label(RichText::new("A channel ID is only digits.").color(colors.bad));
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .small_button("How do I find the channel ID?")
                        .on_hover_text(DISCORD_CHANNEL_ID_HELP)
                        .clicked()
                    {
                        open(ui, DISCORD_CHANNEL_ID_HELP);
                    }
                });
                hint(
                    ui,
                    "In Discord: Settings > Advanced > turn on Developer Mode. Then right-click the channel and choose Copy Channel ID.",
                );
                ui.add_space(6.0);

                ui.label(RichText::new("Ping (optional)").strong());
                ui.add(
                    TextEdit::singleline(&mut self.s.discord_mention)
                        .hint_text("<@your user ID> or <@&role ID>")
                        .desired_width(260.0),
                );
                hint(ui, "Added to \"repo is down\" alerts so you get a notification.");
                if env.discord {
                    ui.label(
                        RichText::new(
                            "DISCORD_BOT_TOKEN or DISCORD_CHANNEL_ID is set as an environment variable on this computer and is used instead of the value here.",
                        )
                        .color(colors.warn),
                    );
                }
                ui.add_space(4.0);
                let can_test = !self.s.discord_bot_token.trim().is_empty()
                    && !self.s.discord_channel_id.trim().is_empty()
                    && !bad_channel
                    && !matches!(self.discord_test, TestState::Running);
                if ui
                    .add_enabled(can_test, egui::Button::new("Send a test message"))
                    .on_disabled_hover_text("Fill in the bot token and channel ID first")
                    .clicked()
                {
                    out = Outcome::TestDiscord;
                }
                test_line(ui, &self.discord_test, colors);
                ui.add_space(14.0);

                // ---- Backups
                section(ui, "Backup folder");
                ui.add(
                    TextEdit::singleline(&mut self.s.backup_dir)
                        .hint_text(format!("Default: {}", env.default_backup_dir))
                        .desired_width(520.0),
                );
                hint(
                    ui,
                    "Leave empty to use the default folder shown. If you change it, existing backups \
                     stay where they are: move them yourself if you want to keep them together.",
                );
                ui.add_space(14.0);

                // ---- Schedule
                section(ui, "Schedule");
                ui.horizontal(|ui| {
                    ui.label("Check and back up every");
                    let mut mins = (self.s.interval_secs / 60).max(1);
                    if ui
                        .add(egui::DragValue::new(&mut mins).range(1..=10_080).suffix(" min"))
                        .changed()
                    {
                        self.s.interval_secs = mins * 60;
                    }
                });
                hint(
                    ui,
                    "Used by \"Back up automatically\" in this app and by `gh-backup daemon`.",
                );
                ui.horizontal(|ui| {
                    ui.label("Before a \"repo is down\" alert, check again after");
                    ui.add(
                        egui::DragValue::new(&mut self.s.recheck_delay_secs)
                            .range(0..=3600)
                            .suffix(" s"),
                    );
                });
                hint(ui, "Avoids false alarms from short hiccups on the host. 0 alerts straight away.");
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Downloads at the same time");
                    ui.add(egui::DragValue::new(&mut self.s.parallel_downloads).range(1..=32));
                });
                hint(
                    ui,
                    "How many requests go to a host at once while backing up (pull requests and list pages). \
                     Higher is faster; lower it if a small self-hosted server struggles. Default 8.",
                );
                ui.checkbox(&mut self.s.auto_run, "Turn on \"Back up automatically\" when the app opens");
                ui.checkbox(&mut self.s.check_on_start, "Check every repo's status when the app opens");
                ui.add_space(10.0);
                ui.label(
                    RichText::new(
                        "🔒 Tokens are saved in gh-backup.toml on this computer. Anyone who can read that file can use them, so don't share it.",
                    )
                    .small()
                    .color(ui.visuals().weak_text_color()),
                );
            });

        ui.add_space(10.0);
        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.changed(),
                    egui::Button::new(RichText::new("Save").strong()),
                )
                .clicked()
            {
                out = Outcome::Save;
            }
            if ui.button("Cancel").clicked() {
                out = Outcome::Cancel;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("Open config file")
                    .on_hover_text("For settings not shown here, like the backup folder")
                    .clicked()
                {
                    out = Outcome::OpenConfigFile;
                }
            });
        });
        out
    }
}

/// The page where a token is made, for hosts whose type is known or guessable.
fn new_token_url(host: &str, kind: Option<ForgeKind>) -> Option<String> {
    if host.is_empty() {
        return None;
    }
    let kind = kind.or(match host {
        "gitlab.com" => Some(ForgeKind::GitLab),
        "codeberg.org" => Some(ForgeKind::Gitea),
        _ => None,
    })?;
    match kind {
        ForgeKind::Gitea => Some(format!("https://{host}/user/settings/applications")),
        ForgeKind::GitLab => Some(format!(
            "https://{host}/-/user_settings/personal_access_tokens"
        )),
        ForgeKind::GitHub => Some(format!("https://{host}/settings/tokens")),
        ForgeKind::Plain => None,
    }
}

pub struct EnvOverrides {
    pub github: bool,
    pub discord: bool,
    pub default_backup_dir: String,
}

impl EnvOverrides {
    pub fn read() -> Self {
        let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.trim().is_empty());
        Self {
            github: set("GITHUB_TOKEN"),
            discord: set("DISCORD_BOT_TOKEN") || set("DISCORD_CHANNEL_ID"),
            default_backup_dir: gh_backup::config::exe_dir()
                .join("backups")
                .display()
                .to_string(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Colors {
    pub good: Color32,
    pub bad: Color32,
    pub warn: Color32,
}

/// A Discord bot token starts with the bot's ID in base64, which is also the
/// application ID the invite link needs.
pub fn bot_application_id(token: &str) -> Option<String> {
    let first = token.trim().split('.').next()?;
    let engines = [
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ];
    engines.iter().find_map(|e| {
        let bytes = e.decode(first.trim_end_matches('=')).ok()?;
        let id = String::from_utf8(bytes).ok()?;
        (id.len() >= 15 && id.chars().all(|c| c.is_ascii_digit())).then_some(id)
    })
}

fn open(ui: &Ui, url: &str) {
    ui.ctx().open_url(OpenUrl::new_tab(url));
}

fn section(ui: &mut Ui, title: &str) {
    ui.label(RichText::new(title).strong().size(16.0));
    ui.add_space(2.0);
}

fn hint(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .size(12.5)
            .color(ui.visuals().weak_text_color()),
    );
}

fn secret_field(ui: &mut Ui, value: &mut String, show: &mut bool, hint_text: &str) {
    ui.horizontal(|ui| {
        ui.add(
            TextEdit::singleline(value)
                .password(!*show)
                .hint_text(hint_text)
                .desired_width(420.0),
        );
        if ui
            .small_button(if *show { "Hide" } else { "Show" })
            .clicked()
        {
            *show = !*show;
        }
    });
}

fn test_line(ui: &mut Ui, t: &TestState, colors: Colors) {
    match t {
        TestState::Idle => {}
        TestState::Running => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Testing…");
            });
        }
        TestState::Done(Ok(m)) => {
            ui.label(RichText::new(format!("✔ {m}")).color(colors.good));
        }
        TestState::Done(Err(e)) => {
            ui.label(RichText::new(format!("✖ {e}")).color(colors.bad));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_id_from_bot_token() {
        // "123456789012345678" in base64 without padding, plus fake parts.
        let tok = "MTIzNDU2Nzg5MDEyMzQ1Njc4.GxYz12.abcdefghijklmnopqrstuvwxyz";
        assert_eq!(
            bot_application_id(tok).as_deref(),
            Some("123456789012345678")
        );
        assert_eq!(bot_application_id("not a token"), None);
        assert_eq!(bot_application_id(""), None);
    }
}
