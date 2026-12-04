//! Minimal Discord bot client: posts messages (with an embed) to one channel
//! through the Discord REST API. No gateway connection is needed just to send.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

pub const DEFAULT_API_BASE: &str = "https://discord.com/api/v10";

/// The `[discord]` table of gh-backup.toml.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DiscordConfig {
    /// Bot token from the Discord developer portal. Env DISCORD_BOT_TOKEN overrides.
    pub bot_token: Option<String>,
    /// Channel to post alerts in (enable Developer Mode, right-click channel, Copy ID).
    /// Env DISCORD_CHANNEL_ID overrides.
    pub channel_id: Option<String>,
    /// Optional text prepended to down alerts, e.g. "<@123>" or "<@&456>" to ping someone.
    pub mention: Option<String>,
    /// Only for tests; defaults to the real Discord API.
    pub api_base: Option<String>,
}

impl DiscordConfig {
    /// Apply env overrides. Returns None when alerting is not configured.
    pub fn resolve(&self) -> Option<DiscordConfig> {
        let mut c = self.clone();
        if let Ok(v) = std::env::var("DISCORD_BOT_TOKEN")
            && !v.is_empty()
        {
            c.bot_token = Some(v);
        }
        if let Ok(v) = std::env::var("DISCORD_CHANNEL_ID")
            && !v.is_empty()
        {
            c.channel_id = Some(v);
        }
        match (&c.bot_token, &c.channel_id) {
            (Some(t), Some(ch)) if !t.is_empty() && !ch.is_empty() => Some(c),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Severity {
    Down,
    Recovered,
    Info,
}

impl Severity {
    fn color(self) -> u32 {
        match self {
            Severity::Down => 0xD93F0B,
            Severity::Recovered => 0x2DA44E,
            Severity::Info => 0xBF8700,
        }
    }
}

/// One alert to post.
#[derive(Debug, Clone)]
pub struct Alert {
    pub severity: Severity,
    pub title: String,
    pub url: Option<String>,
    pub description: String,
    pub fields: Vec<(String, String)>,
}

pub struct DiscordNotifier {
    http: reqwest::Client,
    api_base: String,
    token: String,
    channel_id: String,
    mention: Option<String>,
}

impl DiscordNotifier {
    /// Build from an already-resolved config (see [`DiscordConfig::resolve`]).
    pub fn new(cfg: &DiscordConfig) -> Result<Self> {
        let token = cfg
            .bot_token
            .clone()
            .context("discord.bot_token is not set")?;
        let channel_id = cfg
            .channel_id
            .clone()
            .context("discord.channel_id is not set")?;
        let http = reqwest::Client::builder()
            // Discord asks bots to identify with this User-Agent shape.
            .user_agent(concat!(
                "DiscordBot (https://github.com/Khatrie/gh-backup, ",
                env!("CARGO_PKG_VERSION"),
                ")"
            ))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            api_base: cfg
                .api_base
                .clone()
                .unwrap_or_else(|| DEFAULT_API_BASE.to_string()),
            token,
            channel_id,
            mention: cfg.mention.clone().filter(|m| !m.is_empty()),
        })
    }

    pub async fn send(&self, alert: &Alert) -> Result<()> {
        let mut embed = json!({
            "title": truncate(&alert.title, 256),
            "description": truncate(&alert.description, 4000),
            "color": alert.severity.color(),
            "fields": alert.fields.iter().take(25).map(|(n, v)| json!({
                "name": truncate(n, 256), "value": truncate(v, 1024), "inline": false
            })).collect::<Vec<_>>(),
        });
        if let Some(u) = &alert.url {
            embed["url"] = Value::String(u.clone());
        }
        let ping = matches!(alert.severity, Severity::Down) && self.mention.is_some();
        let body = json!({
            "content": if ping { self.mention.clone().unwrap() } else { String::new() },
            "embeds": [embed],
            // Only allow pings when the user configured a mention on purpose.
            "allowed_mentions": { "parse": if ping { json!(["users", "roles"]) } else { json!([]) } },
        });
        self.post(&body).await
    }

    /// Sends a plain test message so the user can check the bot setup.
    pub async fn send_test(&self) -> Result<()> {
        self.post(&json!({
            "content": "gh-backup: Discord alerts are set up. You'll get a message here if a watched repo goes down.",
            "allowed_mentions": { "parse": [] },
        }))
        .await
    }

    async fn post(&self, body: &Value) -> Result<()> {
        let url = format!("{}/channels/{}/messages", self.api_base, self.channel_id);
        for attempt in 0..4 {
            let resp = self
                .http
                .post(&url)
                .header("Authorization", format!("Bot {}", self.token))
                .json(body)
                .send()
                .await
                .context("sending Discord message")?;
            let status = resp.status();
            if status.is_success() {
                return Ok(());
            }
            if status.as_u16() == 429 && attempt < 3 {
                let wait = resp
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v["retry_after"].as_f64())
                    .unwrap_or(1.0)
                    .clamp(0.0, 60.0);
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            let hint = match status.as_u16() {
                401 => " (bot token is wrong)",
                403 => {
                    " (bot isn't in that server or lacks Send Messages / Embed Links in the channel)"
                }
                404 => " (channel id not found)",
                _ => "",
            };
            bail!(
                "Discord API returned {status}{hint}: {}",
                truncate(&text, 300)
            );
        }
        bail!("Discord API kept rate-limiting the bot")
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
