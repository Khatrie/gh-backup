//! gh-backup: back up GitHub repositories (git history + pull requests),
//! restore them elsewhere, and alert on Discord when a repo goes down.

pub mod backup;
pub mod config;
pub mod discord;
pub mod git;
pub mod github;
pub mod monitor;
pub mod releases;
pub mod repo_ref;
pub mod restore;
pub mod runner;
