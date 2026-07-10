---
title: Coding Agent Runners
description: Codex app-server and generic one-shot coding-agent execution modes.
---

Skrvm has three runner modes. This keeps the integration boundary small while
supporting agents with different CLI surfaces.

## `jsonrpc`

This mode targets Codex app-server. Skrvm launches `agents.command`, performs
the `initialize`, `thread/start`, and `turn/start` handshake, streams
notifications, and waits for `turn/completed`.

The runner auto-approves Codex command and file-change approval requests for the
session. The configured Codex sandbox remains the execution boundary. Linear and
GitLab receive a tracker-specific dynamic tool when that tracker is active.

If Codex requests user input, Skrvm stops the process and moves the issue to
**Human Review**. Operator guidance is appended to the next run; the original
process is not suspended and resumed.

## `oneshot-arg`

Skrvm appends the rendered prompt as one command argument and waits for the
process to exit. This is the default for Claude Code, Kiro, Pi, and Antigravity.

```yaml
agents:
  command: claude -p --permission-mode acceptEdits
  protocol: oneshot-arg
```

## `oneshot`

Skrvm writes the rendered prompt to stdin, closes stdin, streams stdout and
stderr, and waits for the process to exit.

```yaml
agents:
  command: my-agent --non-interactive
  protocol: oneshot
```

All modes enforce the configured turn timeout. Codex mode also enforces read and
stall timeouts. Tracker reconciliation signals the runner to kill the real child
process when an issue becomes terminal, ineligible, or deleted.
