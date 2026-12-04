//! Thin wrapper around the `git` command-line tool.

use anyhow::{Context, Result, bail};
use base64::Engine;
use std::path::Path;
use tokio::process::Command;

/// Runs git with the given args. If `github_token` is set, it is sent as an HTTP
/// auth header; only pass it when the remote is github.com.
pub async fn run(args: &[&str], cwd: Option<&Path>, github_token: Option<&str>) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(t) = github_token {
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{t}"));
        cmd.arg("-c").arg(format!(
            "http.https://github.com/.extraHeader=Authorization: Basic {basic}"
        ));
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
