---
title: Operator Guide
description: Monitor runs, inspect history, and retry blocked work.
---

## Dashboard

The board has four columns:

- **Backlog / Todo**: active candidates and scheduled retries.
- **In Progress**: running coding-agent processes.
- **Human Review**: runs that need guidance or exhausted their run limit.
- **Done**: issues completed during the current application session.

The header metrics show running workers, claimed issues, blocked issues, and
reported tokens.

## Issue drawer

Select a card to inspect its tracker description, PID, state, token count,
branch, checklist, and recent runner events. Checklists are rendered only when
the issue description contains Markdown task items.

For a blocked issue, enter optional guidance and choose **Retry with Guidance**.
Skrvm starts a new agent process in the existing workspace and appends the
guidance to its prompt.

## Session history

The history tab reads JSONL events from issue workspace history directories and
`~/.skrvm/archive`. Terminal cleanup copies history to the archive before
removing a workspace.

## Setup and reload

**Setup Wizard** verifies tracker access, the agent executable, workspace paths,
and the prompt template before saving `WORKFLOW.md`.

**Reload Config** forces a workflow reload. Valid file changes also reload
automatically during scheduler ticks.
