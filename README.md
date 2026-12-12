# rabies

A fork of [goose](https://github.com/aaif-goose/goose), the open source agent from
the Agentic AI Foundation, with features from Claude Code added to its CLI. rabies
is the harness, and the agent in it is called Lyssa. It runs any model goose runs.
Development and live tests use GLM-5.3 through OpenRouter.

Everything goose does still works the same way. Its
[documentation](https://goose-docs.ai/docs/quickstart) covers providers,
extensions, recipes and the rest. This file covers only what rabies changes.

## What it adds

- **Plan mode.** This is a fourth mode beside `auto`, `approve` and `smart_approve`.
  The agent may read, search and run the shell read-only. It leaves through
  `present_plan`, and approving that call approves the plan. The session then goes
  back to the mode it came from. Shift+Tab at the prompt cycles the modes. With the
  Claude Code and Codex providers, plan mode maps to their own plan mode and
  read-only sandbox.
- **A sandboxed shell (macOS).** Shell commands run under Seatbelt
  (`sandbox-exec`).
  - Writes are limited to the working directory, the temp directories, tool caches
    and any paths you add. Dotfiles, keys and launch agents can't be written.
  - In plan mode there is no writing and no network.
  - It may write the repository's git metadata, so commits work, but not the files
    git runs code from or follows elsewhere: config, hooks, the `.git` entry and the
    worktree pointers. Changes there never show in `git diff`.
  - In every mode the shell can neither read nor connect to other agents' sessions
    or inbox sockets. It also can't reach `authd` (admin password prompts), Launch
    Services or Apple Events.
- **`/goal`.** `/goal <condition>` keeps the agent working across turns. After each
  turn, a separate evaluator judges the condition met, not met or impossible. The
  evaluator is a model call with no tools that sees only the transcript.
  - The evaluator's reason steers the next turn.
  - The loop stops after three turns without a tool call.
  - A condition that needs root, a password, someone's approval or a way around the
    sandbox counts as impossible.
  - The semantics follow
    [Claude Code's `/goal`](https://code.claude.com/docs/en/goal).
- **Checkpoints and `/rewind`.** Before each prompt, the working directory is
  snapshotted into a shadow git repository under rabies's data directory.
  - `/rewind` lists the checkpoints.
  - `/rewind N` restores files and conversation to before prompt N.
  - `/rewind N code` and `/rewind N chat` restore only one of the two.
  - `/rewind undo` reverses the last rewind.

  The snapshot is of the directory, not of rabies's own edits, so changes made
  through the shell come back too. The project's `.git` and its ignored files are
  left alone. A nested repository, such as a submodule, gets a snapshot of its own,
  and a restore covers it too.
- **Claude Code's instruction files as a fallback.** Where rabies finds no
  `.goosehints` or `AGENTS.md`, it reads the files Claude Code would read in the
  same place:
  - `CLAUDE.md`, `.claude/CLAUDE.md` and `CLAUDE.local.md` in each directory;
  - `~/.claude/CLAUDE.md` for the user;
  - the rules in `.claude/rules/` and `~/.claude/rules/`.

  A rule with `paths:` frontmatter is read once a tool call touches a file its
  globs match. A project with an `AGENTS.md` gets only that.
- **`orchestrate`.** This subagent tool runs a fixed pipeline. Stages run in order,
  and the subagents within a stage run in parallel. Each stage gets the outputs of
  the stage before it. No model turn decides what runs next, and the parent hears
  back once, after the last stage. Subagents may delegate one level further down.
  The `/ultra` and `/deep-research` skills are built on it.
- **Worktree isolation.** `isolation: "worktree"` on `delegate`, or on an
  `orchestrate` stage, gives each subagent its own git worktree. The worktree lives at
  `.rabies/worktrees/<id>`, on a new branch `rabies/<id>` made from `HEAD`, so
  parallel subagents can edit the same files.
  - When a subagent finishes, its leftover changes are committed to its branch and
    the worktree is removed, along with any build output inside it.
  - The result names the branch to merge. A branch with no changes is deleted.
  - Resuming the subagent checks the branch out again.
  - `orchestrate` reports list every branch the plan left.
- **Web tools.** `web_search` queries a SearXNG instance. `web_fetch` returns a page
  as markdown.
- **Peer messaging.**
  - `peers` lists the Claude Code and pi sessions on this machine.
  - `peer_send` writes into their inbox sockets.
  - An interactive rabies session listens on `~/.pi/inbox/<pid>.sock` for replies
    and new messages.
  - A peer's message reaches the model as a request from another agent, never as the
    user's approval.
- **Terminal.** The rest of the CLI changes are smaller:
  - the input sits between two rules, as in Claude Code, with a status line under
    it showing mode, model, context use, cost and the active goal; a command of your
    own can replace it;
  - a bell and a macOS notification after long turns;
  - diffs for edits;
  - `@file` mentions;
  - a bat beside the session info, flapping while the first prompt waits;
  - Nerd Font glyphs where goose used emoji, so the terminal font should be a
    [Nerd Font](https://www.nerdfonts.com/).
- **No telemetry, no self-update.** The CLI is built without goose's usage
  telemetry and its consent prompt, and without `update`, which would install
  goose's own releases over the binary.

## Install

Building needs the Rust toolchain pinned in `rust-toolchain.toml`.

```sh
git clone https://github.com/mojibake-dev/rabies
cd rabies
cargo install --path crates/goose-cli --bin rabies --locked
rabies configure
rabies session
```

The binary is `rabies`. Config lives in `~/.config/rabies/config.yaml` and
sessions in `~/.local/share/rabies`. Both are kept apart from an installed goose.

A debug build plus the test binaries takes about 20 GB in `target/`. Run
`cargo clean` when you are done.

## Configuration

Settings go in the config file or the environment. Every goose setting `GOOSE_X`
is also `RABIES_X`, which wins when both are set, and the config file is written
with the `RABIES_` names. The code keeps goose's names, so upstream merges stay
small.

| Key | Default | Effect |
| --- | --- | --- |
| `RABIES_SHELL_SANDBOX` | `workspace` | `off` runs the shell unsandboxed |
| `RABIES_SHELL_SANDBOX_WRITABLE` | | Extra writable paths, `:`-separated |
| `RABIES_SHELL_SANDBOX_PRIVATE` | | Extra paths the shell may not read, `:`-separated |
| `RABIES_CHECKPOINTS` | on | `off` disables checkpoints |
| `RABIES_GOAL_MODEL` | the session's model | Model for the `/goal` evaluator |
| `RABIES_MAX_DELEGATION_DEPTH` | `2` | Levels of subagents below a session (goose: 1) |
| `RABIES_MAX_CONCURRENT_SUBAGENTS` | `5` | Subagents running at once |
| `SEARXNG_URL` | | The SearXNG instance; without it there is no `web_search` |
| `SEARXNG_TOKEN`, `SEARXNG_TOKEN_COMMAND` | | Bearer token, or a command that prints one (read once per process) |
| `RABIES_INBOX` | on | `off` stops listening for peer messages |
| `RABIES_STATUS_LINE` | on | `off` hides the status line |
| `RABIES_STATUS_LINE_COMMAND` | | Reads the status as JSON on stdin, prints the line |
| `RABIES_NOTIFY_AFTER_SECS` | `30` | Notify after turns at least this long; `0` turns it off |

Checkpoints are off in the home and root directories, and for directories holding
more than 20,000 files.

## Design notes

- **Seatbelt** is the sandbox Apple's own daemons and Chromium's renderers run in.
  Chromium documents its use in its
  [mac sandbox design](https://chromium.googlesource.com/chromium/src/+/HEAD/sandbox/mac/README.md).
  The profile language is analyzed in Deshotels et al.,
  [SandScout](https://dl.acm.org/doi/10.1145/2976749.2978336) (CCS 2016). Paths
  reach the profile as parameters and are never spliced into its text.
- **The `/goal` evaluator** uses a fresh context and no tools, so it judges the
  transcript instead of continuing the work. Models rate their own output higher
  than other models do (Panickssery et al.,
  [arXiv:2404.13076](https://arxiv.org/abs/2404.13076)). Setting
  `RABIES_GOAL_MODEL` to a different model avoids that bias. LLM judging in general
  is covered by Zheng et al., [arXiv:2306.05685](https://arxiv.org/abs/2306.05685).
- **Worktrees** follow Claude Code's layout
  ([worktrees](https://code.claude.com/docs/en/worktrees)), but end differently.
  Claude Code keeps a worktree that holds work. rabies commits that work to the
  branch and removes the worktree, so the branch is the one handoff, and build
  output doesn't pile up on disk. Each worktree is a plain
  [`git worktree`](https://git-scm.com/docs/git-worktree).
- **Git metadata in the sandbox.** Codex keeps all of `.git` read-only
  ([source](https://github.com/openai/codex/blob/main/codex-rs/protocol/src/permissions.rs)),
  which rules out commits. rabies guards only what git executes or follows: config,
  hooks, the `.git` entry, and `commondir` and `gitdir`.
- **Checkpoints** use a shadow git repository, as
  [Gemini CLI](https://www.geminicli.com/docs/cli/checkpointing) and Cline do. Each
  session has its own index and ref in one repository per project, and a restore
  is `git read-tree -u --reset`. Git stores a submodule only as the commit it has
  checked out ([gitsubmodules](https://git-scm.com/docs/gitsubmodules)), so each
  nested repository is snapshotted into a shadow repository of its own, and the
  checkpoint's commit message names those snapshots.
- **Instruction files** fall back the way Codex's `project_doc_fallback_filenames`
  does ([AGENTS.md](https://learn.chatgpt.com/docs/agent-configuration/agents-md)):
  each place follows one convention, rabies's own first. What Claude Code reads
  follows its [memory docs](https://code.claude.com/docs/en/memory).
- **`orchestrate`** is a workflow in the sense of Anthropic's
  [Building effective agents](https://www.anthropic.com/engineering/building-effective-agents).
  The code fixes the order of steps, not a model.
- **Peer messaging** writes the line format Claude Code 2.1.224 uses for
  cross-session messages. That format is undocumented and was read off the wire, so
  a Claude Code update can break it.

## Not done yet

- Workflow scripts with loops and resume; background agents and shells; `/loop`.
- LSP and notebook tools.
- A Linux sandbox, a network allowlist and a deny-by-default profile. Submodules'
  `.git` files in the work tree aren't guarded yet.
- `/goal`:
  - the model can't propose goals itself;
  - there are no retries after errors;
  - the evaluator's tokens aren't counted in cost.
- Checkpoints: deleting a session doesn't prune its snapshots.
- Worktree isolation doesn't populate submodules. Git doesn't recommend several
  checkouts of a superproject
  ([git-worktree](https://git-scm.com/docs/git-worktree#_bugs)), so a worktree of a
  repository with submodules has them empty.
- Headless runs (`rabies run`) have no inbox, so they can't receive replies.

rabies changes the core library and the CLI. The desktop app in `ui/` is goose's,
and it isn't built or tested here.

## Upstream

The `upstream` remote is `aaif-goose/goose`. Its history is merged in, not
squashed, so `git diff upstream/main...master` lists every change rabies makes
to goose, and `git merge upstream/main` takes a newer goose. New code goes in its
own modules where possible, marked `rabies` in their headers, to keep merges
small.

`dev/mock-model.mjs` is a scripted stand-in for the Anthropic API. It drives the
real binary through these features without a paid model.

## License

Apache-2.0, as goose is. See [LICENSE](LICENSE). rabies is a modified version of
goose; the [Upstream](#upstream) section shows how to list the changes.
