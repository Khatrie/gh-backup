use gh_backup::discord::{DiscordConfig, DiscordNotifier};
use gh_backup::monitor::{MonitorConfig, RepoRef, RepoStatus, run_check};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Env {
    gh: MockServer,
    dc: MockServer,
    cfg: MonitorConfig,
    notifier: DiscordNotifier,
    dir: tempfile::TempDir,
}

async fn env() -> Env {
    let gh = MockServer::start().await;
    let dc = MockServer::start().await;
    let cfg = MonitorConfig {
        recheck_delay_secs: 0,
        github_api_base: Some(gh.uri()),
        ..Default::default()
    };
    let notifier = DiscordNotifier::new(&DiscordConfig {
        bot_token: Some("tok".into()),
        channel_id: Some("123".into()),
        mention: Some("<@42>".into()),
        api_base: Some(dc.uri()),
    })
    .unwrap();
    Env {
        gh,
        dc,
        cfg,
        notifier,
        dir: tempfile::tempdir().unwrap(),
    }
}

async fn gh_reply(gh: &MockServer, p: &str, t: ResponseTemplate) {
    gh.reset().await;
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(t)
        .mount(gh)
        .await;
}

async fn discord_ok(dc: &MockServer) {
    dc.reset().await;
    Mock::given(method("POST"))
        .and(path("/channels/123/messages"))
        .and(header("authorization", "Bot tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "1"})))
        .mount(dc)
        .await;
}

fn up(full: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"full_name": full, "disabled": false}))
}

async fn posts(dc: &MockServer) -> Vec<serde_json::Value> {
    dc.received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.body_json().unwrap())
        .collect()
}

#[tokio::test]
async fn up_then_down_then_back_alerts_only_on_changes() {
    let e = env().await;
    let repos = [RepoRef::new("octo", "repo")];
    let state = e.dir.path().join("state.json");

    // First pass: up, no alert.
    gh_reply(&e.gh, "/repos/octo/repo", up("octo/repo")).await;
    discord_ok(&e.dc).await;
    let r = run_check(&e.cfg, None, Some(&e.notifier), &repos, &state)
        .await
        .unwrap();
    assert_eq!(r[0].status, RepoStatus::Up);
    assert!(posts(&e.dc).await.is_empty());

    // Goes 404: one down alert that pings the configured mention.
    gh_reply(
        &e.gh,
        "/repos/octo/repo",
        ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})),
    )
    .await;
    let r = run_check(&e.cfg, None, Some(&e.notifier), &repos, &state)
        .await
        .unwrap();
    assert_eq!(r[0].status, RepoStatus::NotFound);
    let p = posts(&e.dc).await;
    assert_eq!(p.len(), 1);
    assert_eq!(p[0]["content"], "<@42>");
    assert!(
        p[0]["embeds"][0]["title"]
            .as_str()
            .unwrap()
            .contains("octo/repo is down")
    );

    // Still 404: no repeat alert.
    let _ = run_check(&e.cfg, None, Some(&e.notifier), &repos, &state)
        .await
        .unwrap();
    assert_eq!(posts(&e.dc).await.len(), 1);

    // Back up: recovery alert without a ping.
    gh_reply(&e.gh, "/repos/octo/repo", up("octo/repo")).await;
    let _ = run_check(&e.cfg, None, Some(&e.notifier), &repos, &state)
        .await
        .unwrap();
    let p = posts(&e.dc).await;
    assert_eq!(p.len(), 2);
    assert_eq!(p[1]["content"], "");
    assert!(
        p[1]["embeds"][0]["title"]
            .as_str()
            .unwrap()
            .contains("is back")
    );
}

#[tokio::test]
async fn dmca_and_disabled_and_moved() {
    let e = env().await;
    let state = e.dir.path().join("state.json");
    discord_ok(&e.dc).await;

    gh_reply(
        &e.gh,
        "/repos/a/dmca",
        ResponseTemplate::new(451).set_body_json(json!({
            "message": "Repository access blocked", "block": {"reason": "dmca"}
        })),
    )
    .await;
    let r = run_check(
        &e.cfg,
        None,
        Some(&e.notifier),
        &[RepoRef::new("a", "dmca")],
        &state,
    )
    .await
    .unwrap();
    assert_eq!(
        r[0].status,
        RepoStatus::Blocked {
            reason: "dmca".into()
        }
    );

    gh_reply(
        &e.gh,
        "/repos/a/off",
        ResponseTemplate::new(200).set_body_json(json!({"full_name": "a/off", "disabled": true})),
    )
    .await;
    let r = run_check(
        &e.cfg,
        None,
        Some(&e.notifier),
        &[RepoRef::new("a", "off")],
        &state,
    )
    .await
    .unwrap();
    assert_eq!(r[0].status, RepoStatus::Disabled);

    gh_reply(&e.gh, "/repos/a/old", up("b/new")).await;
    let r = run_check(
        &e.cfg,
        None,
        Some(&e.notifier),
        &[RepoRef::new("a", "old")],
        &state,
    )
    .await
    .unwrap();
    assert_eq!(r[0].status, RepoStatus::Moved { to: "b/new".into() });
    assert!(r[0].status.is_up());

    assert_eq!(posts(&e.dc).await.len(), 3);
}

#[tokio::test]
async fn rate_limit_is_unknown_and_never_alerts() {
    let e = env().await;
    let state = e.dir.path().join("state.json");
    discord_ok(&e.dc).await;
    gh_reply(
        &e.gh,
        "/repos/o/r",
        ResponseTemplate::new(403)
            .insert_header("x-ratelimit-remaining", "0")
            .set_body_json(json!({"message": "API rate limit exceeded"})),
    )
    .await;
    let r = run_check(
        &e.cfg,
        None,
        Some(&e.notifier),
        &[RepoRef::new("o", "r")],
        &state,
    )
    .await
    .unwrap();
    assert!(matches!(r[0].status, RepoStatus::Unknown { .. }));
    assert!(posts(&e.dc).await.is_empty());
}

#[tokio::test]
async fn failed_alert_is_retried_next_pass() {
    let e = env().await;
    let state = e.dir.path().join("state.json");
    let repos = [RepoRef::new("o", "r")];
    gh_reply(&e.gh, "/repos/o/r", ResponseTemplate::new(404)).await;

    // Discord rejects the first attempt.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&e.dc)
        .await;
    let r = run_check(&e.cfg, None, Some(&e.notifier), &repos, &state)
        .await
        .unwrap();
    assert!(
        r[0].alert_error
            .as_deref()
            .unwrap()
            .contains("Send Messages")
    );

    // Discord works again: the down alert goes out now.
    discord_ok(&e.dc).await;
    let r = run_check(&e.cfg, None, Some(&e.notifier), &repos, &state)
        .await
        .unwrap();
    assert!(r[0].alert.is_some() && r[0].alert_error.is_none());
    assert_eq!(posts(&e.dc).await.len(), 1);
}

#[tokio::test]
async fn discord_429_is_retried() {
    let e = env().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({"retry_after": 0.05})))
        .up_to_n_times(1)
        .mount(&e.dc)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&e.dc)
        .await;
    e.notifier.send_test().await.unwrap();
    assert_eq!(e.dc.received_requests().await.unwrap().len(), 2);
}
