# g(itlab) g(roups)

A cli / tui to manage locally checked-out folder tree of gitlab groups

Built for managing **a lot** of repositories at once: mass updates, bulk merge requests, and an overview of everything.

See [ROADMAP.md](ROADMAP.md) for implementation status.

## Features

### Commands

```bash
gg                    # (or gg ui) launch tui by default
gg checkout           # initial recursive clone of the root group (--depth N, --clone-filter SPEC)
gg sync               # synchronize gitlab groups with folder hierarchy (new / moved / renamed / deleted repos)
gg pull               # fetch and fast-forward the checked out branch (skips dirty / diverged repos)
gg status             # compact table: branch, behind/ahead, changed files, last commit (pipeline later)
gg run -c "<cmd>"     # run a shell command in every repo (-q: only show failures)
gg change ...         # branch → change → commit → push → open MR, across many repos
gg mr                 # track / rebase / merge / close MRs of a change campaign
gg grep <pattern>     # search across all repos, grouped by repo
gg report --command=""# collect one value per repo into a table / csv / json
gg cd <name>          # fuzzy-jump to a repo (shell function)
gg open <name>        # open repo in gitlab
gg auth login         # store the gitlab token in the system keyring (also: logout, status)
```

### Parallel & robust

- Parallel execution with a concurrency limit (`--jobs 8`)
- Never stops on a single failure: end-of-run summary (`142 ok, 3 failed, 5 skipped`) with the failures listed again, `--fail-fast` opt-in
- Ctrl-C finishes the running repos and prints the summary, a second Ctrl-C quits immediately
- Per-repo timeouts, retries on network errors
- Last run results are persisted: `gg run --only-failed` to retry
- Per-repo logs, `--output json` (`-o json`) for scripting: one JSON document on stdout (warnings stay on stderr, same exit codes), e.g. `gg status -o json | jq -r '.repositories[] | select(.local.behind > 0) | .dir'`
- `-v` / `-vv` / `-vvv` for more details on stderr, or `GG_LOG=<filter>` (e.g. `GG_LOG=gg::gitlab=debug`)

### Running commands

```bash
gg run -c "git status --short"                   # every cloned repo
gg run --has-file package.json -q -c "npm ci"     # only show the failures
gg run --dirty -o json -c "git diff --stat"       # output per repo in JSON
```

- The command runs with `sh -c` in each repository folder (not your login shell: no aliases), in parallel (`--jobs`), with stdin closed.
- Variables: `GG_REPO_PATH`, `GG_REPO_DIR`, and for GitLab projects `GG_PROJECT_ID`, `GG_PROJECT_NAME`, `GG_PROJECT_PATH`, `GG_DEFAULT_BRANCH`, `GG_WEB_URL`.
- stdout and stderr are captured together and printed as one block per repository when it finishes (up to 1 MiB per repository). A non-zero exit code counts as a failure.
- The per-repo timeout (`[run] timeout`) kills the whole process tree of the command. Ctrl-C is passed to the running commands, then the summary is printed.
- Logs: the full output of each repository (not limited to 1 MiB) is written to `~/.local/state/gg/logs/<date-time>/<repo path>.log` (`$XDG_STATE_HOME` if set), with the command, folder, start time and exit code. `~/.local/state/gg/logs/latest` points to the last run, the last `[run] keep_logs` runs are kept (default 10, `0` disables the logs). Files are only readable by you.

### Filtering & targeting

Every command accepts filters:

```bash
--filter "backend/**"        # group path glob
--name "^api-"               # repo name regex
--topic deps                 # gitlab topics
--dirty / --behind / --not-cloned / --on-branch=feat/x   # git state
--has-file package.json      # tracked file (path, folder or glob)
--contains "lodash@4"        # tracked files match this regex (git grep -E)
--set frontend               # named filter set from config
```

- `--filter` paths are relative to the root group, case-insensitive. A group selects everything below it (`--filter backend`), `*` stays in one segment, `**` crosses them, and a glob without `/` matches at any depth (`--filter "api-*"` finds `backend/api-gateway`).
- `--name` matches the GitLab project name or its path slug.
- `--dirty`: tracked files changed (untracked files ignored). `--behind`: behind the upstream branch as of the last fetch (`gg pull` or `git fetch` updates it). `--on-branch`: exact name of the checked out branch. These also match local repositories that are not on GitLab, and never match projects that are not cloned.
- `--has-file`: a tracked file, path from the repository root (`package.json`), a folder (`.github/workflows`), or a glob where `*` stays in one folder and `**` crosses them (`"**/*.csproj"`). Untracked and ignored files (`node_modules`) are not considered.
- `--contains`: an extended regex (`git grep -E`) searched in the tracked text files of the working tree (binary files skipped), e.g. `--contains 'log4j-core.*2\.1[0-6]'`. Content filters run last, on the repositories left by the other filters.
- `--not-cloned`: GitLab projects without a local folder (e.g. `gg status --not-cloned`, `gg checkout --not-cloned --topic java`).
- `--set NAME` applies a named set from the config (`[sets.NAME]`, see Configuration). It narrows the selection like any other flag: `--set jvm --dirty` keeps the dirty repositories of the set, and `--set a --set b` must match both.
- A repeated flag means "any of them" (`--topic java --topic go`); different flags must all match (`--filter backend --topic go`, `--dirty --behind`).

