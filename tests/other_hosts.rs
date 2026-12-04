//! Repos on hosts other than github.com: a Gitea/Forgejo server (mocked, with
//! the git history served over git's "dumb" HTTP protocol), down-detection,
//! and plain git hosts.

use gh_backup::config::{Config, RepoEntry};
use gh_backup::monitor::{self, RepoStatus};
use gh_backup::repo_ref::RepoRef;
use gh_backup::runner::{self, Event};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

/// A bare repo with two commits on main, a tag and refs/pull/1/head, laid out
/// for dumb HTTP. Returns its folder.
fn make_bare_repo(root: &Path) -> std::path::PathBuf {
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    std::fs::write(work.join("a.txt"), "one").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "first"]);
    git(&work, &["tag", "v1.0"]);
    std::fs::write(work.join("a.txt"), "two").unwrap();
    git(&work, &["commit", "-qam", "second"]);
    // A PR branch off the first commit, kept only as refs/pull/1/head.
    git(&work, &["checkout", "-q", "-b", "fix", "HEAD~1"]);
    std::fs::write(work.join("b.txt"), "fix").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "fix the thing"]);
    git(&work, &["update-ref", "refs/pull/1/head", "fix"]);
    git(&work, &["checkout", "-q", "main"]);
    git(&work, &["branch", "-q", "-D", "fix"]);
    let bare = root.join("bare.git");
    git(root, &["clone", "-q", "--mirror", "work", "bare.git"]);
    git(&bare, &["update-server-info"]);
    bare
}

