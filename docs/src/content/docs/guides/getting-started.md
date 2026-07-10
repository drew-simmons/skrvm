---
title: Getting Started
description: Install Skrvm, run the offline demo, and connect a real project.
---

## Prerequisites

Install Node.js 20 or newer, pnpm 9, Rust stable, and the
[Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/) for your
platform.

## Run the app

```bash
git clone https://github.com/drew-simmons/skrvm.git
cd skrvm
pnpm install
pnpm tauri dev
```

When `WORKFLOW.md` is missing, Skrvm creates a local offline demo with a
bundled mock agent. This verifies scheduling, workspace creation, logs, and
completion without credentials.

## Connect a project

Open **Setup Wizard** and choose:

1. A team profile. This sets concurrency and recommends a label gate for shared
   trackers.
2. GitHub, GitLab, Linear, Jira, or a local JSON issue file.
3. Codex, Claude Code, Kiro, Pi, Antigravity, or a custom command.
4. A workspace source and lifecycle hooks.
5. Review, verify, and save.

Skrvm writes the result to `WORKFLOW.md`. Credentials should be environment
references such as `$GITHUB_TOKEN`, not literal tokens.

Continue with the [Configuration Guide](/skrvm/guides/configuration/) or
[Integrations Guide](/skrvm/guides/integrations/).
