use gh_backup::config::{Config, RepoEntry};
use gh_backup::github::GitHub;
use gh_backup::monitor::{self, RepoStatus};
use gh_backup::runner::{self, Event};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A frozen repo is checked but not backed up; a down one is skipped. Neither
/// touches GitHub beyond the status check, so no backup is attempted.
#[tokio::test]
async fn frozen_and_down_repos_are_not_backed_up() {
    let gh = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/me/frozen"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"full_name": "me/frozen"})))
        .mount(&gh)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/me/gone"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
        .mount(&gh)
        .await;

    let mut cfg = Config::default();
    cfg.monitor.recheck_delay_secs = 0;
    cfg.monitor.github_api_base = Some(gh.uri());
    cfg.repos = vec![
        RepoEntry {
            url: "me/frozen".into(),
            frozen: true,
        },
        RepoEntry {
            url: "me/gone".into(),
            frozen: false,
        },
    ];
    let dir = tempfile::tempdir().unwrap();
    let client = GitHub::with_api_base(None, &gh.uri()).unwrap();

    let mut frozen = Vec::new();
    let mut skipped = Vec::new();
    let mut started = 0;
    let r = runner::run_pass(&cfg, &client, dir.path(), &mut |e| match e {
        Event::Frozen { repo } => frozen.push(repo.to_string()),
        Event::Skipped { repo, .. } => skipped.push(repo.to_string()),
        Event::BackupStarted { .. } => started += 1,
        _ => {}
    })
    .await
    .unwrap();

    assert_eq!(frozen, ["me/frozen"]);
    assert_eq!(skipped, ["me/gone"]);
    assert_eq!(started, 0);
    assert_eq!((r.total, r.backed_up, r.failed), (2, 0, 0));

    // The GUI reads statuses back from the state file.
    let known = monitor::known_statuses(&dir.path().join("monitor-state.json")).unwrap();
    assert_eq!(known["me/frozen"].status, RepoStatus::Up);
    assert_eq!(known["me/gone"].status, RepoStatus::NotFound);
}