/// Serves every file of `bare` at `/<owner>/<name>.git/...`.
async fn serve_git(server: &MockServer, bare: &Path, prefix: &str) {
    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out)
            } else {
                out.push(p)
            }
        }
    }
    let mut files = Vec::new();
    walk(bare, &mut files);
    for f in files {
        let rel = f
            .strip_prefix(bare)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        Mock::given(method("GET"))
            .and(path(format!("{prefix}/{rel}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(std::fs::read(&f).unwrap()))
            .mount(server)
            .await;
    }
}

async fn get(server: &MockServer, p: &str, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn backs_up_a_forgejo_repo_with_prs_and_releases() {
    let tmp = tempfile::tempdir().unwrap();
    let bare = make_bare_repo(tmp.path());
    let srv = MockServer::start().await;
    let host = srv.address().to_string();
    let base = srv.uri();
    serve_git(&srv, &bare, "/leonida/mandy.git").await;

    let api = "/api/v1/repos/leonida/mandy";
    get(
        &srv,
        "/api/v1/version",
        json!({"version": "17.0.2+gitea-1.22.0"}),
    )
    .await;
    get(
        &srv,
        api,
        json!({
            "full_name": "leonida/mandy", "default_branch": "main",
            "description": "desc", "website": "https://example.com", "topics": [], "private": false
        }),
    )
    .await;
    let pr = json!({
        "number": 1, "title": "Fix it", "state": "open", "merged_at": null,
        "user": {"login": "alice"}, "body": "please merge",
        "head": {"ref": "fix", "label": "fix", "sha": "abc"}, "base": {"ref": "main"},
        "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-02T00:00:00Z",
        "html_url": format!("{base}/leonida/mandy/pulls/1")
    });
    get(&srv, &format!("{api}/pulls"), json!([pr.clone()])).await;
    get(&srv, &format!("{api}/pulls/1"), pr).await;
    get(
        &srv,
        &format!("{api}/issues/1/comments"),
        json!([
            {"user": {"login": "bob"}, "body": "looks good", "created_at": "2026-12-02T00:00:00Z"}
        ]),
    )
    .await;
    get(
        &srv,
        &format!("{api}/pulls/1/reviews"),
        json!([
            {"id": 5, "user": {"login": "carol"}, "state": "REQUEST_CHANGES", "body": "nit",
             "submitted_at": "2026-12-03T00:00:00Z", "comments_count": 1}
        ]),
    )
    .await;
    get(
        &srv,
        &format!("{api}/pulls/1/reviews/5/comments"),
        json!([
            {"user": {"login": "carol"}, "path": "a.txt", "body": "typo here", "position": 1,
             "diff_hunk": "@@ -1 +1 @@\n-one\n+two", "created_at": "2026-12-03T00:00:01Z"}
        ]),
    )
    .await;
    // Forgejo answers 500 for some PRs' commit lists: rebuilt from the history.
    Mock::given(method("GET"))
        .and(path(format!("{api}/pulls/1/commits")))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"message": ""})))
        .mount(&srv)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{api}/pulls/1.diff")))
        .respond_with(ResponseTemplate::new(200).set_body_string("diff --git a/a.txt b/a.txt\n"))
        .mount(&srv)
        .await;
    get(&srv, &format!("{api}/releases"), json!([{
        "id": 1, "tag_name": "v1.0", "name": "First", "body": "notes",
        "draft": false, "prerelease": false,
        "assets": [{"name": "Setup.exe", "browser_download_url": format!("{base}/attachments/x")}]
    }]))
    .await;
    Mock::given(method("GET"))
        .and(path("/attachments/x"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"MZ-binary".to_vec()))
        .mount(&srv)
        .await;

    let repo = RepoRef::parse(&format!("http://{host}/leonida/mandy")).unwrap();
    let cfg = Config::default();
    // Progress-bar updates for this repo (the sink is shared by all tests).
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let seen = seen.clone();
        let key = repo.key();
        gh_backup::log::set_progress_sink(move |p, k| {
            if k == key {
                seen.lock()
                    .unwrap()
                    .push(p.map(|p| (p.step, p.phase.clone(), p.fraction)));
            }
        });
    }
    let out = tmp.path().join("backups");
    let mut errors = Vec::new();
    let ok = runner::backup_one(&cfg, &repo, &out, &mut |e| {
        if let Event::BackupFailed { error, .. } = e {
            errors.push(error)
        }
    })
    .await;
    assert!(ok, "{errors:?}");

    let dir = out.join(repo.dir_name());
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["forge"], "gitea");
    assert_eq!(manifest["branches"], 1);
    assert_eq!(manifest["tags"], 1);
    assert_eq!(manifest["pull_requests"], 1);
    assert_eq!(manifest["releases"], 1);
    assert_eq!(manifest["homepage"], "https://example.com");
    assert_eq!(
        std::fs::read(dir.join("releases/v1.0/assets/Setup.exe")).unwrap(),
        b"MZ-binary"
    );
    let conv = std::fs::read_to_string(dir.join("pulls/1/conversation.md")).unwrap();
    assert!(conv.contains("@bob commented"), "{conv}");
    assert!(conv.contains("@carol reviewed: request changes"), "{conv}");
    assert!(conv.contains("`a.txt:1`"), "{conv}");
    assert!(dir.join("pulls/1/diff.patch").exists());
    let commits = std::fs::read_to_string(dir.join("pulls/1/commits.json")).unwrap();
    assert!(commits.contains("fix the thing"), "{commits}");
    let w = manifest["warnings"].to_string();
    assert!(
        w.contains("PR #1: server error (HTTP 500") && w.contains("rebuilt from the history"),
        "{w}"
    );
    assert!(!w.contains("http"), "short warning, no URL: {w}");
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(
            |p| matches!(p, Some((3, ph, Some(f))) if ph.contains("Saving pull requests") && *f >= 1.0)
        ),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(
            |p| matches!(p, Some((4, ph, Some(f))) if ph.contains("release files") && *f >= 1.0)
        ),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(
            |p| matches!(p, Some((1, ph, Some(f))) if ph.contains("Checking for changes") && *f >= 1.0)
        ),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|p| matches!(p, Some((2, ph, _)) if ph.contains("history"))),
        "{seen:?}"
    );
    assert_eq!(seen.last(), Some(&None), "bar cleared at the end");

    // The history folder holds the PR head too, and nothing else extra.
    let heads = gh_backup::git::list_refs(&dir.join("repo.git")).unwrap();
    assert_eq!(
        heads,
        ["refs/heads/main", "refs/pull/1/head", "refs/tags/v1.0"],
        "{heads:?}"
    );
    assert!(!dir.join("repo.bundle").exists());

    // Export as one file, then clone from it.
    let file = tmp.path().join("export.bundle");
    gh_backup::backup::export_bundle(&dir, &file, "")
        .await
        .unwrap();
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            "--mirror",
            "export.bundle",
            "from-export.git",
        ],
    );
    let exported = gh_backup::git::list_refs(&tmp.path().join("from-export.git")).unwrap();
    assert!(
        exported.contains(&"refs/pull/1/head".to_string()),
        "{exported:?}"
    );

    // Restore pushes straight from the folder to a new (local, empty) repo.
    git(tmp.path(), &["init", "-q", "--bare", "restored.git"]);
    let target = tmp.path().join("restored.git");
    gh_backup::restore::restore(
        &cfg,
        &dir,
        target.to_str().unwrap(),
        &gh_backup::restore::RestoreOptions {
            pr_branches: true,
            recreate_prs: false,
            releases: false,
        },
    )
    .await
    .unwrap();
    let restored = gh_backup::git::list_refs(&target).unwrap();
    assert!(
        restored.contains(&"refs/heads/pr/1".to_string()),
        "{restored:?}"
    );
    assert!(
        restored.contains(&"refs/tags/v1.0".to_string()),
        "{restored:?}"
    );

    // Second run, nothing changed: nothing is downloaded.
    let count =
        |reqs: &[wiremock::Request], p: &str| reqs.iter().filter(|r| r.url.path() == p).count();
    let before = srv.received_requests().await.unwrap();
    let mut unchanged = None;
    assert!(
        runner::backup_one(&cfg, &repo, &out, &mut |e| {
            if let Event::BackupDone { summary, .. } = e {
                unchanged = Some(summary.unchanged)
            }
        })
        .await
    );
    assert_eq!(unchanged, Some(true));
    let after = srv.received_requests().await.unwrap();
    let pr_path = format!("{api}/pulls/1");
    assert_eq!(count(&after, &pr_path), count(&before, &pr_path));
    assert_eq!(
        count(&after, "/attachments/x"),
        count(&before, "/attachments/x")
    );
    let m: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    assert!(m["up_to_date_at"].is_string());

    // Third run, the PR got a new comment: only that PR is downloaded again;
    // the release file is reused and the history comes from the old bundle.
    let mut pr2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("pulls/1/pull.json")).unwrap())
            .unwrap();
    pr2["updated_at"] = json!("2026-12-05T00:00:00Z");
    Mock::given(method("GET"))
        .and(path(format!("{api}/pulls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([pr2])))
        .with_priority(1)
        .mount(&srv)
        .await;
    let before = srv.received_requests().await.unwrap();
    let mut unchanged = None;
    assert!(
        runner::backup_one(&cfg, &repo, &out, &mut |e| {
            if let Event::BackupDone { summary, .. } = e {
                unchanged = Some(summary.unchanged)
            }
        })
        .await
    );
    assert_eq!(unchanged, Some(false));
    let after = srv.received_requests().await.unwrap();
    assert_eq!(count(&after, &pr_path), count(&before, &pr_path) + 1);
    assert_eq!(
        count(&after, "/attachments/x"),
        count(&before, "/attachments/x")
    );
    assert_eq!(
        std::fs::read(dir.join("releases/v1.0/assets/Setup.exe")).unwrap(),
        b"MZ-binary"
    );
    let heads = gh_backup::git::list_refs(&dir.join("repo.git")).unwrap();
    assert_eq!(
        heads,
        ["refs/heads/main", "refs/pull/1/head", "refs/tags/v1.0"],
        "{heads:?}"
    );
}

#[tokio::test]
async fn plain_git_host_backs_up_history_only() {
    let tmp = tempfile::tempdir().unwrap();
    let bare = make_bare_repo(tmp.path());
    let srv = MockServer::start().await;
    serve_git(&srv, &bare, "/git/proj.git").await;
    let repo = RepoRef::parse(&format!("{}/git/proj.git", srv.uri())).unwrap();
    let out = tmp.path().join("backups");
    // Typed in the config: the test servers reuse ports, and host types are
    // remembered per address, so detection could see another test's answer.
    let mut cfg = Config::default();
    cfg.hosts.insert(
        repo.host.clone(),
        gh_backup::config::HostConfig {
            token: None,
            kind: Some(gh_backup::forge::ForgeKind::Plain),
        },
    );
    let ok = runner::backup_one(&cfg, &repo, &out, &mut |_| {}).await;
    assert!(ok);
    let m: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(out.join(repo.dir_name()).join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(m["forge"], "git");
    assert_eq!(m["branches"], 1);
    assert_eq!(m["pull_requests"], 0);

    // A backup in the old format (repo.bundle) is converted on its next run.
    let dir = out.join(repo.dir_name());
    git(
        &dir.join("repo.git"),
        &["bundle", "create", "-q", "../repo.bundle", "--all"],
    );
    std::fs::remove_dir_all(dir.join("repo.git")).unwrap();
    let mut old = m.clone();
    old["format"] = json!("gh-backup/1");
    old.as_object_mut().unwrap().remove("fingerprint");
    std::fs::write(dir.join("manifest.json"), old.to_string()).unwrap();
    assert!(runner::backup_one(&cfg, &repo, &out, &mut |_| {}).await);
    assert!(!dir.join("repo.bundle").exists());
    let refs = gh_backup::git::list_refs(&dir.join("repo.git")).unwrap();
    assert_eq!(
        refs,
        ["refs/heads/main", "refs/pull/1/head", "refs/tags/v1.0"],
        "{refs:?}"
    );
}

#[tokio::test]
async fn other_hosts_up_gone_and_offline() {
    // A stand-in for "the internet works" (normally api.github.com).
    let internet = MockServer::start().await;
    let srv = MockServer::start().await;
    get(&srv, "/api/v1/version", json!({"version": "1.22.0"})).await;
    get(&srv, "/api/v1/repos/o/up", json!({"full_name": "o/up"})).await;
    get(
        &srv,
        "/api/v1/repos/o/renamed",
        json!({"full_name": "o/new-name"}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/o/gone"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "not found"})))
        .mount(&srv)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/o/bad-gateway"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&srv)
        .await;

    // A port nothing listens on: the whole server is offline. Typed as
    // Gitea in the config, so detection doesn't need to reach it.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_host = dead.local_addr().unwrap().to_string();
    drop(dead);

    let h = srv.address().to_string();
    let mut cfg = Config::default();
    cfg.monitor.recheck_delay_secs = 0;
    cfg.monitor.github_api_base = Some(internet.uri());
    cfg.hosts.insert(
        dead_host.clone(),
        gh_backup::config::HostConfig {
            token: None,
            kind: Some(gh_backup::forge::ForgeKind::Gitea),
        },
    );
    for r in ["up", "renamed", "gone", "bad-gateway"] {
        cfg.repos.push(RepoEntry {
            url: format!("http://{h}/o/{r}"),
            frozen: true,
        });
    }
    cfg.repos.push(RepoEntry {
        url: format!("http://{dead_host}/o/r"),
        frozen: true,
    });
    let tmp = tempfile::tempdir().unwrap();
    let mut got = Vec::new();
    runner::run_pass(&cfg, tmp.path(), &mut |e| {
        if let Event::Checked { check, .. } = e {
            got.push(check.status)
        }
    })
    .await
    .unwrap();
    assert_eq!(got[0], RepoStatus::Up);
    assert_eq!(
        got[1],
        RepoStatus::Moved {
            to: "o/new-name".into()
        }
    );
    assert_eq!(got[2], RepoStatus::NotFound);
    assert!(
        matches!(got[3], RepoStatus::HostDown { .. }),
        "{:?}",
        got[3]
    );
    assert!(
        matches!(got[4], RepoStatus::HostDown { .. }),
        "{:?}",
        got[4]
    );
    let known = monitor::known_statuses(&tmp.path().join("monitor-state.json")).unwrap();
    assert!(known.contains_key(&format!("{h}/o/gone")));

    // If the internet itself is down, an offline server is "couldn't tell".
    cfg.monitor.github_api_base = Some(format!("http://{dead_host}"));
    cfg.repos.clear();
    cfg.repos.push(RepoEntry {
        url: format!("http://{dead_host}/o/r"),
        frozen: true,
    });
    let mut got = Vec::new();
    runner::run_pass(&cfg, tmp.path(), &mut |e| {
        if let Event::Checked { check, .. } = e {
            got.push(check.status)
        }
    })
    .await
    .unwrap();
    assert!(matches!(got[0], RepoStatus::Unknown { .. }), "{:?}", got[0]);
}

#[tokio::test]
async fn backs_up_a_gitlab_project_with_merge_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let bare = make_bare_repo(tmp.path());
    let srv = MockServer::start().await;
    let host = srv.address().to_string();
    serve_git(&srv, &bare, "/grp/sub/proj.git").await;
    let api = "/api/v4/projects/grp%2Fsub%2Fproj";
    get(
        &srv,
        api,
        json!({
            "path_with_namespace": "grp/sub/proj", "default_branch": "main",
            "description": "d", "topics": ["x"], "visibility": "public"
        }),
    )
    .await;
    let mr = json!({
        "iid": 7, "title": "Add thing", "state": "merged", "merged_at": "2026-12-02T00:00:00Z",
        "author": {"username": "dana"}, "description": "body", "source_branch": "feat",
        "target_branch": "main", "sha": "abc", "created_at": "2026-12-01T00:00:00Z",
        "web_url": "https://gitlab.example/grp/sub/proj/-/merge_requests/7"
    });
    get(&srv, &format!("{api}/merge_requests"), json!([mr.clone()])).await;
    get(&srv, &format!("{api}/merge_requests/7"), mr).await;
    get(&srv, &format!("{api}/merge_requests/7/notes"), json!([
        {"author": {"username": "eve"}, "body": "nice", "created_at": "2026-12-01T01:00:00Z", "system": false},
        {"author": {"username": "eve"}, "body": "added 1 commit", "created_at": "2026-12-01T02:00:00Z", "system": true},
        {"author": {"username": "eve"}, "body": "rename this", "created_at": "2026-12-01T03:00:00Z", "system": false,
         "position": {"new_path": "a.txt", "new_line": 1}}
    ]))
    .await;
    get(&srv, &format!("{api}/merge_requests/7/commits"), json!([])).await;
    get(
        &srv,
        &format!("{api}/merge_requests/7/diffs"),
        json!([
            {"old_path": "a.txt", "new_path": "a.txt", "diff": "@@ -1 +1 @@\n-one\n+two\n"}
        ]),
    )
    .await;
    get(&srv, &format!("{api}/releases"), json!([{
        "tag_name": "v1.0", "name": "One", "description": "notes", "commit": {"id": "abc"},
        "assets": {"links": [{"name": "tool.zip", "url": format!("{}/files/tool.zip", srv.uri())}]}
    }]))
    .await;
    Mock::given(method("GET"))
        .and(path("/files/tool.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"PK".to_vec()))
        .mount(&srv)
        .await;

    let mut cfg = Config::default();
    cfg.hosts.insert(
        host.clone(),
        gh_backup::config::HostConfig {
            token: Some("glpat".into()),
            kind: Some(gh_backup::forge::ForgeKind::GitLab),
        },
    );
    let repo = RepoRef::parse(&format!("http://{host}/grp/sub/proj/-/merge_requests/7")).unwrap();
    let out = tmp.path().join("backups");
    let mut errors = Vec::new();
    let ok = runner::backup_one(&cfg, &repo, &out, &mut |e| {
        if let Event::BackupFailed { error, .. } = e {
            errors.push(error)
        }
    })
    .await;
    assert!(ok, "{errors:?}");
    let dir = out.join(repo.dir_name());
    let index: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("pulls/index.json")).unwrap())
            .unwrap();
    assert_eq!(index[0]["number"], 7);
    assert_eq!(index[0]["user"], "dana");
    assert_eq!(index[0]["state"], "closed");
    let conv = std::fs::read_to_string(dir.join("pulls/7/conversation.md")).unwrap();
    assert!(conv.contains("@eve commented"), "{conv}");
    assert!(!conv.contains("added 1 commit"), "{conv}");
    assert!(conv.contains("`a.txt:1`"), "{conv}");
    assert!(
        std::fs::read_to_string(dir.join("pulls/7/diff.patch"))
            .unwrap()
            .contains("+two")
    );
    assert_eq!(
        std::fs::read(dir.join("releases/v1.0/assets/tool.zip")).unwrap(),
        b"PK"
    );
    // The GitLab token was sent to the API.
    let reqs = srv.received_requests().await.unwrap();
    assert!(
        reqs.iter()
            .any(|r| r.url.path() == api && r.headers.get("private-token").is_some())
    );
}
