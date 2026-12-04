//! Thin wrapper around the `git` command-line tool.

use anyhow::{Context, Result, bail};
use base64::Engine;
use std::path::Path;
use tokio::process::Command;

/// HTTP credentials for one git host.
#[derive(Clone, Debug)]
pub struct GitAuth {
    /// e.g. `https://github.com`; the header is only sent to URLs under it.
    pub base_url: String,
    pub user: String,
    pub token: String,
}

impl GitAuth {
    /// GitHub takes `x-access-token`; Gitea/Forgejo and GitLab accept any user
    /// name with a token as the password (`oauth2` is the usual one).
    pub fn for_host(base_url: &str, is_github: bool, token: &str) -> Self {
        GitAuth {
            base_url: base_url.trim_end_matches('/').to_string(),
            user: if is_github {
                "x-access-token"
            } else {
                "oauth2"
            }
            .into(),
            token: token.to_string(),
        }
    }
}

/// Runs git with the given args. If `auth` is set, it is sent as an HTTP auth
/// header to that host only.
pub async fn run(args: &[&str], cwd: Option<&Path>, auth: Option<&GitAuth>) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(a) = auth {
        let basic =
            base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", a.user, a.token));
        cmd.arg("-c").arg(format!(
            "http.{}/.extraHeader=Authorization: Basic {basic}",
            a.base_url
        ));
    }
    // Without this, every git run opens a console window when started from
    // the desktop app on Windows.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let out = cmd
        .output()
        .await
        .context("could not run `git` (is it installed and on PATH?)")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