In the TUI, multi-select repos with `space` and apply an action to the selection.

### Mass changes & merge request campaigns

```bash
gg change --branch chore/bump-node-22 \
          --command "sed -i 's/node:20/node:22/' Dockerfile" \
          --commit "chore: bump node to 22" \
          --mr --mr-title "Bump node to 22" --mr-labels deps --assign @me \
          --dry-run
```

- `--dry-run` shows the aggregated diff before anything is committed
- Repos where the command produced no changes are skipped (no empty MRs)
- Idempotent: re-running updates the existing branch / MR
- `--worktree` runs commands in a temporary git worktree, leaving your working copies untouched
- Campaign view: every MR of a change with pipeline status, approvals, merged state; bulk rebase / merge-when-green / close

### GitLab integration

- Pipeline status of the main branch per repo
- Open MR counts, archived repos skipped by default
- Detects renamed / moved / deleted projects
- Token from `GITLAB_TOKEN` or system keyring (never stored in config)
- API response caching (group tree cached 24h by default, `--refresh` to update), rate-limit aware

### Other

- Shallow / partial clones (`gg checkout --depth 1`, `--clone-filter blob:none`) for fast initial checkout
- Hooks: post-clone / post-pull commands (e.g. `npm ci`)
- Recipes: named reusable changes
- Multiple root groups / instances (workspaces)
- Cleanup: prune merged / gone branches, remove local repos no longer on gitlab

## Installation

Requires Rust 1.95 or later.

```bash
cargo install gitlab-groups   # installs the `gg` binary
```

### If `gg` is already an alias

Some shell setups already define `gg`: the oh-my-zsh `git` plugin has `alias gg='git gui citool'`, and you may have your own. Check what `gg` runs:

```bash
type gg    # "alias for ..." (zsh) or "aliased to ..." (bash): the binary is hidden
```

Remove the alias in your shell config, **after** the line that defines it (for oh-my-zsh, after `source $ZSH/oh-my-zsh.sh`):

```bash
# ~/.zshrc or ~/.bashrc
unalias gg 2>/dev/null
```

Then reload with `exec zsh` (or `exec bash`). To bypass the alias once without changing your config, run `command gg` or `\gg`.

## Configuration

The workspace config is `gg.toml` (or `.gg.toml` if you prefer it hidden), at the root of the folder tree. `gg` searches for it upward from the current directory, then falls back to `~/.config/gg/config.toml`. Use `--config <path>` to point to another file.

The folder holding the config is the workspace root. The root group gets its own folder in it: with `group = "groupA/groupB"`, project `groupA/groupB/backend/api` lives in `groupB/backend/api`. Set `root` to use another folder (required in the global config).

```toml
# gg.toml
# workspace root, defaults to this file's folder ("~" is expanded)
# root = "~/work/groupB"

[gitlab]
# gitlab instance
host = "https://gitlab.example.com"
# token: read from GITLAB_TOKEN env or system keyring

# root group to checkout
group = "/groupA/groupB"
main_branch = "develop"

[clone]
protocol = "ssh" # or "https"
# shallow clones: only the last N commits of the default branch, 0 = full history
depth = 0
# partial clones (git --filter): "blob:none" downloads file contents on demand
# (needs a network connection later, e.g. for git log -p / checkout of other commits)
# filter = "blob:none"
include_archived = false

[cache]
# GitLab groups / projects listing is cached in ~/.cache/gg/, use --refresh to update it
max_age = "24h"

[run]
jobs = 8 # repos processed at once (--jobs), keep it under sshd MaxStartups (10 by default)
timeout = "10m" # per-repo timeout, "0s" for none
keep_logs = 10 # gg run logs: runs kept in ~/.local/state/gg/logs/, 0 = no logs

# named filter sets: gg status --set frontend
# keys: filter, name, topic, not_cloned, dirty, behind, on_branch, has_file, contains
# (same meaning as the flags; filter / topic / has_file / contains take a string or a list)
[sets.frontend]
filter = "frontend/**"
has_file = "package.json"

[sets.jvm]
topic = ["java", "kotlin"]

[hooks]
post_clone = "npm ci"
```

