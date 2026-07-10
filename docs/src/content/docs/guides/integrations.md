---
title: Integrations
description: Configure GitHub, GitLab, Linear, Jira, local issues, and coding-agent CLIs.
---

## Issue trackers

| Provider      | Kind     | Required configuration                |
| ------------- | -------- | ------------------------------------- |
| GitHub Issues | `github` | `api_key`, `project_slug`             |
| GitLab Issues | `gitlab` | `api_key`, `project_slug`             |
| Linear        | `linear` | `api_key`, `project_slug`             |
| Jira          | `jira`   | `endpoint`, `api_key`, `project_slug` |
| Local JSON    | `local`  | Optional `endpoint` path              |

Each remote tracker supports active and terminal state mapping, an optional
assignee filter, and an optional label gate. GitHub and GitLab use labels to map
board-style states on top of their native open/closed state.

For Jira Cloud, set `api_key` to `email@example.com:api-token` for Basic
authentication. Skrvm also accepts Bearer tokens and complete `Basic ...` or
`Bearer ...` header values.

Use environment references for tokens:

```yaml
tracker:
  kind: gitlab
  endpoint: https://gitlab.com
  api_key: $GITLAB_TOKEN
  project_slug: group/project
  active_states: [opened]
  terminal_states: [closed]
```

### Local JSON

A local issue file is an array. Only `id` and `title` are required.

```json
[
  {
    "id": "LOCAL-1",
    "title": "Add a health check",
    "state": "Todo",
    "labels": ["skrvm"]
  }
]
```

Set `tracker.endpoint` to the file path. Relative paths resolve from
`WORKFLOW.md`. Leave it empty to use the offline demo.

## Coding agents

The setup wizard includes presets for Codex, Claude Code, Kiro, Pi, and
Antigravity. Presets only choose a command and runner mode. Authentication,
models, tool permissions, and agent-specific configuration remain owned by each
CLI.

Custom agents can use Codex app-server JSON-RPC, a prompt argument, or prompt
stdin. See [Coding Agent Runners](/skrvm/guides/protocol/).
