# g(itlab) g(roups)

A cli / tui to manage locally checked-out folder tree of gitlab groups

Features

```bash
gg checkout # initial recursive download
gg sync # syncronize gitlab groups with folder hierarchy
gg pull # fetch and pull main branch
gg run --command="" # run a process in every folder (should have --filter)
gg # (or gg ui) launch tui by default
```

## Installation

## Configuration

```toml
#.ggconfig.toml
[gitlab]
# gitlab instance
host=https//gitlab

# root group to checkout
group=/groupA/groupB
main_branch=develop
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


