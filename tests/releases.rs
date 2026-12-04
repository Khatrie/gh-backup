use gh_backup::config::Config;
use gh_backup::forge::{ForgeKind, Remote};
use gh_backup::releases::{restore_releases, save_releases};
use gh_backup::repo_ref::RepoRef;
use serde_json::{Value, json};
use wiremock::matchers::{body_bytes, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn backs_up_and_restores_releases_with_files() {
    let gh_mock = MockServer::start().await;
    let base = gh_mock.uri();
    let mut cfg = Config::default();
    cfg.github.token = Some("tok".into());
    cfg.monitor.github_api_base = Some(base.clone());
    let src = Remote::with_kind(
        &cfg,
        &RepoRef::parse("src-owner/src-repo").unwrap(),
        ForgeKind::GitHub,
    )
    .unwrap();
    let dst = Remote::with_kind(
        &cfg,
        &RepoRef::parse("new-owner/new-repo").unwrap(),
        ForgeKind::GitHub,
    )
    .unwrap();

    // Source repo: two releases, newest first as GitHub lists them.
    let releases = json!([
        {"id": 2, "tag_name": "v2.0", "name": "Two", "body": "notes 2", "draft": false, "prerelease": false,
         "target_commitish": "main", "published_at": "2024-02-01T00:00:00Z",
         "assets": [{"name": "app.zip", "url": format!("{base}/repos/src-owner/src-repo/releases/assets/20")}]},
        {"id": 1, "tag_name": "v1.0", "name": "One", "body": "notes 1", "draft": false, "prerelease": true,
         "target_commitish": "main", "published_at": "2024-01-01T00:00:00Z", "assets": []}
    ]);
    Mock::given(method("GET"))
        .and(path("/repos/src-owner/src-repo/releases"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&releases))
        .mount(&gh_mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/src-owner/src-repo/releases/assets/20"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"ZIPDATA".to_vec()))
        .mount(&gh_mock)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let saved = save_releases(&src, dir.path()).await.unwrap();
    assert_eq!((saved.releases, saved.assets, saved.bytes), (2, 1, 7));
    let asset = std::fs::read(dir.path().join("releases/v2.0/assets/app.zip")).unwrap();
    assert_eq!(asset, b"ZIPDATA");
    assert!(dir.path().join("releases/v1.0/release.json").exists());

    // Target repo: empty, accepts new releases and uploads.
    Mock::given(method("GET"))
        .and(path("/repos/new-owner/new-repo/releases"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/new-owner/new-repo/releases"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": 99, "html_url": "https://example/r",
            "upload_url": format!("{base}/upload/99/assets{{?name,label}}")
        })))
        .expect(2)
        .mount(&gh_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload/99/assets"))
        .and(query_param("name", "app.zip"))
        .and(body_bytes(b"ZIPDATA".to_vec()))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 1})))
        .expect(1)
        .mount(&gh_mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/new-owner/new-repo/releases/tags/v2.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 99})))
        .mount(&gh_mock)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/new-owner/new-repo/releases/99"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&gh_mock)
        .await;

    restore_releases(&dst, dir.path()).await.unwrap();

    // Oldest release is created first.
    let posts: Vec<Value> = gh_mock
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| {
            r.method.as_str() == "POST" && r.url.path() == "/repos/new-owner/new-repo/releases"
        })
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(posts[0]["tag_name"], "v1.0");
    assert_eq!(posts[0]["prerelease"], true);
    assert_eq!(posts[1]["tag_name"], "v2.0");
    assert_eq!(posts[1]["body"], "notes 2");
}
