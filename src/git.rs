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
            "{}",
            failure_message(
                args,
                out.status,
                &String::from_utf8_lossy(&out.stderr),
                &out.stdout
            )
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Like [`run`], but streams git's progress output (git writes it to stderr,
/// with `\r` between updates) to `on_progress` line by line. Pass
/// `--progress` in `args` so git reports progress without a terminal.
pub async fn run_with_progress(
    args: &[&str],
    cwd: Option<&Path>,
    auth: Option<&GitAuth>,
    on_progress: &mut (dyn FnMut(&str) + Send),
) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut cmd = Command::new("git");
    if let Some(a) = auth {
        let basic =
            base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", a.user, a.token));
        cmd.arg("-c").arg(format!(
            "http.{}/.extraHeader=Authorization: Basic {basic}",
            a.base_url
        ));
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let mut child = cmd
        .spawn()
        .context("could not run `git` (is it installed and on PATH?)")?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out_task = tokio::spawn(async move {
        let mut v = Vec::new();
        let _ = stdout.read_to_end(&mut v).await;
        v
    });
    // Keep the last lines of stderr for the error message.
    let mut err_text = String::new();
    let mut pending = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stderr.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if b == b'\r' || b == b'\n' {
                if !pending.is_empty() {
                    let line = String::from_utf8_lossy(&pending).into_owned();
                    on_progress(&line);
                    if b == b'\n' {
                        err_text.push_str(&line);
                        err_text.push('\n');
                    }
                    pending.clear();
                }
            } else {
                pending.push(b);
            }
        }
    }
    if !pending.is_empty() {
        err_text.push_str(&String::from_utf8_lossy(&pending));
    }
    let status = child.wait().await?;
    let out = out_task.await.unwrap_or_default();
    if !status.success() {
        let tail: Vec<&str> = err_text.lines().rev().take(5).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        bail!("{}", failure_message(args, status, &tail.join("\n"), &out));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// "git <cmd> failed (exit code N): <stderr>", falling back to the end of
/// stdout, so an error never shows up empty.
fn failure_message(
    args: &[&str],
    status: std::process::ExitStatus,
    stderr: &str,
    stdout: &[u8],
) -> String {
    let cmd = args.first().copied().unwrap_or("");
    let code = match status.code() {
        // Windows NTSTATUS crash codes read better in hex (e.g. 0xC0000142).
        Some(c) if !(0..=0xFFFF).contains(&c) => format!("exit code {:#010X}", c as u32),
        Some(c) => format!("exit code {c}"),
        None => "killed by a signal".into(),
    };
    let mut why = stderr.trim().to_string();
    if why.is_empty() {
        let out = String::from_utf8_lossy(stdout);
        let tail: Vec<&str> = out.lines().rev().take(3).collect();
        why = tail
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
    }
    if why.is_empty() {
        why = "git printed no error message".into();
    }
    format!("git {cmd} failed ({code}): {why}")
}

/// Every ref in a bare repository, read from its files (`packed-refs` and
/// `refs/`), without starting git.
pub fn list_refs(git_dir: &Path) -> Result<Vec<String>> {
    let mut refs = std::collections::BTreeSet::new();
    match std::fs::read_to_string(git_dir.join("packed-refs")) {
        Ok(text) => {
            for line in text.lines() {
                if line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((_, name)) = line.split_once(' ') {
                    refs.insert(name.trim().to_string());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("could not read packed-refs"),
    }
    fn walk(
        dir: &Path,
        prefix: &str,
        out: &mut std::collections::BTreeSet<String>,
    ) -> std::io::Result<()> {
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for e in rd {
            let e = e?;
            let name = format!("{prefix}/{}", e.file_name().to_string_lossy());
            if e.file_type()?.is_dir() {
                walk(&e.path(), &name, out)?;
            } else if !name.ends_with(".lock") {
                out.insert(name);
            }
        }
        Ok(())
    }
    walk(&git_dir.join("refs"), "refs", &mut refs).context("could not read refs")?;
    Ok(refs.into_iter().collect())
}
