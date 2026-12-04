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

    // Other hosts are kept as their own link.
    let m = config::add_repo(&p, "https://git.leonida.now/leonida/mandy/pulls/3").unwrap();
    assert_eq!(m.to_string(), "git.leonida.now/leonida/mandy");
    assert!(config::add_repo(&p, "git@git.leonida.now:leonida/mandy.git").is_err());
    assert!(config::remove_repo(&p, &m).unwrap());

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
    assert!(config::add_repo(&p, "https://gitlab.com/onlyone").is_err());
    assert_eq!(config::load(Some(&p)).unwrap().0.repos.len(), 1);
}

#[test]
fn settings_round_trip_and_keep_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let p = write(&dir, EXISTING);
    let s = config::Settings {
        github_token: "ghp_abc".into(),
        discord_bot_token: " bot.tok ".into(),
        discord_channel_id: "999".into(),
        discord_mention: String::new(),
        interval_secs: 1800,
        recheck_delay_secs: 30,
        backup_dir: "E:/gh".into(),
        auto_run: true,
        check_on_start: false,
        parallel_downloads: 12,
        hosts: vec![
            config::HostSetting {
                host: "https://Git.Example.com/some/repo".into(),
                kind: Some(gh_backup::forge::ForgeKind::Gitea),
                token: " tok1 ".into(),
            },
            config::HostSetting {
                host: "gitlab.example.org".into(),
                kind: None,
                token: "tok2".into(),
            },
            // No token, no type: not saved.
            config::HostSetting {
                host: "plain.example.net".into(),
                kind: None,
                token: String::new(),
            },
        ],
    };
    config::save_settings(&p, &s).unwrap();
    let (cfg, _) = config::load(Some(&p)).unwrap();
    let back = config::Settings::from_config(&cfg);
    assert_eq!(back.github_token, "ghp_abc");
    assert_eq!(back.discord_bot_token, "bot.tok");
    assert_eq!(back.discord_channel_id, "999");
    assert_eq!(back.interval_secs, 1800);
    assert_eq!(back.recheck_delay_secs, 30);
    assert_eq!(back.backup_dir, "E:/gh");
    assert!(back.auto_run && !back.check_on_start);
    assert_eq!(back.parallel_downloads, 12);
    assert_eq!(cfg.token_for("git.example.com").as_deref(), Some("tok1"));
    assert_eq!(
        cfg.host("GIT.example.com").and_then(|h| h.kind),
        Some(gh_backup::forge::ForgeKind::Gitea)
    );
    assert_eq!(cfg.token_for("gitlab.example.org").as_deref(), Some("tok2"));
    assert!(cfg.host("plain.example.net").is_none());
    assert_eq!(back.hosts.len(), 2);
    assert_eq!(cfg.repos.len(), 1);
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(text.contains("# the main site"));

    // Clearing a value removes it from the file.
    config::save_settings(
        &p,
        &config::Settings {
            github_token: String::new(),
            ..s
        },
    )
    .unwrap();
    let (cfg, _) = config::load(Some(&p)).unwrap();
    assert!(cfg.github.token.is_none());
}

#[test]
fn settings_create_the_file_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("gh-backup.toml");
    let s = config::Settings {
        github_token: "t".into(),
        interval_secs: 3600,
        ..Default::default()
    };
    config::save_settings(&p, &s).unwrap();
    assert_eq!(
        config::load(Some(&p)).unwrap().0.github.token.as_deref(),
        Some("t")
    );
}
