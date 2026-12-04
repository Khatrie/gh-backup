use gh_backup::config;
use gh_backup::repo_ref::RepoRef;

const EXISTING: &str = r#"# my settings
backup_dir = "D:/Backups"

[[repos]]
url = "https://github.com/Acme/Website" # the main site

[discord]
channel_id = "123"
"#;

fn write(dir: &tempfile::TempDir, text: &str) -> std::path::PathBuf {
    let p = dir.path().join("gh-backup.toml");
    std::fs::write(&p, text).unwrap();
    p
}

#[test]
fn add_freeze_remove_keep_comments_and_other_settings() {
    let dir = tempfile::tempdir().unwrap();
    let p = write(&dir, EXISTING);

    let r = config::add_repo(&p, "git@github.com:octo/lib.git").unwrap();
    assert_eq!(r.to_string(), "octo/lib");
    // Same repo, different spelling and case: refused.
    assert!(config::add_repo(&p, "acme/website").is_err());

    config::set_frozen(&p, &RepoRef::parse("acme/website").unwrap(), true).unwrap();
    let (cfg, _) = config::load(Some(&p)).unwrap();
    assert_eq!(cfg.repos.len(), 2);
    assert!(cfg.repos[0].frozen);
    assert!(!cfg.repos[1].frozen);
    assert_eq!(cfg.repos[1].url, "https://github.com/octo/lib");
    assert_eq!(cfg.discord.channel_id.as_deref(), Some("123"));

    config::set_frozen(&p, &RepoRef::parse("acme/website").unwrap(), false).unwrap();
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(text.contains("# my settings"));
    assert!(text.contains("# the main site"));
    assert!(!text.contains("frozen"));

    assert!(config::remove_repo(&p, &RepoRef::parse("ACME/website").unwrap()).unwrap());
    assert!(!config::remove_repo(&p, &RepoRef::parse("acme/website").unwrap()).unwrap());
    let (cfg, _) = config::load(Some(&p)).unwrap();
    assert_eq!(cfg.repos.len(), 1);
    assert_eq!(cfg.backup_dir.unwrap().to_string_lossy(), "D:/Backups");
}

#[test]
fn add_creates_the_file_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("sub").join("gh-backup.toml");
    config::add_repo(&p, "https://github.com/a/b").unwrap();
    let (cfg, _) = config::load(Some(&p)).unwrap();
    assert_eq!(cfg.repos.len(), 1);
    assert!(config::set_frozen(&p, &RepoRef::parse("x/y").unwrap(), true).is_err());
}

#[test]
fn bad_link_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let p = write(&dir, EXISTING);
    assert!(config::add_repo(&p, "https://gitlab.com/a/b").is_err());
    assert_eq!(config::load(Some(&p)).unwrap().0.repos.len(), 1);
}
