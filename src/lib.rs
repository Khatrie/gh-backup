//! gh-backup: back up git repositories from GitHub, GitLab, Gitea/Forgejo or
//! any git host (history + pull requests + releases),
//! restore them elsewhere, and alert on Discord when a repo goes down.

pub mod backup;
pub mod config;
pub mod discord;
pub mod forge;
pub mod git;
pub mod github;
pub mod incremental;
pub mod log;
pub mod monitor;
pub mod releases;
pub mod relocate;
pub mod repo_ref;
pub mod restore;
pub mod runner;
