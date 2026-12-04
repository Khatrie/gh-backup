use anyhow::{Result, bail};
use std::fmt;

pub const GITHUB: &str = "github.com";

/// A repository on any git host, identified by host, owner and name.
///
/// `owner` may contain slashes for hosts with nested groups (GitLab), e.g.
/// `group/subgroup`. GitHub repos keep their old short forms (`owner/repo`
/// as display and key, `owner__repo` as folder) so existing backups and
/// status files still match.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct RepoRef {
    /// Lowercase host name, with `:port` if one was given.
    pub host: String,
    pub owner: String,
    pub name: String,
    /// `https` (default) or `http`.
    pub scheme: String,
}

/// Path segments that start the "deep" part of a web link (a PR, a file, ...)
/// on GitHub, Gitea/Forgejo, GitLab and Bitbucket. Everything from here on is dropped.
const DEEP_LINK_SEGMENTS: &[&str] = &[
    "-",
    "pull",
    "pulls",
    "issues",
    "tree",
    "blob",
    "src",
    "commit",
    "commits",
    "releases",
    "wiki",
    "wikis",
    "actions",
    "branches",
    "tags",
    "compare",
    "raw",
    "activity",
    "projects",
    "settings",
    "pull-requests",
    "merge_requests",
    "milestones",
    "labels",
    "packages",
];

