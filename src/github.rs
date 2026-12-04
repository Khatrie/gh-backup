//! Minimal REST client for GitHub, Gitea/Forgejo and GitLab APIs: JSON GETs
//! with pagination and rate-limit waits. (Named `GitHub` for history; the
//! alias `Api` reads better for other hosts.)

use anyhow::{Context, Result, bail};
use reqwest::{Client, Response, StatusCode, header};
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const API: &str = "https://api.github.com";

/// How the token is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthStyle {
    /// `Authorization: Bearer <t>` (GitHub)
    Bearer,
    /// `Authorization: token <t>` (Gitea/Forgejo)
    Token,
    /// `PRIVATE-TOKEN: <t>` (GitLab)
    PrivateToken,
}

#[derive(Clone)]
pub struct GitHub {
    http: Client,
    token: Option<String>,
    api_base: String,
    auth: AuthStyle,
    /// URL prefixes the token may be sent to (the API and the host's own site).
    /// Anything else (e.g. a release file hosted elsewhere) is fetched without it.
    token_scope: Vec<String>,
    /// Caps how many requests run at once across all clones of this client.
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    parallel: usize,
}

pub type Api = GitHub;

/// Request body.
pub enum Body<'a> {
    None,
    Json(&'a Value),
    Bytes(Vec<u8>, &'a str),
    /// One file as a multipart form field: (field name, file name, bytes).
    Multipart(&'a str, &'a str, Vec<u8>),
}

/// Error for a request that returned a non-success status we chose not to retry.
#[derive(Debug)]
pub struct HttpError {
    pub status: StatusCode,
    pub url: String,
    pub body: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snippet: String = self.body.chars().take(300).collect();
        write!(
            f,
            "server returned {} for {}: {}",
            self.status, self.url, snippet
        )
    }
}
impl std::error::Error for HttpError {}

impl GitHub {
    pub fn new(token: Option<String>) -> Result<Self> {
        Self::with_api_base(token, API)
    }

    /// Same as `new` but against another API root (used by tests).
    pub fn with_api_base(token: Option<String>, api_base: &str) -> Result<Self> {
        Self::for_host(token, api_base, AuthStyle::Bearer, &[])
    }