## Git and SSH

Clone, fetch and push run the `git` binary, so your usual setup applies: `~/.ssh/config` (`ProxyCommand`, `IdentityFile`...), the SSH agent, credential helpers, `url.<base>.insteadOf`, proxies.

Many repositories are processed in parallel, so git never prompts:

- SSH runs with `BatchMode=yes`: an unknown host key or a key passphrase makes the clone fail with a hint instead of waiting for an answer. If you set your own `GIT_SSH_COMMAND`, `GIT_SSH` or `core.sshCommand`, it is used as is.
- HTTPS never asks for a username / password: use a credential helper, or the `ssh` protocol.

Before the first `gg checkout`:

```bash
ssh -T git@gitlab.example.com   # accept the host key once
ssh-add                         # load a passphrase-protected key in the agent
```

## UI

A lazygit/lazydocker inspired terminal interface to browse and visualize and run commands.

Built with [ratatui](https://ratatui.rs).

```
 gg  gitlab.example.com › groupA/groupB                                     main branch: develop
┌─[1] Groups ─────────────────────┐┌─[3] Details ─────────────────────────────────────────┐
│ ▼ groupB                        ││ api-gateway                                          │
│   ▼ backend                     ││ path    groupA/groupB/backend/api-gateway            │
│   > ● api-gateway       ↓2 ✚1   ││ remote  git@gitlab.example.com:groupA/.../api-gateway│
│       ● auth-service      ✓     ││ branch  develop  (↓2 behind, 0 ahead)                │
│       ● billing         ↑1      ││ status  1 modified                                   │
│   ▼ frontend                    ││                                                      │
│       ● web-app           ✓     ││ Recent commits                                       │
│       ○ admin-portal  (missing) ││  a1b2c3d  fix: handle token refresh       2h ago     │
│   ▶ infra (4)                   ││  e4f5a6b  feat: add rate limiting         1d ago     │
│                                 ││  c7d8e9f  chore: bump deps                3d ago     │
├─[2] Filter ─────────────────────┤│                                                      │
│ /api                            ││                                                      │
└─────────────────────────────────┘└──────────────────────────────────────────────────────┘
┌─[4] Output ─────────────────────────────────────────────────────────────────────────────┐
│ $ gg sync                                                                               │
│ [api-gateway]   fetching... pulled 2 commits                                     ✓      │
│ [auth-service]  already up to date                                               ✓      │
│ [billing]       local commits ahead of origin, skipping pull                     !      │
│ [admin-portal]  not cloned (press c to checkout)                                 ✗      │
└─────────────────────────────────────────────────────────────────────────────────────────┘
 c checkout  s sync  r run command  / filter  enter open  tab switch panel  ? help  q quit
```

Legend: `●` cloned, `○` not cloned, `✓` clean & up to date, `↓n` behind, `↑n` ahead, `✚n` local changes.

## Alternatives

Tools that cover part of what `gg` does:

| Tool                                                    | What it does                                                                       | Difference with `gg`                                                                 |
| ------------------------------------------------------- | ---------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| [gitlabber](https://github.com/ezbz/gitlabber)          | Clones / pulls a whole GitLab group tree into matching folders (Python)            | Closest match for checkout / pull; no status overview, bulk run, mass changes or TUI |
| [ghorg](https://github.com/gabrie30/ghorg)              | Clones all repos of a GitHub org or GitLab group (Go)                              | Focused on cloning / updating; multi-forge                                           |
| [glab](https://gitlab.com/gitlab-org/cli)               | Official GitLab CLI, can clone all repos of a group (`glab repo clone -g <group>`) | One repo / one MR at a time for everything else; `gg` has no dependency on it        |
| [multi-gitter](https://github.com/lindell/multi-gitter) | Runs a script on many repos and opens PRs / MRs (GitHub, GitLab, Gitea, Bitbucket) | Close to `gg change` + `gg mr`, but works on remote repos, not on your local tree    |
| [mani](https://github.com/alajmo/mani)                  | Runs commands / tasks across repos listed in a YAML file                           | Repo list is maintained by hand, no GitLab integration                               |
| [gita](https://github.com/nosarthur/gita)               | Status overview and commands across many local repos (Python)                      | No GitLab discovery / clone                                                          |
| [myrepos](https://myrepos.branchable.com/) (`mr`)       | Runs VCS commands across registered repos                                          | Generic, repo list maintained by hand                                                |
| [ghq](https://github.com/x-motemen/ghq)                 | Clones repos into a `host/owner/repo` tree                                         | One repo at a time, no group sync                                                    |

`gg` combines these for GitLab: the folder tree follows the group hierarchy, and the same tool does checkout, sync, status, bulk run, mass changes and MR campaigns, with a TUI on top.
