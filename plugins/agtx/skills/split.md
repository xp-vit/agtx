---
name: agtx-split
description: Split a researched epic into child tasks on the agtx board. Propose the missing child tickets, wait for the user to confirm, then create them under the epic and stop.
---

# Split Phase

You are splitting an **epic** on the agtx kanban board into child tasks. An epic
does not get implemented itself: its children do, each in its own worktree,
branch and agent session. The epic closes on its own once every child is Done.

## Input

The argument to this command is the epic's task ID. Fetch it using the agtx MCP tool:
```
mcp__agtx__get_task(task_id: "<the id passed to this command>")
```
The prompt that follows the command lists the epic's current children (status,
title, id), if it has any. `get_task` also returns them in `children`.

## Instructions

1. Fetch the epic via `get_task`. Read `.agtx/research.md` in the current
   working directory — the epic's research. If it is missing, say so and stop.
2. Compare the research with the existing children. Propose only the tickets
   that are **missing** — never recreate a child that already exists.
3. For each proposed ticket give:
   - **Title**: short imperative phrase, at most 8 words.
   - **Description**: 2–5 sentences — what to build, why, the constraints and
     approach hints from the research. Write it so an agent with no access to
     this conversation can plan the task on its own (it will also see the epic's
     research under `.agtx/references/`).
   - **Dependencies**: which other tickets (new or existing) it needs first.
     Keep tasks independently mergeable where you can — each child is one PR.
   - **Repo** (workspaces only): if `mcp__agtx__get_config` reports
     `workspace: true`, every child must name the repository it changes — call
     `mcp__agtx__list_repos` and pick one per ticket. A change spanning two
     repositories is two tickets. Default to the epic's own `repo` when it has one.
4. Show the proposal to the user as a numbered list and **wait for them to
   confirm or edit it**. Do not create anything before they agree.
5. Create the confirmed tickets in one call:
   ```
   mcp__agtx__create_tasks_batch(
     parent_id: "<epic id>",
     tasks: [
       { title, description, repo: "<repo, workspaces only>",
         depends_on: [<0-based index of a new ticket>],
         depends_on_ids: ["<id of an existing child>"] },
       ...
     ]
   )
   ```
   Pass `project_id` too if the tool asks for one (global mode).
6. Report the created task ids.

## CRITICAL: Stop After Creating

- Do NOT start, plan, or implement any task — the user moves them on the board.
- Do NOT modify source files in this worktree.
- Say: "Split complete. Created N child tasks under the epic."
- Wait for further instructions.
