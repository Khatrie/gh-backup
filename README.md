# gh-backup

Backs up git repositories so you can put them back up somewhere else if the
original disappears. Works with **GitHub**, **GitLab**, **Gitea** and **Forgejo**
(including Codeberg and self-hosted servers), and with **any other git server**
(history only). Each backup holds:

- **The full git history** in a `repo.git` folder (a normal bare git repository):
  every branch, every tag, and the code of every pull request (even ones whose
  branch or fork was deleted). Updates only fetch new commits. Need it as one
  file? `gh-backup export <backup folder>` or "Export as one file" in the app
  writes a `.bundle`.
- **Every pull request** (open, closed and merged): details, comments, reviews,
  inline review comments, commit list and diff, as JSON, plus a readable
  `conversation.md` for each.
- **Every release** with its notes and all attached files (installers, zips, etc.).
- Repository details (description, default branch, topics).

Pull requests (merge requests on GitLab) and releases need the host's API, so
they're saved for GitHub, GitLab, Gitea and Forgejo. For other git servers, the
full history is still saved. The host type is detected automatically; see
[Other git hosts](#other-git-hosts).

Only the newest backup of each repo is kept. A new backup replaces the old one
only once it has finished successfully, so a failed run or a repo that went
down never leaves you without your last good copy.

Backups after the first are quick: if nothing changed on the host, nothing is
downloaded again (see [How updates work](#how-updates-work)).

It can also watch your repos and post a Discord alert when one goes down
(deleted, taken down by DMCA, disabled, made private, or the whole self-hosted
server went offline), and again when it comes back.

## Needs

- `git` installed and on your PATH.
- A GitHub token (`GITHUB_TOKEN`) for private repos, and recommended for public
  ones: without it GitHub allows only 60 API calls an hour, and each pull request
  takes about 6. A fine-grained token with read access to *Contents*,
  *Pull requests* and *Metadata* is enough for backups. Restoring to GitHub needs
write access to *Contents* (and *Pull requests* for `--recreate-prs`) on the new repo.

## Download

Ready-made builds are on the repo's **Releases** page. Pick the file for your system:

- Windows: `gh-backup-<version>-windows-x64.zip`
- Linux: `gh-backup-<version>-linux-x64.tar.gz`
- macOS (Apple Silicon): `gh-backup-<version>-macos-arm64.tar.gz`

Each one holds the desktop app (`gh-backup-gui`), the command-line tool
(`gh-backup`), this README and an example config. Unzip it anywhere and run.
On macOS the builds are not signed, so the first time, right-click the app and choose Open.
`SHA256SUMS.txt` on the release lets you check a download is intact.

### Making a release

1. Set `version` in `Cargo.toml` (for example `0.2.0`) and commit it to `main`.
2. Tag that commit and push the tag: `git tag v0.2.0 && git push origin v0.2.0`.

GitHub Actions then builds all three versions, runs the tests, and publishes a release
named after the tag with the files attached (about 10 to 15 minutes). The tag must
match the version in `Cargo.toml`, or the build stops with an error.
To try a build without publishing, open the **Actions** tab, pick **Release** and
click **Run workflow**; the files appear under that run's *Artifacts*.

## Build

```
cargo build --release
```

This builds two programs in `target/release/`:

- `gh-backup-gui` (`gh-backup-gui.exe` on Windows): the desktop app.
- `gh-backup` (`gh-backup.exe`): the command-line tool.

To build only the command-line tool (no GUI libraries): `cargo build --release --no-default-features`.

## Desktop app

Run `gh-backup-gui`. It uses the same `gh-backup.toml`, backup folder and status
file as the command-line tool, so you can use both. If there's no config file
yet, adding the first repo creates one next to the program.

- **Add a repo**: paste a link from any git host (or `owner/repo` for GitHub)
  at the top and press Enter.
- **Status** of every repo: Up, Down (not found / blocked / disabled), Moved,
  Server offline (a self-hosted server that stopped answering), or Not checked, with when it was last checked and when its status last changed.
  All repos are checked when the app opens.
- **Last backup**: when it was taken, its size, and (click a row) how many
  branches, tags, pull requests and releases it holds. If a later run found
  nothing new, it also shows when the backup was last confirmed still current.
  If the last attempt failed, the row says "⚠ last try failed" and keeps the
  previous good backup; hover for the error.
- **Progress**: while a repo is backing up, its row shows a progress bar for
  each step (checking for changes, history, pull requests, releases) with
  counts, download size and speed.
- **Freeze**: tick a repo's Freeze box to keep its current backup exactly as it
  is. Frozen repos are still checked, and you still get a Discord alert if they
  go down, but they aren't backed up again until you untick it.
- **Check** / **Back up** / **Open** / **Remove** buttons on each row, and
  **📦 Export as one file** in the details panel, which saves the history as a
  single `.bundle` file. Removing
  a repo keeps its backup files unless you tick "Also delete its backup files".
- **Back up all now** checks every repo, then backs up the ones that are up
  and not frozen. Tick "Back up automatically" to repeat that every
  `[monitor] interval_secs` while the app is open.
- The Activity panel at the bottom shows what happened. Long warnings are
  shortened there; hover to read them in full.
- **Log file**: everything the app does, including git's own error output and
  details of any crash, goes to `gh-backup-gui.log` next to the program (or the
  temp folder if that one isn't writable). The **Log file** button opens it.
  It's capped at 5 MB, keeping one older copy. Send it along when reporting a problem.
- git runs hidden in the background, so no console windows pop up on Windows.

- **Settings** (top right): paste your GitHub token, tokens for other git hosts
  (under "Other git hosts", with a type picker and a Test button), and Discord bot token,
  channel ID and optional ping, with buttons that open the GitHub and Discord
  pages where you make them, add the bot to your server, and test that each
  one works. Also the backup folder, how often to check and back up, the
  "check again before alerting" delay, how many downloads run at the same
  time, and what the app does when it opens.
  Everything is saved to `gh-backup.toml`, so the command-line tool uses it too.

## Use

Back up one repo now:

```
gh-backup backup https://github.com/owner/repo
gh-backup backup owner/repo --out D:\GitHubBackups
gh-backup backup https://git.example.com/owner/repo     # Gitea, Forgejo, GitLab or any git server
```

Without `--out`, backups go to `backup_dir` from the config file, or else a
`backups` folder next to the program (created on first run).

Back up a list of repos and watch them: copy `gh-backup.example.toml` to
`gh-backup.toml`, list your repos, then either

```
gh-backup run       # one pass: check each repo, alert on Discord if one went down, back up the rest
gh-backup daemon    # same, every [monitor] interval_secs (default 1 hour)
```

`run` is meant for Task Scheduler or cron; `daemon` keeps running until Ctrl+C.

Other commands:

```
gh-backup list                 # what's backed up and when
gh-backup export <backup folder> [--file out.bundle]   # history as one file
gh-backup discord-test         # check the Discord bot can post
gh-backup change-source <old link> <new link> [--no-history-check]   # the repo moved
gh-backup restore <backup folder> --to https://HOST/NEW_OWNER/NEW_REPO [--pr-branches] [--recreate-prs]
```

## How updates work

Each run first takes a quick survey of the host: branch and tag tips, the list
of pull requests with when each last changed, the releases, and the repo's
details. If all of that matches the last backup, nothing is downloaded; the
backup is only marked as still current. If something changed:

- **History**: the previous `repo.git` is reused and only new commits are fetched.
- **Pull requests**: ones that haven't changed since the last backup are copied
  from it; only new or updated ones are downloaded.
- **Release files**: files that haven't changed are copied from the last backup.

Copies are hard links where the disk allows, so unchanged files take no extra space.

Downloads run in parallel: up to `[backup] parallel_downloads` requests at
once (default 8, maximum 32; also in Settings as "Downloads at the same time").
Lower it if a server starts refusing requests or rate-limiting you.

Some servers fail to list a pull request's commits or diff (Forgejo can return
an error 500 on very large ones). gh-backup then rebuilds them from the saved
history and notes it with a short warning, so the backup still completes.

## When a repo moves

If a repo gets a new address (renamed, transferred, or moved to another host),
select it in the desktop app and click **Change link…** (or **Use the new link**
when a check shows it moved), or run `gh-backup change-source <old> <new>`.

The existing backup is kept: its folder is renamed to match the new link, the
config is updated, and the next backup reuses everything on disk, fetching only
new commits and changed pull requests and release files. That next backup also
checks that the new link's history contains the old backup's branches or tags;
if it doesn't (wrong link, different repo), it stops and leaves the old backup
alone. If the history was rewritten on purpose, change the link again with the
check turned off (`--no-history-check`). Earlier links are listed under
`previous_sources` in `manifest.json`.

## Backup folder layout

```
backups/
  owner__repo/             a GitHub repo
  host__owner__repo/       a repo on any other host, e.g. git.example.com__owner__repo
    repo.git/              bare git repo: all branches, tags, and refs/pull/<n>/head (refs/merge-requests/<n>/head on GitLab)
                           (backups made before this change have repo.bundle; converted on their next update)
    repo.json              repository details from the host's API
    manifest.json          when, what, and any notes from the run
    RESTORE.md             restore steps (also works without gh-backup)
    pulls/
      index.json           one line per pull request
      <n>/pull.json  comments.json  reviews.json  review_comments.json
          (GitLab: merge_request.json  notes.json)
          commits.json  diff.patch (or files.json for very large PRs)  conversation.md
    releases/
      index.json           one line per release
      <tag>/release.json   title, notes, draft/pre-release flags
      <tag>/assets/        every file attached to the release
  monitor-state.json       last known up/down status per repo
```

## Restore

1. Create a new, **empty** repository (no README) on GitHub, Gitea, Forgejo,
   GitLab or any git host.
2. `gh-backup restore backups/owner__repo --to https://HOST/NEW_OWNER/NEW_REPO`

A backup from one host can be restored to another (for example a GitHub backup
onto a Forgejo server). The token for the new host comes from the config
(`[github] token`, or `[hosts."HOST"] token`).

That pushes all branches and tags. On GitHub, Gitea and Forgejo it also sets the
default branch, description and topics and recreates every release with its files
(oldest first; on GitHub the original "Latest" release is marked latest). On GitLab
only the description and topics are copied; release files stay in the backup folder. Options:

- `--pr-branches` pushes each pull request's code as a branch `pr/<number>`.
- `--no-releases` skips recreating releases.
- `--recreate-prs` (GitHub, Gitea, Forgejo) also opens the originally-open pull requests again on the new
  repo, with the original description and conversation in the body. Closed and
  merged PRs are not recreated; their full history stays in the backup folder.

GitHub cannot import old pull requests with their original authors and dates, so
the backup keeps them as files and `conversation.md` you can read or publish.

Without gh-backup, plain git works too (see `RESTORE.md` in each backup):

```
cd repo.git
git push <new-url> "refs/heads/*:refs/heads/*" "refs/tags/*:refs/tags/*"
```

## Other git hosts

Paste any repo link: `https://gitlab.com/group/project`, `https://codeberg.org/owner/repo`,
`https://git.example.com/owner/repo`, `git@git.example.com:owner/repo.git`. Deeper
links (a pull request, a file) work too.

gh-backup asks the server what it is: Gitea and Forgejo answer `/api/v1/version`,
GitLab answers `/api/v4/...`. github.com, gitlab.com and codeberg.org are known
without asking. Anything else is treated as a plain git server: the full history
is backed up, but there are no pull requests or releases to save.

Public repos need no setup. For private repos, a server that limits anonymous
API use, or to set the type yourself (for example GitHub Enterprise), add the host
to `gh-backup.toml` or in the desktop app's Settings:

```
[hosts."git.example.com"]
token = "..."        # read access is enough to back up
type  = "forgejo"    # optional: gitea, forgejo, gitlab, github, git
```

Tokens: Gitea/Forgejo under *Settings > Applications* (repository and issue read
access); GitLab under *Preferences > Access tokens* (`read_api` and `read_repository`).
A token is only ever sent to its own host.

Down detection works on every host. For self-hosted servers, the whole server
not answering (connection refused, timeouts, its name no longer resolving, or
502/503/504 and Cloudflare 52x errors) also counts as down. To avoid false
alarms when your own internet drops, gh-backup first checks it can reach the
GitHub API; if it can't, the check counts as "couldn't tell" instead.

## Discord alerts

See the `[discord]` section of `gh-backup.example.toml`. To create the bot:

1. https://discord.com/developers/applications → New Application → Bot →
   Reset Token; put it in `DISCORD_BOT_TOKEN`.
2. OAuth2 → URL Generator: scope `bot`, permissions *Send Messages* and
   *Embed Links*. Open the URL and add the bot to your server.
3. Discord Settings → Advanced → Developer Mode on. Right-click the channel →
   Copy Channel ID; put it in `DISCORD_CHANNEL_ID`.
4. `gh-backup discord-test`.

Only status changes alert, so a repo that stays down posts once.

## Not backed up (yet)

Issues, wiki, discussions, Actions settings and
secrets, stars/watchers. Git LFS file contents are not fetched.