    /// A client for any supported API. `site` lists extra URL prefixes (the
    /// host's web address) the token may be sent to besides `api_base`.
    pub fn for_host(
        token: Option<String>,
        api_base: &str,
        auth: AuthStyle,
        site: &[String],
    ) -> Result<Self> {
        let http = Client::builder()
            .user_agent(concat!("gh-backup/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            // Per-read timeout rather than a total one, so big release files can download.
            .read_timeout(Duration::from_secs(120))
            .build()?;
        let api_base = api_base.trim_end_matches('/').to_string();
        let mut token_scope = vec![format!("{api_base}/")];
        token_scope.extend(site.iter().map(|s| format!("{}/", s.trim_end_matches('/'))));
        Ok(Self {
            http,
            token: token.filter(|t| !t.trim().is_empty()),
            api_base,
            auth,
            token_scope,
            slots: std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
            parallel: 4,
        })
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// Allows up to `n` requests at the same time (shared by all clones).
    pub fn with_parallel(mut self, n: usize) -> Self {
        let n = n.clamp(1, 32);
        self.slots = std::sync::Arc::new(tokio::sync::Semaphore::new(n));
        self.parallel = n;
        self
    }

    pub fn parallel(&self) -> usize {
        self.parallel
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    fn may_send_token(&self, url: &str) -> bool {
        self.token_scope.iter().any(|p| url.starts_with(p.as_str()))
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    fn full_url(&self, path_or_url: &str) -> String {
        if path_or_url.starts_with("http") {
            path_or_url.to_string()
        } else {
            format!("{}{path_or_url}", self.api_base)
        }
    }

    /// Sends a request, waiting out rate limits (up to about an hour) and retrying
    /// transient errors a few times.
    pub async fn send(
        &self,
        method: reqwest::Method,
        url: &str,
        accept: &str,
        body: &Body<'_>,
    ) -> Result<Response> {
        // Wait for a free slot. It is held until the response headers arrive
        // (including retries and rate-limit waits); the body is read after.
        let _slot = self.slots.acquire().await.expect("semaphore closed");
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut req = self
                .http
                .request(method.clone(), url)
                .header(header::ACCEPT, accept);
            if self.auth == AuthStyle::Bearer {
                req = req.header("X-GitHub-Api-Version", "2022-11-28");
            }
            if let Some(t) = self.token.as_ref().filter(|_| self.may_send_token(url)) {
                req = match self.auth {
                    AuthStyle::Bearer => req.bearer_auth(t),
                    AuthStyle::Token => req.header(header::AUTHORIZATION, format!("token {t}")),
                    AuthStyle::PrivateToken => req.header("PRIVATE-TOKEN", t),
                };
            }
            match body {
                Body::None => {}
                Body::Multipart(field, file_name, bytes) => {
                    let part = reqwest::multipart::Part::bytes(bytes.clone())
                        .file_name(file_name.to_string());
                    req = req
                        .multipart(reqwest::multipart::Form::new().part(field.to_string(), part));
                }
                Body::Json(v) => req = req.json(v),
                Body::Bytes(b, ct) => req = req.header(header::CONTENT_TYPE, *ct).body(b.clone()),
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) if attempt < 4 => {
                    crate::warn_line!("  network error ({e}), retrying");
                    tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
                    continue;
                }
                Err(e) => return Err(e).with_context(|| format!("request to {url} failed")),
            };
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            let remaining = resp
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            let reset = resp
                .headers()
                .get("x-ratelimit-reset")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            let retry_after = resp
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            let rate_limited = (status == StatusCode::FORBIDDEN
                || status == StatusCode::TOO_MANY_REQUESTS)
                && (remaining == Some(0) || retry_after.is_some());
            if rate_limited && attempt < 6 {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                let wait = retry_after
                    .or_else(|| reset.map(|r| r.saturating_sub(now) + 2))
                    .unwrap_or(60)
                    .min(3700);
                let hint = if self.token.is_none() {
                    " (set a token for this host to get a much higher limit)"
                } else {
                    ""
                };
                crate::warn_line!("  API rate limit hit, waiting {wait}s{hint}");
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            if status.is_server_error() && attempt < 4 {
                tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
                continue;
            }
            let body = resp.text().await.unwrap_or_default();
            return Err(HttpError {
                status,
                url: url.to_string(),
                body,
            }
            .into());
        }
    }

    pub async fn get_json(&self, path: &str) -> Result<Value> {
        let url = self.full_url(path);
        let resp = self
            .send(
                reqwest::Method::GET,
                &url,
                "application/vnd.github+json",
                &Body::None,
            )
            .await?;
        Ok(resp.json().await?)
    }

    /// GET with a custom media type, returning the raw text (used for diffs).
    pub async fn get_text(&self, path: &str, accept: &str) -> Result<String> {
        let url = self.full_url(path);
        let resp = self
            .send(reqwest::Method::GET, &url, accept, &Body::None)
            .await?;
        Ok(resp.text().await?)
    }

    pub async fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.send_json(reqwest::Method::POST, path, body).await
    }

    pub async fn patch_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.send_json(reqwest::Method::PATCH, path, body).await
    }

    pub async fn put_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.send_json(reqwest::Method::PUT, path, body).await
    }

    async fn send_json(&self, method: reqwest::Method, path: &str, body: &Value) -> Result<Value> {
        let url = self.full_url(path);
        let resp = self
            .send(
                method,
                &url,
                "application/vnd.github+json",
                &Body::Json(body),
            )
            .await?;
        Ok(resp.json().await?)
    }

    /// Streams a file (e.g. a release asset) to disk. Returns the byte count.
    pub async fn download(&self, url: &str, dest: &std::path::Path) -> Result<u64> {
        self.download_with_progress(url, dest, &mut |_, _| {}).await
    }

    /// Like [`download`](Self::download), calling `on_progress(bytes so far,
    /// total if the server said)` as data arrives.
    pub async fn download_with_progress(
        &self,
        url: &str,
        dest: &std::path::Path,
        on_progress: &mut (dyn FnMut(u64, Option<u64>) + Send),
    ) -> Result<u64> {
        use tokio::io::AsyncWriteExt;
        let url = self.full_url(url);
        let mut resp = self
            .send(
                reqwest::Method::GET,
                &url,
                "application/octet-stream",
                &Body::None,
            )
            .await?;
        let total = resp.content_length();
        let tmp = dest.with_extension("part");
        let mut f = tokio::fs::File::create(&tmp).await?;
        let mut n = 0u64;
        on_progress(0, total);
        while let Some(chunk) = resp.chunk().await.context("download interrupted")? {
            f.write_all(&chunk).await?;
            n += chunk.len() as u64;
            on_progress(n, total);
        }
        f.flush().await?;
        drop(f);
        tokio::fs::rename(&tmp, dest).await?;
        Ok(n)
    }

    /// Uploads one file as a multipart form (Gitea/Forgejo release assets).
    pub async fn upload_form(
        &self,
        url: &str,
        field: &str,
        file_name: &str,
        bytes: Vec<u8>,
    ) -> Result<Value> {
        let url = self.full_url(url);
        let resp = self
            .send(
                reqwest::Method::POST,
                &url,
                "application/json",
                &Body::Multipart(field, file_name, bytes),
            )
            .await?;
        Ok(resp.json().await?)
    }

    /// Uploads raw bytes with POST and returns the JSON reply (release assets).
    pub async fn upload(&self, url: &str, bytes: Vec<u8>, content_type: &str) -> Result<Value> {
        let url = self.full_url(url);
        let resp = self
            .send(
                reqwest::Method::POST,
                &url,
                "application/vnd.github+json",
                &Body::Bytes(bytes, content_type),
            )
            .await?;
        Ok(resp.json().await?)
    }

    /// Follows `Link: rel="next"` headers and concatenates all array pages.
    pub async fn get_all(&self, path: &str) -> Result<Vec<Value>> {
        self.get_all_with_progress(path, &mut |_, _, _| {}).await
    }

    /// Like [`get_all`](Self::get_all), calling `on_page(pages read, total
    /// pages if the server says, items so far)` after each page.
    pub async fn get_all_with_progress(
        &self,
        path: &str,
        on_page: &mut (dyn FnMut(usize, Option<usize>, usize) + Send),
    ) -> Result<Vec<Value>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        // per_page: GitHub, GitLab. limit: Gitea/Forgejo (capped by the server, often 50).
        let mut url = Some(self.full_url(&format!("{path}{sep}per_page=100&limit=50")));
        let mut out = Vec::new();
        let mut pages = 0usize;
        let mut last_page = None;
        while let Some(u) = url.take() {
            let resp = self
                .send(
                    reqwest::Method::GET,
                    &u,
                    "application/vnd.github+json",
                    &Body::None,
                )
                .await?;
            url = next_link(resp.headers());
            if last_page.is_none() {
                last_page = last_page_number(resp.headers());
            }
            match resp.json::<Value>().await? {
                Value::Array(items) => out.extend(items),
                other => bail!("expected a list from {u}, got: {other}"),
            }
            pages += 1;
            on_page(pages, last_page.map(|l| l.max(pages)), out.len());
            // The server said how many pages there are: fetch the rest at
            // the same time instead of one after another.
            if pages == 1
                && let (Some(next), Some(last)) = (url.as_deref(), last_page)
                && last > 2
                && self.parallel > 1
                && let Some(rest) = self
                    .get_pages_parallel(next, last, &mut out, on_page)
                    .await?
            {
                return Ok(rest);
            }
        }
        Ok(out)
    }

