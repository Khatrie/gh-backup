use anyhow::{Result, bail};
use std::fmt;

/// A GitHub repository identified by owner and name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct RepoRef {
    pub owner: String,
    pub name: String,
}

impl RepoRef {
    /// Accepts `https://github.com/owner/repo`, `...repo.git`, deeper links such as
    /// `.../repo/pull/3`, `git@github.com:owner/repo.git`, or plain `owner/repo`.
    pub fn parse(input: &str) -> Result<Self> {
        let s = input.trim().trim_end_matches('/');
        let path = if let Some(rest) = s.strip_prefix("git@github.com:") {
            rest
        } else if let Some(idx) = s.find("github.com/") {
            &s[idx + "github.com/".len()..]
        } else if s.contains("://") {
            bail!("not a github.com link: {input}");
        } else {
            s
        };
        let mut parts = path.split('/').filter(|p| !p.is_empty());
        let owner = parts.next();
        let name = parts.next();
        match (owner, name) {
            (Some(o), Some(n)) => {
                let n = n.trim_end_matches(".git");
                let valid = |x: &str| {
                    !x.is_empty()
                        && x.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                };
                if !valid(o) || !valid(n) {
                    bail!("could not read owner/repo from: {input}");
                }
                Ok(RepoRef {
                    owner: o.to_string(),
                    name: n.to_string(),
                })
            }
            _ => bail!("could not read owner/repo from: {input}"),
        }
    }

    pub fn clone_url(&self) -> String {
        format!("https://github.com/{}/{}.git", self.owner, self.name)
    }

    /// Case-insensitive identity (GitHub names are case-insensitive).
    pub fn key(&self) -> String {
        format!("{}/{}", self.owner, self.name).to_lowercase()
    }

    /// Folder name used for this repo inside the backup directory.
    pub fn dir_name(&self) -> String {
        format!("{}__{}", self.owner, self.name)
    }
}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_forms() {
        let want = RepoRef {
            owner: "rust-lang".into(),
            name: "rustlings".into(),
        };
        for s in [
            "https://github.com/rust-lang/rustlings",
            "https://github.com/rust-lang/rustlings/",
            "https://github.com/rust-lang/rustlings.git",
            "https://github.com/rust-lang/rustlings/pull/12",
            "http://www.github.com/rust-lang/rustlings",
            "git@github.com:rust-lang/rustlings.git",
            "rust-lang/rustlings",
        ] {
            assert_eq!(RepoRef::parse(s).unwrap(), want, "{s}");
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert!(RepoRef::parse("https://gitlab.com/a/b").is_err());
        assert!(RepoRef::parse("justone").is_err());
        assert!(RepoRef::parse("a/b c").is_err());
    }
}
