---
title: Architecture
description: Skrvm's scheduler, tracker adapters, workspaces, and agent runners.
---

Skrvm is a local Tauri application with a React status surface and a Rust
scheduler. The frontend calls registered Tauri commands and listens for Tauri
events; it does not use a WebSocket server.

```mermaid
flowchart LR
  UI[React dashboard] -->|Tauri invoke| Core[Rust scheduler]
  Core --> Workflow[WORKFLOW.md]
  Core --> Tracker[Tracker adapter]
  Core --> Workspace[Issue workspace]
  Workspace --> Agent[Coding-agent process]
  Core -->|Tauri events| UI
```

## Runtime loop

Each tick:

1. Reloads `WORKFLOW.md` when it changes.
2. Reconciles running and blocked issues against the tracker.
3. Dispatches due retries.
4. Fetches active candidates.
5. Applies assignment, label, dependency, and concurrency gates.
6. Starts eligible work.

The scheduler owns one in-memory state. Tracker and filesystem state are used to
recover after restart; no database is required.

## Workspaces

Workspace names come only from the stable issue identifier, so title edits do
not orphan an active run. Paths are canonicalized and must be strict children of
`workspace.root`.

Lifecycle hooks prepare and publish work. They are trusted shell commands from
`WORKFLOW.md`.

## Process lifecycle

Every running issue has a stop channel connected to its runner. Terminal,
ineligible, or deleted tracker issues stop the child process before terminal
cleanup removes the workspace. Output is drained to avoid pipe deadlocks and is
forwarded to the dashboard and session history.

The dashboard is observability and configuration, not a second workflow engine.
