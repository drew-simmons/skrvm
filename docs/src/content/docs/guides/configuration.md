---
title: Configuration
description: WORKFLOW.md fields, defaults, templates, and lifecycle hooks.
---

`WORKFLOW.md` is YAML front matter followed by a MiniJinja prompt.

```yaml
---
tracker:
  kind: github
  endpoint: https://api.github.com
  api_key: $GITHUB_TOKEN
  project_slug: owner/repository
  active_states: [Todo, In Progress]
  terminal_states: [Done, Closed]

workspace:
  root: ~/dev/scratch/skrvm/workspaces

agent:
  max_concurrent_agents: 3
  max_turns: 20
  max_retry_backoff_ms: 300000

agents:
  command: codex app-server
  protocol: jsonrpc

hooks:
  after_create: git clone git@github.com:owner/repository.git .
---
Resolve {{ issue.identifier }}: {{ issue.title }}.

{{ issue.description }}
```

## Tracker

- `kind`: `github`, `gitlab`, `linear`, `jira`, or `local`.
- `endpoint`: API base URL, or a JSON path for `local`.
- `api_key`: literal token or `$ENV_NAME`.
- `project_slug`: repository, project, or Linear project identifier.
- `assignee`: optional provider user identifier.
- `active_states` and `terminal_states`: state mapping.
- `required_labels`: issue must contain at least one configured label.

## Scheduler and workspace

- `polling.interval_ms`: tracker poll interval; must be greater than zero.
- `workspace.root`: absolute, relative, `~`, or `$ENV_NAME` path.
- `agent.max_concurrent_agents`: global worker limit.
- `agent.max_turns`: maximum agent launches before stopping or handing off.
- `agent.max_retry_backoff_ms`: exponential retry delay cap.
- `agent.max_concurrent_agents_by_state`: optional per-state limits.
- `agent.team_profile`: setup-wizard metadata.

## Agent runner

- `agents.command`: shell command that launches the agent.
- `agents.protocol`: `jsonrpc`, `oneshot-arg`, or `oneshot`.
- `agents.thread_sandbox`: Codex app-server sandbox mode.
- `agents.approval_policy`: Codex app-server approval policy.
- `agents.turn_timeout_ms`: total process/turn timeout.
- `agents.read_timeout_ms`: Codex handshake read timeout.
- `agents.stall_timeout_ms`: Codex no-output timeout; zero disables it.

Legacy `codex`, `kiro`, `antigravity`, and `agy` blocks are accepted as
aliases. Saving through the app writes the canonical `agents` block.

## Hooks

`after_create`, `before_run`, and `after_run` are shell scripts. Hook
templates receive `issue`, `attempt`, `project_slug`,
`tracker`, `workspace`, and `project_dir`.

Undefined template values are errors. Hooks run inside the issue workspace.
Use `shell_quote` for values inserted into commands, such as
`{{ issue.branch_name | shell_quote }}`. The built-in lifecycle presets quote
paths, repository URLs, branch names, and refspecs this way.
