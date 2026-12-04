# gh-backup

Backs up GitHub repositories so you can put them back up somewhere else if the
original disappears. Each backup holds:

- **The full git history** in a single `repo.bundle` file: every branch, every
  tag, and the code of every pull request (even ones whose branch or fork was deleted).
- **Every pull request** (open, closed and merged): details, comments, reviews,
  inline review comments, commit list and diff, as JSON, plus a readable
  `conversation.md` for each.
- **Every release** with its notes and all attached files (installers, zips, etc.).
- Repository details (description, default branch, topics).

Only the newest backup of each repo is kept. A new backup replaces the old one
only once it has finished successfully, so a failed run or a repo that went
down never leaves you without your last good copy.

It can also watch your repos and post a Discord alert when one goes down
(deleted, taken down by DMCA, disabled, made private), and again when it comes back.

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

- **Add a repo**: paste a GitHub link (or `owner/repo`) at the top and press Enter.
- **Status** of every repo: Up, Down (not found / blocked / disabled), Moved, or
  Not checked, with when it was last checked and when its status last changed.
  All repos are checked when the app opens.
- **Last backup**: when it was taken, its size, and (click a row) how many
  branches, tags, pull requests and releases it holds.
- **Freeze**: tick a repo's Freeze box to keep its current backup exactly as it
  is. Frozen repos are still checked, and you still get a Discord alert if they
  go down, but they aren't backed up again until you untick it.
- **Check** / **Back up** / **Open** / **Remove** buttons on each row. Removing
  a repo keeps its backup files unless you tick "Also delete its backup files".
- **Back up all now** checks every repo, then backs up the ones that are up
  and not frozen. Tick "Back up automatically" to repeat that every
  `[monitor] interval_secs` while the app is open.
- The Activity panel at the bottom shows what happened.

- **Settings** (top right): paste your GitHub token and Discord bot token,
  channel ID and optional ping, with buttons that open the GitHub and Discord
  pages where you make them, add the bot to your server, and test that each
  one works. Also the backup folder, how often to check and back up, the
  "check again before alerting" delay, and what the app does when it opens.
  Everything is saved to `gh-backup.toml`, so the command-line tool uses it too.

## Use

Back up one repo now:

```
gh-backup backup https://github.com/owner/repo
gh-backup backup owner/repo --out D:\GitHubBackups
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
gh-backup discord-test         # check the Discord bot can post
gh-backup restore <backup folder> --to https://github.com/NEW_OWNER/NEW_REPO [--pr-branches] [--recreate-prs]
```

## Backup folder layout

```
backups/
  owner__repo/
    repo.bundle            all branches, tags, and refs/pull/<n>/head
    repo.json              repository details from GitHub
    manifest.json          when, what, and any notes from the run
    RESTORE.md             restore steps (also works without gh-backup)
    pulls/
      index.json           one line per pull request
      <n>/pull.json  comments.json  reviews.json  review_comments.json
          commits.json  diff.patch (or files.json for very large PRs)  conversation.md
    releases/
      index.json           one line per release
      <tag>/release.json   title, notes, draft/pre-release flags
      <tag>/assets/        every file attached to the release
  monitor-state.json       last known up/down status per repo
```

## Restore

1. Create a new, **empty** repository (no README) on GitHub or any git host.
2. `gh-backup restore backups/owner__repo --to https://github.com/NEW_OWNER/NEW_REPO`

That pushes all branches and tags, and on GitHub also sets the default branch,
description and topics and recreates every release with its files (oldest
first, with the original "Latest" release marked latest). Options:

- `--pr-branches` pushes each pull request's code as a branch `pr/<number>`.
- `--no-releases` skips recreating releases.
- `--recreate-prs` also opens the originally-open pull requests again on the new
  repo, with the original description and conversation in the body. Closed and
  merged PRs are not recreated; their full history stays in the backup folder.

GitHub cannot import old pull requests with their original authors and dates, so
the backup keeps them as files and `conversation.md` you can read or publish.

Without gh-backup, plain git works too (see `RESTORE.md` in each backup):

```
git clone --mirror repo.bundle restored.git
cd restored.git
git push <new-url> "refs/heads/*:refs/heads/*" "refs/tags/*:refs/tags/*"
```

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
