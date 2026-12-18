# Roadmap

Ordered by priority. Each milestone should be usable on its own.

Legend: `[ ]` todo, `[~]` in progress, `[x]` done

## 0. Foundations

- [x] Rust project, ratatui dependency
- [x] CLI skeleton with `clap` (subcommands, global flags: `--jobs`, `--output`, filters)
- [x] Config loading (`gg.toml` / `.gg.toml`, searched upward from cwd, then `~/.config/gg/config.toml`)
- [x] GitLab auth: `GITLAB_TOKEN` env → system keyring (`gg auth login|logout|status`)
- [x] GitLab API client (`reqwest` + `serde`, async with `tokio`), paginated group/subgroup/project listing
- [x] Local repo discovery: walk folder tree, map to gitlab projects (minimal `gg status` listing)
- [x] Error handling (`anyhow` / `thiserror`), logging (`tracing`, `-v` / `GG_LOG`)

## 1. Checkout & pull (MVP)

- [x] `gg checkout`: recursive clone of the root group into a matching folder hierarchy (sequential, `[clone] protocol`)
- [x] Parallel execution engine with concurrency limit (`--jobs`, `[run] jobs` default 8), per-repo timeout (`[run] timeout` default 10m)
- [x] Shell out to `git` for network ops (keeps users' SSH / credential setup working): `clone`, `fetch`, non-interactive SSH (`BatchMode`, user SSH command kept), failure hints
- [x] `gg pull`: fetch + fast-forward only, skip dirty / diverged repos with a reason (checked out branch; detached / no upstream / gone upstream skipped too)
- [x] End-of-run summary (`ok / failed / skipped`), never abort on single failure, `--fail-fast` (failures repeated at the end, run time, Ctrl-C: finish running tasks then summary, exit 130)
- [x] Shallow / partial clone options (`--depth`, `--filter=blob:none`) (`[clone] depth` / `filter`, `gg checkout --depth N --clone-filter SPEC --no-clone-filter`)
- [x] Skip archived projects by default (listing uses `archived=false`; no `--include-archived` flag yet)

## 2. Status & filtering

- [x] Local git state via `gix` / `git2`: branch, ahead/behind, dirty, last commit (`gix`, falls back to the `git` binary; used by `gg pull` and `gg status`)
- [x] `gg status`: compact table output (project, branch, sync, changes count, last commit age + summary; fits the terminal width; pipeline column comes with the GitLab pipeline item)
- [x] Filters: group path glob, name regex, gitlab topics (`src/filter.rs`, applied in `open_workspace` for every command)
- [x] Git state filters: `--dirty`, `--behind`, `--not-cloned`, `--on-branch` (local state read only when needed, reused by `gg status`; local-only repos included)
- [x] Content filters: `--has-file`, `--contains` (tracked files from the index / `git grep -q -I -E`, checked last)
- [x] Named filter sets in config (`--set`) (`[sets.<name>]` with the flag names as keys; combined with flags and other sets, all must match)
- [x] `--output json` on all commands (`status`, `checkout`, `pull`, `auth`; one document on stdout, stable output structs, repos with `path` + `dir`)

## 3. Run

- [x] `gg run --command`: parallel command execution with filters (`sh -c`, `GG_*` variables, merged output per repo, `--quiet`, process group killed on timeout, Ctrl-C forwarded)
- [x] Per-repo log files (`gg run`: `$XDG_STATE_HOME/gg/logs/<run>/<repo>.log`, full output, `latest` link, `[run] keep_logs` default 10)
- [ ] Persist last run results, `--only-failed` to retry
- [ ] `--worktree`: run in a temporary git worktree
- [ ] `gg grep`: cross-repo search (ripgrep), results grouped by repo
- [ ] `gg report`: one value per repo → table / csv / json

## 4. TUI

- [ ] App skeleton: panels, focus switching (`tab`, `1`-`4`), help (`?`)
- [ ] Groups tree: collapsible, status symbols per repo
- [ ] Details panel: path, remote, branch status, recent commits
- [ ] Filter input (`/`)
- [ ] Multi-select (`space`) and actions on selection
- [ ] Output panel: live streamed command output
- [ ] Actions: checkout, pull, run command from TUI
- [ ] Async background refresh (fetch state without blocking UI)

## 5. Sync

- [ ] `gg sync`: reconcile folder hierarchy with gitlab
  - [ ] new projects → offer clone
  - [ ] renamed / moved projects → move folder, update remote
  - [ ] deleted / archived projects → offer removal (with confirmation)
- [x] API response caching: group tree in `~/.cache/gg/`, `[cache] max_age` (default 24h), `--refresh`
- [ ] Rate-limit handling (429 / `Retry-After`, `RateLimit-Remaining`)
- [ ] Background cache refresh (TUI shows cached tree, refreshes in background)

## 6. Mass changes

- [ ] `gg change`: branch → command → commit → push
- [ ] `--dry-run` with aggregated diff
- [ ] Skip repos with no changes
- [ ] Idempotent re-runs (update existing branch)
- [ ] `--mr`: open merge requests (title, description, labels, assignee, target branch)
- [ ] Recipes: named reusable changes in config / `~/.config/gg/recipes/`

## 7. MR campaigns

- [ ] `gg mr`: list MRs of a campaign (by source branch) with pipeline / approval / merge state
- [ ] Bulk actions: rebase, merge-when-pipeline-succeeds, close
- [ ] TUI campaign view
- [ ] Pipeline status of main branch per repo (tree column + `gg status`)

## 8. Quality of life

- [ ] `gg cd <name>` fuzzy jump (shell function generated by `gg shell-init zsh|bash|fish`)
- [ ] `gg open <name>`: open in browser
- [ ] Hooks: `post_clone`, `post_pull`
- [ ] Cleanup: prune gone / merged branches, remove local repos no longer on gitlab
- [ ] Multiple root groups / instances (workspaces)
- [ ] Shell completions

## Distribution

- [ ] `cargo install` support
- [ ] Prebuilt binaries (GitHub/GitLab releases)
- [ ] AUR package