impl RepoRef {
    /// Accepts web links (`https://host/owner/repo`, deeper links such as
    /// `.../repo/pull/3`), clone URLs (`...repo.git`, `git@host:owner/repo.git`,
    /// `ssh://git@host/owner/repo`) or plain `owner/repo`, which means GitHub.
    pub fn parse(input: &str) -> Result<Self> {
        let s = input.trim().trim_end_matches('/');
        let (scheme, host, path) = if let Some((sch, rest)) = s.split_once("://") {
            let sch = sch.to_ascii_lowercase();
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            // Drop user@ (ssh://git@host, https://user@host).
            let host = authority.rsplit('@').next().unwrap_or(authority);
            let scheme = match sch.as_str() {
                "http" => "http",
                "https" | "ssh" | "git" | "git+ssh" | "ssh+git" => "https",
                _ => bail!("unsupported link type `{sch}://` in: {input}"),
            };
            // An ssh port is not the web port.
            let host = if scheme == "https" && sch != "https" {
                host.split(':').next().unwrap_or(host)
            } else {
                host
            };
            (scheme, host.to_string(), path.to_string())
        } else if let Some((user_host, path)) = s.split_once(':').filter(|(a, _)| a.contains('@')) {
            // scp-like ssh: git@host:owner/repo.git
            let host = user_host.rsplit('@').next().unwrap_or(user_host);
            ("https", host.to_string(), path.to_string())
        } else if s
            .split('/')
            .next()
            .is_some_and(|first| first.contains('.') && s.contains('/'))
            && s.matches('/').count() >= 2
        {
            // host/owner/repo without a scheme
            let (h, p) = s.split_once('/').unwrap();
            ("https", h.to_string(), p.to_string())
        } else {
            ("https", GITHUB.to_string(), s.to_string())
        };
        let mut host = host.to_ascii_lowercase();
        let mut scheme = scheme;
        if host == "www.github.com" {
            host = GITHUB.into();
        }
        if host == GITHUB {
            scheme = "https";
        }
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '[' | ']'))
        {
            bail!("could not read the host from: {input}");
        }

        let mut segs: Vec<&str> = Vec::new();
        for p in path.split(['?', '#']).next().unwrap_or("").split('/') {
            if p.is_empty() {
                continue;
            }
            if segs.len() >= 2 && DEEP_LINK_SEGMENTS.contains(&p) {
                break;
            }
            segs.push(p);
        }
        // GitHub and Gitea/Forgejo repos are always owner/repo.
        // GitHub repos are always owner/repo. Elsewhere deep links were cut
        // above, and anything longer is taken as nested groups (GitLab).
        if host == GITHUB {
            segs.truncate(2);
        }
        if segs.len() < 2 {
            bail!("could not read owner/repo from: {input}");
        }
        let name = segs.pop().unwrap().trim_end_matches(".git").to_string();
        let owner = segs.join("/");
        let valid = |x: &str| {
            !x.is_empty()
                && x.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
                && !x.split('/').any(|p| p == ".." || p == ".")
        };
        if !valid(&owner) || !valid(&name) || name.contains('/') {
            bail!("could not read owner/repo from: {input}");
        }
        Ok(RepoRef {
            host,
            owner,
            name,
            scheme: scheme.to_string(),
        })
    }

    /// A GitHub repo (used by tests and old call sites).
    pub fn github(owner: &str, name: &str) -> Self {
        RepoRef {
            host: GITHUB.into(),
            owner: owner.into(),
            name: name.into(),
            scheme: "https".into(),
        }
    }

    pub fn is_github(&self) -> bool {
        self.host == GITHUB
    }

    /// `https://host`
    pub fn base_url(&self) -> String {
        format!("{}://{}", self.scheme, self.host)
    }

    /// `owner/name`
    pub fn path(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// The repo's page in a browser.
    pub fn web_url(&self) -> String {
        format!("{}/{}", self.base_url(), self.path())
    }

    pub fn clone_url(&self) -> String {
        format!("{}/{}.git", self.base_url(), self.path())
    }

    /// Case-insensitive identity. `owner/name` on GitHub (as before),
    /// `host/owner/name` elsewhere.
    pub fn key(&self) -> String {
        self.to_string().to_lowercase()
    }

    /// Folder name used for this repo inside the backup directory:
    /// `owner__repo` on GitHub, `host__owner__repo` elsewhere.
    pub fn dir_name(&self) -> String {
        let owner = self.owner.replace('/', "__");
        if self.is_github() {
            format!("{owner}__{}", self.name)
        } else {
            let host: String = self
                .host
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            format!("{host}__{owner}__{}", self.name)
        }
    }
}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_github() {
            write!(f, "{}/{}", self.owner, self.name)
        } else {
            write!(f, "{}/{}/{}", self.host, self.owner, self.name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_github_forms() {
        let want = RepoRef::github("rust-lang", "rustlings");
        for s in [
            "https://github.com/rust-lang/rustlings",
            "https://github.com/rust-lang/rustlings/",
            "https://github.com/rust-lang/rustlings.git",
            "https://github.com/rust-lang/rustlings/pull/12",
            "https://github.com/rust-lang/rustlings/blob/main/src/x.rs",
            "http://www.github.com/rust-lang/rustlings",
            "git@github.com:rust-lang/rustlings.git",
            "ssh://git@github.com/rust-lang/rustlings.git",
            "github.com/rust-lang/rustlings",
            "rust-lang/rustlings",
        ] {
            assert_eq!(RepoRef::parse(s).unwrap(), want, "{s}");
        }
        assert_eq!(want.key(), "rust-lang/rustlings");
        assert_eq!(want.dir_name(), "rust-lang__rustlings");
    }

    #[test]
    fn parses_other_hosts() {
        let want = RepoRef {
            host: "git.leonida.now".into(),
            owner: "leonida".into(),
            name: "mandy".into(),
            scheme: "https".into(),
        };
        for s in [
            "https://git.leonida.now/leonida/mandy",
            "https://git.leonida.now/leonida/mandy.git",
            "https://git.leonida.now/leonida/mandy/pulls/7",
            "https://git.leonida.now/leonida/mandy/src/branch/main/README.md",
            "https://Git.Leonida.now/leonida/mandy/releases/tag/v1.0.1",
            "git@git.leonida.now:leonida/mandy.git",
            "ssh://git@git.leonida.now:2222/leonida/mandy.git",
            "git.leonida.now/leonida/mandy",
        ] {
            assert_eq!(RepoRef::parse(s).unwrap(), want, "{s}");
        }
        assert_eq!(want.to_string(), "git.leonida.now/leonida/mandy");
        assert_eq!(want.dir_name(), "git.leonida.now__leonida__mandy");
        assert_eq!(
            want.clone_url(),
            "https://git.leonida.now/leonida/mandy.git"
        );

        let gl = RepoRef::parse("https://gitlab.com/group/sub/proj/-/merge_requests/3").unwrap();
        assert_eq!((gl.owner.as_str(), gl.name.as_str()), ("group/sub", "proj"));
        assert_eq!(gl.dir_name(), "gitlab.com__group__sub__proj");

        let local = RepoRef::parse("http://localhost:3000/me/r").unwrap();
        assert_eq!(local.base_url(), "http://localhost:3000");
    }

    #[test]
    fn rejects_bad_input() {
        assert!(RepoRef::parse("justone").is_err());
        assert!(RepoRef::parse("a/b c").is_err());
        assert!(RepoRef::parse("https://example.com/onlyone").is_err());
        assert!(RepoRef::parse("ftp://example.com/a/b").is_err());
        assert!(RepoRef::parse("https://example.com/a/../b").is_err());
    }
}
