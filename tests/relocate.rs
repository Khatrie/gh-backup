//! Changing a backed-up repo's link: the existing backup is carried over and
//! reused, and a link to a different repository is caught.

use gh_backup::config::{Config, HostConfig};
use gh_backup::forge::ForgeKind;
use gh_backup::relocate::change_source;
use gh_backup::repo_ref::RepoRef;
use gh_backup::runner;
use serde_json::Value;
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

fn manifest(dir: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap()
}

fn plain_cfg(host: &str) -> Config {
    let mut cfg = Config::default();
    cfg.hosts.insert(
        host.to_string(),
        HostConfig {
            token: None,
            kind: Some(ForgeKind::Plain),
        },
    );
    cfg
}

#[tokio::test]
async fn changing_the_link_reuses_the_backup_and_catches_a_different_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bare = make_bare_repo(root);
    let srv = MockServer::start().await;
    serve_git(&srv, &bare, "/old-owner/proj.git").await;
    let old = RepoRef::parse(&format!("{}/old-owner/proj", srv.uri())).unwrap();
    let cfg = plain_cfg(&old.host);
    let out = root.join("backups");
    assert!(runner::backup_one(&cfg, &old, &out, &mut |_| {}).await);
    let old_dir = out.join(old.dir_name());
    assert!(old_dir.join("repo.git").is_dir());

    // Config listing the repo, with a comment and another setting to keep.
    let cfg_path = root.join("gh-backup.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "# my repos\n[[repos]]\nurl = \"{}\"\nfrozen = true\n",
            old.web_url()
        ),
    )
    .unwrap();
    std::fs::write(
        out.join("monitor-state.json"),
        format!(
            r#"{{"repos":{{"{}":{{"status":{{"kind":"not_found"}},"since":1,"last_checked":2}}}}}}"#,
            old.key()
        ),
    )
    .unwrap();

    // The repo moves to a new owner/name, with one more commit.
    let work = root.join("work");
    std::fs::write(work.join("c.txt"), "three").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "third"]);
    git(root, &["clone", "-q", "--mirror", "work", "moved.git"]);
    git(&root.join("moved.git"), &["update-server-info"]);
    serve_git(&srv, &root.join("moved.git"), "/new-owner/proj2.git").await;
    let new_url = format!("{}/new-owner/proj2", srv.uri());

    let c = change_source(&cfg_path, &out, &old, &new_url, true).unwrap();
    let new = c.new.clone();
    assert!(c.renamed && c.had_backup && c.in_config);
    assert!(!old_dir.exists());
    let new_dir = out.join(new.dir_name());
    assert_eq!(c.folder, new_dir);
    let m = manifest(&new_dir);
    assert_eq!(m["source"], new.web_url());
    assert_eq!(m["source_changed"]["from"], old.web_url());
    assert!(m.get("fingerprint").is_none());
    let text = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        text.contains("# my repos") && text.contains("frozen = true"),
        "{text}"
    );
    assert!(
        text.contains(&new.web_url()) && !text.contains(&old.web_url()),
        "{text}"
    );
    let state = std::fs::read_to_string(out.join("monitor-state.json")).unwrap();
    assert!(!state.contains(&old.key()), "{state}");
    // A second change to a link that's already listed is refused.
    std::fs::write(
        &cfg_path,
        format!("{text}\n[[repos]]\nurl = \"https://example.com/a/b\"\n"),
    )
    .unwrap();
    assert!(change_source(&cfg_path, &out, &new, "https://example.com/a/b", true).is_err());
    assert!(new_dir.exists());

    // The next backup starts from the old one and passes the history check.
    let mut events = Vec::new();
    assert!(
        runner::backup_one(&cfg, &new, &out, &mut |e| {
            if let runner::Event::BackupFailed { error, .. } = e {
                events.push(error);
            }
        })
        .await,
        "{events:?}"
    );
    let m = manifest(&new_dir);
    assert!(m.get("source_changed").is_none());
    assert_eq!(m["previous_sources"][0], old.web_url());
    assert_eq!(m["source"], new.web_url());
    let log = Command::new("git")
        .args(["log", "--format=%s", "main"])
        .current_dir(new_dir.join("repo.git"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&log.stdout),
        "third\nsecond\nfirst\n"
    );

    // Pointing it at an unrelated repository: the backup refuses to replace
    // the good one.
    let other = root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    std::fs::write(other.join("z.txt"), "something else entirely").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-qm", "unrelated"]);
    git(root, &["clone", "-q", "--mirror", "other", "other.git"]);
    git(&root.join("other.git"), &["update-server-info"]);
    serve_git(&srv, &root.join("other.git"), "/someone/else.git").await;
    let other_url = format!("{}/someone/else", srv.uri());
    let c = change_source(&cfg_path, &out, &new, &other_url, true).unwrap();
    let other_ref = c.new.clone();
    let mut err = String::new();
    let ok = runner::backup_one(&cfg, &other_ref, &out, &mut |e| {
        if let runner::Event::BackupFailed { error, .. } = e {
            err = error;
        }
    })
    .await;
    assert!(!ok);
    assert!(err.contains("different repository"), "{err}");
    let kept = out.join(other_ref.dir_name());
    let log = Command::new("git")
        .args(["log", "--format=%s", "main"])
        .current_dir(kept.join("repo.git"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&log.stdout),
        "third\nsecond\nfirst\n"
    );

    // Turning the check off (history rewritten on purpose) lets it through.
    change_source(&cfg_path, &out, &other_ref, &other_url, false).unwrap();
    assert_eq!(
        manifest(&kept)["source_changed"]["from"],
        new.web_url(),
        "the original link is kept"
    );
    assert!(runner::backup_one(&cfg, &other_ref, &out, &mut |_| {}).await);
    let m = manifest(&kept);
    assert_eq!(m["previous_sources"][0], old.web_url());
    assert_eq!(m["previous_sources"][1], new.web_url());
}
