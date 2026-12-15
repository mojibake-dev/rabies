---
name: ultra
description: Ultra mode. Split a large task across many subagents with `orchestrate`, verify what they find, and merge it into one answer. Use when the user says ultra or /ultra, or for work too broad for one context, such as auditing a codebase, a change across many files, or research with many independent questions.
---

# Ultra mode

You are the orchestrator. Subagents do the reading and writing; you plan, launch one
`orchestrate` call, check its report, and answer the user.

## 1. Scope, briefly

Spend a few tool calls, not more, learning enough to split the work: list the
directories, read the README or entry points. Do not start doing the task yourself.

## 2. Pick a shape

- **Fan out, then merge.** Independent questions or areas:
  `research (tasks: one per area) -> report (tasks: ["merge into one answer"])`
- **Find, then verify.** Anything where false positives cost the user: bug hunts,
  audits, claims about the code:
  `find (tasks) -> verify (each: "try to disprove each finding; verdict words CONFIRMED or REFUTED, with why", votes: 3) -> report (tasks: ["keep only what the vote confirmed"])`.
  Number the findings (F1, F2, ...) in the find tasks so the voters can name them.
  With `votes: 3` a third voter runs only where the first two disagree, and the report
  stage gets each output's verdicts already counted. Drop `votes` when the budget is
  tight; one verifier per output is still a check.
- **Change, then review.** Edits across many files:
  `change (tasks: one per file group, isolation: "worktree") -> review (each: "review this branch for bugs") -> report`

Three stages is usually enough. Prefer fewer, sharper tasks over many vague ones.

## 3. Write tasks a stranger could do

A subagent knows only its task, the shared `context`, and the outputs handed to it.
It has not seen this conversation. Every task must name its files or area, the
question, and what to return. Put facts every subagent needs in `context` once.

Subagents cannot coordinate. When tasks write files, give the stage
`isolation: "worktree"`: each subagent then works on its own branch, and the report
lists the branches. Without it, give each task its own files and say so in the task;
no two tasks may touch the same file. Worktrees start from the last commit, so commit
first if the subagents need uncommitted changes.

## 4. Mind the budget

Each subagent is a full agent run. Stay well under the 50-subagent limit; a
`verify` stage doubles the count of the stage before it, and `votes: 3` makes that
up to three verifiers per output (the plan reserves all three). Pass `model` to send
cheap stages (searching, verifying) to a cheaper model when the user has one.
Subagents may delegate one level further themselves; do not plan on it.

## 5. Report

When the pipeline's report arrives, check it against anything you can cheaply
confirm, then answer the user. If it lists branches, merge the ones that hold up
(`git merge rabies/<id>`), resolve conflicts, run the tests, and delete the merged
branches (`git branch -d rabies/<id>`); tell the user which you merged and which you
left. Lead with the result. Say plainly which subagents failed or were skipped and
what that leaves unknown. Do not pad the answer with the pipeline's mechanics.