    /// Fetches pages 2..=last (built from the `next` link's `page=` value)
    /// concurrently and appends them in order. Returns None if the link has
    /// no page number to vary (then the caller follows links one by one).
    async fn get_pages_parallel(
        &self,
        next: &str,
        last: usize,
        out: &mut Vec<Value>,
        on_page: &mut (dyn FnMut(usize, Option<usize>, usize) + Send),
    ) -> Result<Option<Vec<Value>>> {
        let Some((base, query)) = next.split_once('?') else {
            return Ok(None);
        };
        if !query.split('&').any(|kv| kv.starts_with("page=")) {
            return Ok(None);
        }
        let page_url = |p: usize| {
            let q: Vec<String> = query
                .split('&')
                .map(|kv| {
                    if kv.starts_with("page=") {
                        format!("page={p}")
                    } else {
                        kv.to_string()
                    }
                })
                .collect();
            format!("{base}?{}", q.join("&"))
        };
        let mut set = tokio::task::JoinSet::new();
        for p in 2..=last {
            let me = self.clone();
            let u = page_url(p);
            set.spawn(async move {
                let resp = me
                    .send(
                        reqwest::Method::GET,
                        &u,
                        "application/vnd.github+json",
                        &Body::None,
                    )
                    .await?;
                match resp.json::<Value>().await? {
                    Value::Array(items) => anyhow::Ok((p, items)),
                    other => bail!("expected a list from {u}, got: {other}"),
                }
            });
        }
        let mut pages: Vec<Option<Vec<Value>>> = vec![None; last + 1];
        let mut done = 1;
        let mut count = out.len();
        while let Some(r) = set.join_next().await {
            let (p, items) = r??;
            count += items.len();
            pages[p] = Some(items);
            done += 1;
            on_page(done, Some(last), count);
        }
        let mut all = std::mem::take(out);
        for items in pages.into_iter().flatten() {
            all.extend(items);
        }
        Ok(Some(all))
    }
}

/// The page number of the `Link: rel="last"` URL, i.e. how many pages there are.
fn last_page_number(headers: &header::HeaderMap) -> Option<usize> {
    let link = headers.get(header::LINK)?.to_str().ok()?;
    let part = link.split(',').find(|p| p.contains("rel=\"last\""))?;
    let url = part
        .split(';')
        .next()?
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>');
    let query = url.split_once('?')?.1;
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix("page="))
        .and_then(|v| v.parse().ok())
}

fn next_link(headers: &header::HeaderMap) -> Option<String> {
    let link = headers.get(header::LINK)?.to_str().ok()?;
    link.split(',').find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        if rel.contains("rel=\"next\"") {
            Some(
                url.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string(),
            )
        } else {
            None
        }
    })
}

/// True if the error is an HTTP response with the given status.
pub fn is_status(err: &anyhow::Error, status: StatusCode) -> bool {
    err.downcast_ref::<HttpError>()
        .is_some_and(|e| e.status == status)
}
