# Skrvm

![Skrvm dashboard](public/hero.png)

Skrvm is a desktop scheduler for coding agents. It polls an issue tracker,
creates one workspace per issue, runs a configured agent inside that workspace,
and shows the current runs in a small Tauri dashboard.

The design follows the useful core of
[OpenAI Symphony](https://github.com/openai/symphony): repository-owned
`WORKFLOW.md` policy, deterministic workspaces, bounded concurrency, retries,
and tracker reconciliation. Skrvm adds a desktop setup flow and multiple tracker
and agent adapters.

## Supported integrations

### Issue trackers

| Tracker            | `tracker.kind` | Notes                                                                  |
| ------------------ | -------------- | ---------------------------------------------------------------------- |
| GitHub Issues      | `github`       | Repository issues, labels, assignee filter, open/closed reconciliation |
| GitLab Issues      | `gitlab`       | Project issues, labels, assignee filter, opened/closed reconciliation  |
| Linear             | `linear`       | Project issues, states, priorities, blockers, optional GraphQL tool    |
| Jira               | `jira`         | Project issues, states, priorities, assignee filter, blockers          |
| Local JSON         | `local`        | File-backed issues; an empty endpoint runs the offline demo            |
| Legacy local alias | `memory`       | Accepted for existing workflows and treated as `local`                 |

### Coding agents

| Agent       | Default command                                    | Runner mode                                           |
| ----------- | -------------------------------------------------- | ----------------------------------------------------- |
| Codex       | `codex app-server`                                 | Native Codex app-server JSON-RPC                      |
| Claude Code | `claude -p --permission-mode acceptEdits`          | Prompt argument                                       |
| Kiro CLI    | `kiro-cli chat --no-interactive --trust-all-tools` | Prompt argument                                       |
| Pi          | `pi -p`                                            | Prompt argument                                       |
| Antigravity | `agy --print`                                      | Prompt argument                                       |
| Custom      | Any command on `PATH`                              | Codex JSON-RPC, prompt argument, or prompt over stdin |

The generic one-shot modes are intentionally small. Agent-specific
authentication, tool permissions, and model configuration remain owned by each
CLI.

## How it works

1. Skrvm loads `WORKFLOW.md` from the project directory.
2. The tracker adapter returns normalized active issues.
3. The scheduler applies assignee, label, dependency, concurrency, and retry
   rules.
4. A stable workspace is created at `<workspace.root>/<issue.identifier>`.
5. Lifecycle hooks prepare the repository.
6. The configured coding agent runs in the workspace.
7. Tracker changes stop ineligible processes; terminal issues archive run
   history and remove their workspaces.

Skrvm is a scheduler and runner. Ticket transitions, comments, pull requests,
and merge requests belong in the agent prompt, agent tools, or explicit
lifecycle hooks.

## Quick start

Requirements:

- Node.js 20 or newer
- pnpm 9
- Rust stable
- Tauri v2 platform prerequisites
- At least one supported coding-agent CLI for real work

```bash
pnpm install
pnpm tauri dev
```

If no `WORKFLOW.md` exists, Skrvm creates an offline local demo and a bundled
mock agent. Open **Setup Wizard** to connect a repository, tracker, and
installed agent.

## Configuration

`WORKFLOW.md` contains YAML front matter followed by a MiniJinja prompt.

```yaml
---
tracker:
  kind: github
  endpoint: https://api.github.com
  api_key: $GITHUB_TOKEN
  project_slug: owner/repository
  assignee: $GITHUB_ASSIGNEE
  active_states: [Todo, In Progress]
  terminal_states: [Done, Closed]
  required_labels: [skrvm]

polling:
  interval_ms: 30000

workspace:
  root: ~/dev/scratch/skrvm/workspaces

agent:
  team_profile: small
  max_concurrent_agents: 3
  max_turns: 20
  max_retry_backoff_ms: 300000

agents:
  command: codex app-server
  protocol: jsonrpc
  thread_sandbox: workspace-write
  turn_timeout_ms: 3600000
  read_timeout_ms: 5000
  stall_timeout_ms: 300000

hooks:
  after_create: git clone git@github.com:owner/repository.git .
  before_run: pnpm install
  after_run: git add . && git commit -m 'chore(skrvm): agent progress' --allow-empty
  timeout_ms: 60000
---

Resolve **{{ issue.identifier }}: {{ issue.title }}**.

{{ issue.description }}
```

Agent protocols:

- `jsonrpc`: Codex app-server protocol.
- `oneshot-arg`: appends the rendered prompt as one command argument.
- `oneshot`: writes the rendered prompt to stdin.

Use `$ENV_NAME` references for credentials. An unresolved variable fails
validation; Skrvm never substitutes a credential belonging to another tracker.
For Jira Cloud, use `email@example.com:api-token`; Bearer tokens and complete
authorization header values are also accepted.

## Local issue files

Set `tracker.kind` to `local` and `tracker.endpoint` to a JSON file. Relative
paths resolve from `WORKFLOW.md`.

```json
[
  {
    "id": "LOCAL-1",
    "title": "Add a health check",
    "description": "Implement and test the health endpoint.",
    "state": "Todo",
    "priority": 2,
    "labels": ["skrvm"]
  }
]
```

Required fields are `id` and `title`. Optional fields include `identifier`,
`description`, `priority`, `state`, `branch_name`, `url`, `assignee`,
`blocked_by`, `labels`, `created_at`, and `updated_at`.

The local file is the source of truth. Edit an issue's `state` to reconcile or
complete a run.

## Workspace hooks

Hooks are shell scripts rendered with:

- `issue`
- `attempt`
- `project_slug`
- `tracker`
- `workspace`
- `project_dir`

`after_create` runs only for a new workspace. `before_run` runs before each
agent process. `after_run` runs after a successful agent process.
Use the `shell_quote` filter for values inserted into a shell command, for
example `{{ issue.branch_name | shell_quote }}`. Built-in presets do this.

## Trust and safety

Skrvm is intended for trusted local environments.

- Workspaces are canonicalized and must be strict children of the configured
  workspace root.
- A tracker state change signals the runner to stop the real child process, not
  only remove dashboard state.
- Session transcripts can only be read from the configured workspace history
  directories or the Skrvm archive.
- The Tauri webview uses a restrictive content security policy.
- Tracker credentials stay in the Rust process for built-in tracker calls.
- Codex command and file-change approval requests are auto-approved for the
  session. Use a restrictive Codex sandbox and only trusted issues.
- `WORKFLOW.md` hooks are arbitrary shell commands. Review them before running.
- One-shot agents use their own CLI permission model. `thread_sandbox` applies
  to Codex app-server and is not an operating-system sandbox for every agent.

## Development

Run the repository gates before submitting a change:

```bash
pnpm fmt:check
pnpm lint
pnpm test
pnpm build
```

The documentation site lives in [docs](docs/README.md), and complete workflow
examples live in [examples](examples).
