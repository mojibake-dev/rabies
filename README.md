# rabies

```
_    __
`\,,/.'     \_,,_/.       ,,          ,,
  "-'        `"-`'       ,"-\       .'"-`.
                         |, |;      \    /
```

A fork of [goose](https://github.com/aaif-goose/goose), the open source agent from
the Agentic AI Foundation, with features from Claude Code added to its CLI. rabies
is the harness, and the agent in it is called Lyssa. It runs any model goose runs.
Development and live tests use GLM-5.3 through OpenRouter.

Everything goose does still works the same way. Its
[documentation](https://goose-docs.ai/docs/quickstart) covers providers,
extensions, recipes and the rest. This file covers only what rabies changes.

## What it adds

- **Plan mode.** This is a fourth mode beside `auto`, `approve` and `smart_approve`.
  The agent may read, search the code and the web (`web_search`, `web_fetch`),
  start read-only subagents and run the shell read-only. An MCP server's tool, such
  as Notion's `search` through a gateway, asks first, whatever the server says of it:
  the [MCP specification](https://modelcontextprotocol.io/specification/2025-06-18/server/tools#tool-annotations)
  makes `readOnlyHint` a hint a client must not rely on from a server it doesn't
  trust, and a gateway may drop it. "Yes, it only reads" puts the tool on
  `RABIES_READ_ONLY_TOOLS` in the config file, and from then on plan mode and
  `smart_approve` run it without asking; rabies's own tools go by their own
  annotations. Each turn reminds it, as Claude Code's plan mode does, to explore until
  it understands the task, to ask where what you want is unclear or a decision is
  yours, and to end the turn with a question or a plan. It asks with `ask_user`, in any
  mode, as Claude Code asks with AskUserQuestion: one to four questions, each a pick one
  (radio marks) or a pick any (boxes to tick with space), its options spaced out with
  what each means under them, plus a row for your own words that you type into in
  place; an open question is that row alone. The turn waits for the answers. A headless run (`rabies run`) declines the question, and
  the model hears that nobody answered, where goose stopped the run. In a test of
  planning core's move to FreeBSD, no run asked before planning to erase a pool. It
  leaves through
  `present_plan`: the CLI shows the plan as markdown and asks whether to carry it
  out. Yes goes back to the mode the session came from, and "Yes, in auto mode"
  carries the plan out without asking first; no keeps planning and returns to the
  prompt, as in Claude Code, where what you say should change goes to the agent as
  your next message, and the turn's reminder tells it to revise the plan and present
  it again rather than only answer. Shift+Tab at the prompt
  cycles the modes and `/plan [task]` enters plan mode, both for this session
  only, as in Claude Code. `/mode` also saves the mode for later sessions, except
  plan, which always returns to the mode it came from and so is never the default;
  `RABIES_MODE=auto` in the environment runs in auto mode whatever is saved. A
  resumed session (`--resume`, `/resume`, `/fork`) keeps the mode it was in, so a
  plan in progress stays in plan mode. Approval prompts take no keys for half a
  second after they appear and drop what was typed before, so an Enter meant for
  the input box never approves a plan. With the
  Claude Code and Codex providers, plan mode maps to their own plan mode and
  read-only sandbox.
  - Before presenting, the reminder has the agent hand its plan to a subagent whose
    task is to find what's wrong with it: claims to check, steps that can't be
    undone, rollbacks that wouldn't work. Subagents of a planning session are only
    told to report what they find. `RABIES_PLAN_REVIEW_MODEL` (and
    `RABIES_PLAN_REVIEW_PROVIDER`) names the reviewer's model, so a second model
    reads the plan. Reviewing is the agent's step to take, so the approval says
    whether it did: "Reviewed by <model>: N findings", from the review's report in
    the conversation, or "No review ran before this plan".
  - `RABIES_PLAN_MODEL` plans on another model, as
    [Claude Code's `opusplan`](https://code.claude.com/docs/en/model-config#opusplan-model-setting)
    plans on Opus and carries the plan out on Sonnet. Nothing stored changes: plan
    mode's requests, and those of subagents started while planning that name no
    model of their own, go to the plan model with your effort setting, and the first
    request after you approve the plan goes back to the session's. A conversation
    already past where the plan model would compact stays on the session's model.
    The status line names the model planning.
- **The task list.** A task with several steps is kept as a list of them, as
  Claude Code's task tracker keeps it
  (<https://code.claude.com/docs/en/agent-sdk/todo-tracking>): Lyssa adds the
  steps with `task_create` when it starts, sets each `in_progress` as it takes
  it up and `completed` as it finishes, and can say which steps a step waits
  for; a step with an open step it waits for cannot start. Every turn carries
  the open steps. While a step is open, the list is pinned above the input box,
  between turns and during one, as Claude Code keeps it above the prompt: the
  step in progress filled in, the open ones empty, then how many are done. The
  transcript keeps one line for what each call did (a step added, started or
  struck through as done), and the status line names the step in progress while
  Lyssa works between tools. `/clear` empties the list with the conversation.
  The list is Lyssa's own record of its work and changes
  nothing outside the session, so it is allowed in every mode, plan mode
  included. After ten turns of Lyssa's without the list, a turn is reminded of
  it.
- **A sandboxed shell (macOS and Linux).** Shell commands run under Seatbelt
  (`sandbox-exec`) on macOS and under
  [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`) on Linux, the
  sandbox Flatpak and sandbox-runtime use there. Linux needs the `bubblewrap`
  package and unprivileged user namespaces, which Ubuntu 23.10 and later
  [restrict through AppArmor](https://ubuntu.com/blog/ubuntu-23-10-restricted-unprivileged-user-namespaces)
  unless bubblewrap has a profile (see [Install](#install)). Where the sandbox
  can't run, the shell runs without it and `/doctor` says why; if
  `RABIES_SHELL_SANDBOX` names a policy, every command is refused instead.
  - Writes are limited to the working directory, the temp directories, tool caches
    and any paths you add. Dotfiles, keys and launch agents can't be written; a
    session started in your home folder or `/` doesn't make it writable, since that
    would open all of them.
  - Files other programs run or obey can't be written anywhere, by name, so renaming
    a folder above one doesn't help: shell start-up files, `.envrc`, git hooks,
    `.vscode` and `.idea`, Claude Code's settings, commands, agents, skills and hooks,
    `.mcp.json`, and rabies's project plugins. `git init` still works: it may make the
    hooks folder and the samples git never runs. The list follows Anthropic's
    [sandbox-runtime](https://github.com/anthropics/sandbox-runtime), the sandbox
    Claude Code runs commands in.
  - A command that needs to write elsewhere, such as `aws sso login` into `~/.aws`,
    asks you in `approve` and `smart_approve`. The agent names the directory in the
    shell's `writable` after the sandbox refuses the write, and you allow it once,
    allow it for good (it joins `RABIES_SHELL_SANDBOX_WRITABLE` in the config file),
    or refuse. Claude Code asks the same way before it runs a refused command
    [outside its sandbox](https://code.claude.com/docs/en/sandbox-reference.md),
    where the whole command leaves the sandbox; here only that directory opens.
    You're asked about where a directory really is: a symlink named `build` that
    points at `~/.ssh` is asked about as `~/.ssh`, and a relative directory that
    leads outside the working directory is refused. Auto mode runs it without
    asking, as Claude Code's
    [`bypassPermissions`](https://code.claude.com/docs/en/permission-modes) does,
    unless it opens `/`, your home folder or a folder above it, which would leave
    nothing of the sandbox; that asks in every mode. Plan mode refuses, and a
    headless run refuses what would ask, since nobody is there to ask.
  - In plan mode there is no writing, and the shell reaches the network, whichever
    mode the session came from, so the agent can read what a plan rests on (docs,
    source, an issue tracker, a results page) with the tools it would use after
    approval. Plan mode is the same mode wherever it starts: from `approve` or
    `smart_approve` too, read-only commands run without asking.
  - It may write the repository's git metadata, so commits work, but not the files
    git runs code from or follows elsewhere: config, hooks, the `.git` entry and the
    worktree pointers. Changes there never show in `git diff`.
  - In every mode the shell can neither read, write nor connect to other agents'
    sessions, scratch folders or inbox sockets, nor the places
    `RABIES_SHELL_SANDBOX_PRIVATE` names. The file tools keep out of them too:
    `write`, `edit`, `splice`, `tree`, `read_image`, `analyze` and `summarize`
    refuse a path in one, resolved through links and `..` as the system would, with
    the shell's "Operation not permitted", and leave them out of a directory walk;
    `excerpt` runs under the read-only sandbox. It also has no way out of the
    sandbox, after sandbox-runtime: no `authd` (admin password prompts), no opening
    apps or documents, Apple Events or launchd jobs, no signalling or debugging
    processes outside the sandbox, no typing into the terminal (`TIOCSTI`), and no
    connecting to programs that run what they're sent: tmux (`TMUX` isn't passed on),
    Docker and its desktop runtimes, and the Emacs, Neovim and kitty servers.
  - On Linux the same policy is built from mounts: the system read-only, the
    writable places bound over it, then what stays shut inside them bound read-only
    over those, then the private places hidden under empty folders. Each command runs
    in its own session and process namespace, so it can't type into the terminal or
    signal anything outside, and it dies with rabies. The namespace ends with the
    command, so a server started with `&` stops when the command returns, as under
    sandbox-runtime; on macOS it keeps running. The per-user runtime folder
    (the session bus, through which `systemd-run --user` starts anything), the
    system bus (polkit's password prompts), Docker's, containerd's and Podman's
    sockets and the X server's cookie are hidden; the ssh agent stays reachable.
    Mounts work on paths, not names, so the names above are kept read-only where
    they exist, at the project's top and three folders down, and a missing
    `.claude`, `.agents`, `.vscode`, `.idea` or git hooks folder at the top gets an
    empty read-only placeholder while the command runs, as sandbox-runtime does. A
    new `.envrc`, `.mcp.json` or shell start-up file can still be made, since the
    programs that read those ask first, and so can a new `commondir` in the main
    repository's git folder, since git won't run with an empty one standing there.
    Sockets with no path ([abstract sockets](https://man7.org/linux/man-pages/man7/unix.7.html))
    belong to the network namespace, so plan mode bound for approval reaches none
    and the workspace policy reaches them as you do.
- **Commands that ask first.** The sandbox keeps a command to the working tree, but
  it can't see into another machine, so some commands ask, and plan mode refuses the
  ones that can't be undone. Auto mode asks only what Claude Code's
  [`bypassPermissions`](https://code.claude.com/docs/en/permission-modes) still asks,
  your own rules and removals of critical paths, so it runs a step that only throws
  work away. People accept 93% of the prompts Claude Code shows
  ([Anthropic](https://www.anthropic.com/engineering/claude-code-auto-mode)), and a
  question in auto mode stops the work until you come back to it.
  - A built-in list of steps that can't be undone. Formatting, partitioning or
    writing over a disk, destroying a pool, volume or dataset, changing an encrypted
    volume's keys, firmware boot entries and keys, and a forced delete over ssh of
    `/`, a folder just under it or the home folder ask in every mode. Discarding
    work git can't bring back (`reset --hard`, `clean -f`, `push --force`) and any
    other forced delete over ssh ask in `approve` and `smart_approve`; auto mode
    runs them. Their listing and dry-run forms don't ask.
  - Your own list, `RABIES_ASK_COMMANDS` in the config file: command names, such as
    `ssh`, or `ssh:db1` to ask only when an argument holds `db1`.
  - A rule holds for each command in a line (`a && b`, `$(…)`) and looks through
    `sudo`, `env`, `nice`, `xargs`, `sh -c '…'` and `ssh host '…'`, as
    [Claude Code's ask rules do](https://code.claude.com/docs/en/permissions#compound-commands).
    Commands are parsed with the bash grammar
    [Codex CLI uses for the same check](https://github.com/openai/codex/blob/main/codex-rs/shell-command/src/command_safety/is_dangerous_command.rs).
    The question names the command and offers no "always allow".
  - A command that asks to run outside the sandbox (the shell's `unsandboxed`), as
    Claude Code's `dangerouslyDisableSandbox` does: for a write the sandbox refuses
    by name, such as `.gitmodules` in a new worktree, which `writable` can't allow.
    It opens the whole sandbox, so it asks in every mode, auto too. The question
    starts on No and offers no "always allow"; plan mode refuses it.
- **`/goal`.** `/goal <condition>` keeps the agent working across turns. After each
  turn, a separate evaluator judges the condition met, not met or impossible. The
  evaluator is a model call with no tools that sees only the transcript.
  - The evaluator's reason steers the next turn.
  - The loop stops after three turns without a tool call.
  - While a goal is set, a `◎ /goal active` row under the status line says so and
    how long it has run, during its turns too; a status line command of your own
    doesn't hide it.
  - A condition that needs root, a password, someone's approval or a way around the
    sandbox counts as impossible.
  - The semantics follow
    [Claude Code's `/goal`](https://code.claude.com/docs/en/goal).
  - goose's `/grind`, which kept the agent going until the turn limit with nothing
    to judge when it was done, is gone; `/goal` does that job and can stop.
- **Checkpoints and `/rewind`.** Before each prompt, the working directory is
  snapshotted into a shadow git repository under rabies's data directory.
  - `/rewind` lists the checkpoints, each with the files its prompt's turn changed.
  - `/rewind N` restores files and conversation to before prompt N.
  - `/rewind N code` and `/rewind N chat` restore only one of the two.
  - `/rewind N summarize-up-to` summarizes the conversation before prompt N where
    it stands, keeping what followed in the context; `/rewind N summarize-from`
    summarizes it from prompt N on, keeping what came before. Either takes
    instructions for what the summary is to focus on after it, as `/compact` does
    with `/compact [instructions]`. The semantics follow the "Summarize up to here"
    and "Summarize from here" actions of
    [Claude Code's checkpointing](https://code.claude.com/docs/en/checkpointing).
  - `/rewind undo` reverses the last rewind.

  The snapshot is of the directory, not of rabies's own edits, so changes made
  through the shell come back too. The project's `.git` and its ignored files are
  left alone. A nested repository, such as a submodule, gets a snapshot of its own,
  and a restore covers it too.
- **Side questions with `/btw`.** `/btw question` asks the model about the work so
  far from the conversation alone, with no tools. The question and the answer stay out
  of the history the model keeps; the answer shows in the transcript, and a later side
  question is asked again with the earlier twenty until `/btw clear`. Each side question
  is a request of its own, so a long conversation costs a full request. The semantics
  follow [Claude Code's `/btw`](https://code.claude.com/docs/en/interactive-mode#side-questions-with-btw).
- **Claude Code's instruction files as a fallback.** Where rabies finds no
  `.goosehints` or `AGENTS.md`, it reads the files Claude Code would read in the
  same place:
  - `CLAUDE.md`, `.claude/CLAUDE.md` and `CLAUDE.local.md` in each directory;
  - `~/.claude/CLAUDE.md` for the user;
  - the rules in `.claude/rules/` and `~/.claude/rules/`.

  A rule with `paths:` frontmatter is read once a tool call touches a file its
  globs match. A project with an `AGENTS.md` gets only that.

  Claude Code's [auto memory](https://code.claude.com/docs/en/memory#auto-memory)
  for the project is read too, as Claude Code reads it, since rabies keeps none of its
  own: the first 200 lines of `MEMORY.md` (at most 25KB) at the start, from
  `~/.claude/projects/<project>/memory/`, where a git repository's worktrees share
  their main checkout's. The shell and the file tools may read the notes in that
  folder as the model needs them, and write none; the rest of `~/.claude/projects`,
  other projects' memory and every transcript, stays private.

  Claude Code's [hooks](https://code.claude.com/docs/en/hooks) run too, as Claude
  Code runs them: the `hooks` of `~/.claude/settings.json`, and of the project's
  `.claude/settings.json` and `.claude/settings.local.json` where Claude Code trusts
  the project (its trust dialog, in `~/.claude.json`), since those are commands the
  repository brings. `SessionStart` runs at the start and again after each
  compaction (`source: compact`), and what it gives goes in the system prompt;
  `PreToolUse` can refuse a call, with its reason for the model; `PostToolUse`
  speaks to the model beside the tool's result, and `PostToolUseFailure` beside a
  failed one's, a shell command that exited non-zero among them. The shell, write
  and edit reach them as Claude Code's `Bash`, `Write` and `Edit`, with Claude Code's
  input: the shell's result comes as `stdout`, `stderr` and `exit_code`, and a
  failure's `error` starts `Exit code N`. Each command gets `CLAUDE_PROJECT_DIR`. A
  hook's `"ask"` refuses the call, saying it wants your approval, since nothing there
  can ask you. Each command gets `RABIES_HOOK=1` too, so a hook can tell rabies from
  Claude Code. A hook that can't start, times out or exits other than 0 or 2 lets the
  call go ahead, as in Claude Code, unless it says `"onFailure": "block"`.
- **tmux logging enforced.** A capture of the terminal (tmux `pipe-pane`, `script`)
  sees only what the screen shows, and a command's full output reaches rabies
  through a pipe. `rabies --tmux-logging-enforced` (or
  `RABIES_TMUX_LOGGING_ENFORCED: true` in the config file) submits every tool call
  and its result to a capture process, and runs no shell command it hasn't
  acknowledged:
  - The capture listens on the unix socket `RT_CAPTURE_SOCKET` (default
    `/run/rt/raw/capture.sock`) and answers each line, a JSON row, with `OK`
    within five seconds. A row is `{"source", "kind", "ts", "session", "data"}`:
    a shell command's `tool_call` holds `cmd` and `cwd`, its `tool_result` `cmd`,
    `rc` and the whole of `stdout` and `stderr`; another tool's rows are capped at
    64 KiB.
  - The run starts only once the capture acknowledges a first row (`enforced from
    here`); otherwise it stops and names the socket. A shell command whose row isn't
    acknowledged doesn't run, and the model is told why. A result that isn't is
    told to the model, since the command already ran. Another tool's call goes
    ahead.
  - `/tmux-logging-enforced` turns it on or off for the rest of the session, for a
    session that starts with you at the keyboard and is handed to the agent later.
    Each way writes a marker row, `enforced from here` or `released`, and it turns
    on only once the capture acknowledges that row. `/tmux-logging-enforced status`
    shows the socket, how the last row went and how many rows are held.
  - While it is on, a row under the input box shows the socket and the last row:
    green when it was logged, red when the capture missed it, yellow while rows it
    missed earlier are still held.
  - A row the capture misses is held for it. Once the capture acknowledges a row
    again, each held row follows as a `message` row, `{"text", "row"}`: what came
    of the call, and the row as it would have gone. The held rows sit in rabies's
    data directory, readable only by you, and every hook that submits to the same
    socket shares them, Claude Code's too.
  - It is a Claude Code hook: `rabies capture-hook` on `PreToolUse`, `PostToolUse`
    and `PostToolUseFailure` with `"onFailure": "block"`, in every session of the
    run, subagents included, whatever `disableAllHooks` says, in place of any
    `capture-hook` in the settings, so a call is logged once. Claude Code on the
    same machine logs to the same capture by running `rabies capture-hook` from its
    settings; a row's `source` says which agent ran it, as rabies sets
    `RABIES_HOOK=1` for the hooks it runs.
  - The sessions' files go where `XDG_DATA_HOME` points, a tmpfs if you like.
- **`orchestrate`.** This subagent tool runs a fixed pipeline. Stages run in order,
  and the subagents within a stage run in parallel. Each stage gets the outputs of
  the stage before it. No model turn decides what runs next, and the parent hears
  back once, after the last stage. Subagents may delegate one level further down.
  An `each` stage can vote (`votes: 2` or `3`), as the panels of Claude Code's
  security scan workflow do: independent voters judge each output, the third only
  where the first two disagree, and the pipeline counts their `VERDICT <id>: <WORD>`
  lines itself, so the next stage gets a verdict per item (a majority, or SPLIT).
  The `/ultra` and `/deep-research` skills are built on it.
- **`/deep-research <question>`** follows Claude Code's command of that name: it
  splits the question into angles, researches each from the web in parallel, has
  three voters check every claim against its source, and writes a cited report
  from what survived; a claim the voters could not check is listed as unverified,
  not dropped as if refuted. Outside plan mode it saves `reports/<title>.md`; in
  plan mode the report comes back in the reply. Any skill runs as `/name args`, as
  in Claude Code.
- **Worktree isolation.** `isolation: "worktree"` on `delegate`, or on an
  `orchestrate` stage, gives each subagent its own git worktree. The worktree lives at
  `.rabies/worktrees/<id>`, on a new branch `rabies/<id>` made from `HEAD`, so
  parallel subagents can edit the same files.
  - When a subagent finishes, its leftover changes are committed to its branch and
    the worktree is removed, along with any build output inside it.
  - The result names the branch to merge. A branch with no changes is deleted.
  - Resuming the subagent checks the branch out again.
  - `orchestrate` reports list every branch the plan left.
- **Code read by item and edited by script.** The developer extension has
  [excerpt](https://github.com/Danglebary/excerpt) (`outline`, `show`, `uses` for
  Rust and TypeScript) and [splice](https://github.com/Danglebary/splice) (literal,
  count-checked edit scripts across files), run as their installed binaries. Their
  guards check every shell command: printing a source file's lines with `sed -n`,
  `head`, `tail` or `cat`, or editing in place with `sed -i`, `perl -i` or a one-off
  script, is refused with the excerpt or splice command to use instead. Without the
  binaries the tools say how to install them and the guards stand aside. The session
  remembers which files it has read with `show` or changed with `edit`, `splice` and
  `write`. `write` refuses to overwrite one that changed on disk since, as a formatter
  or the user may have changed it, and says to read it again. What goes back after the
  context is compacted takes a fifth of the room the compaction threshold frees, at
  about four characters to a token. Your newest messages take up to half of it (see
  compaction below); the skills it had loaded go back next, the five
  most recent with the text the model was given, so a long task keeps its instructions
  across the summary; then the files it read or changed go back as they are on disk,
  the five most recent, each cut at 400 lines, 16 KB or at what is left, so the model
  goes on editing without reading them again.
  The tool calls of a turn run at the same time; `write`, `edit` and `splice` take
  turns, so two edits made together to one file both land.
- **Compaction works in a window, as Claude Code's does.**
  - A model with a 1M-token context compacts at 80% of a 400K window, as
    [Claude Code's `auto` window is 400K there](https://code.claude.com/docs/en/model-config#compaction-near-400k-on-a-1m-model)
    to keep long sessions cheaper. A smaller model compacts at 80% of its own
    window, by 225K at most, below OpenAI's long-context price tier.
  - `/autocompact` shows the window and where the current model compacts;
    `/autocompact 500k`, `1M` or `200` (thousands) sets it, at least 100K and never
    more than a model's own window, saved as `RABIES_AUTO_COMPACT_WINDOW`;
    `/autocompact auto` goes back to the default.
  - Before summarizing, old large tool results give way to a placeholder in the
    model's copy, oldest first, as
    [Anthropic's context editing](https://platform.claude.com/docs/en/build-with-claude/context-editing)
    clears them. The three most recent stay, and so do short results and the ones
    a skill was loaded from. It's used only when it frees room for a while, since
    each clearing breaks the prompt cache; otherwise the summary runs. Your history
    keeps every result as it was.
  - What was said stays word for word. A summary the model writes can drop or
    reword an instruction still in force, so the newest messages you and other
    sessions sent, up to about 20,000 tokens, go back ahead of the summary as they
    were written, as
    [Codex keeps them](https://github.com/openai/codex/blob/c97bbfb31ff9580524d3d2f6441fe7e51f94825f/codex-rs/core/src/compact.rs#L73).
    The one that crosses the limit keeps its start. The per-turn card, skills, tool
    results and earlier summaries don't count, and the next compaction keeps them
    again.
- **An answer cut by the output limit resumes.** When the model stops at its output
  limit, mid-answer or after reasoning alone, the turn goes on: the model is asked to
  resume exactly where it stopped, without apology or recap, up to three times. The
  warning that the answer may be incomplete is printed once, at the end of the turn,
  and only when the answer stayed cut: one the model resumed is whole again. A reply
  that produced nothing at all cannot be resumed, so the turn ends there with the
  warning. A thinking-only reply that stopped short of the limit is asked to continue
  as before.
- **Web tools.** `web_search` queries a SearXNG instance, asking for the `general`
  and `it` categories and ranking by SearXNG's own score. `web_fetch` returns a page
  as markdown.
- **Peer messaging.**
  - `peers` lists the Claude Code and rabies sessions on this machine, by name.
  - `peer_send` writes into their inbox sockets, in Claude Code's cross-session
    format whichever kind of session receives it.
  - An interactive rabies session listens on `~/.local/state/rabies/inbox/<pid>.sock`
    for replies and new messages, and lists itself where Claude Code sessions list
    themselves (`~/.claude/sessions/<pid>.json`), under the name its title shows and
    as busy, waiting or idle. So `claude agents`, and ListAgents and SendMessage in
    any Claude Code session, find it by name, and so does `peer_send`; `rabies:<pid>`
    still works. Claude Code doesn't document that file's fields, so the entry has
    the ones Claude Code 2.1.322 was seen to check; it goes when the session closes,
    and Claude Code drops it if the process dies first.
  - A session goes by one name everywhere: its title, its listing and the name it
    signs messages with are the name it was given, or until it has one, `rabies · `
    and its directory. A sender's name shows as the sender wrote it, less control
    and invisible characters and `"<>`, so it matches the list and a reply by name
    reaches it.
  - A peer's message reaches the model as a request from another agent, never as the
    user's approval.
  - It goes to the model as Claude Code takes one: at once when the prompt is
    waiting, and during a turn at the turn's next step, beside the next tool result,
    as a message you type during a turn goes, so a reply doesn't answer a brief that
    a newer one already replaced. One the turn ends before reaching goes next.
    Whatever you were typing comes back as the draft. The prompt only returns for a
    key, so the host sends it one, as it does on a resize. Unhosted
    (`RABIES_HOST=off`), a message that comes while the prompt waits goes with your
    next Enter. Taking back what you queued (Up) leaves peers' messages in.
  - A session in auto mode holds a message from a session that asks before running
    tools until your Enter hands it over, as Claude Code does. Two sessions in auto
    mode can keep answering each other; nothing limits that yet.
- **Terminal.** The rest of the CLI changes are smaller:
  - the input sits between two rules, as in Claude Code, with a status line under
    it showing mode, model, context use and cost; a command of your own can replace
    it;
  - typing `/` opens a menu of the commands that match under the input, with what
    each does: the prompt's own, goose's, recipes and skills. Up and Down pick one,
    Tab completes it and Enter runs it, as in Claude Code. A command's name, once it
    names one, shows in bright blue in the input, the box under a turn and the
    scrollback. `/rename` renames the session;
  - the terminal's title names the session as the input box does, as Claude Code's
    does: ◐ and ◑ in turn before the name while the session works, ✳ while it waits
    on you, and `rabies · ` and the directory until it has a name. VS Code puts a
    program's title on its tab only for the agents it knows (Claude Code, Codex,
    Copilot, Gemini, Command Code); `"terminal.integrated.tabs.title": "${sequence}"`
    shows it for every tab, and a tab with no title shows its process as before;
  - Claude Code's session commands: `/resume [name]` lists the earlier sessions,
    newest first and filtered as you type, and continues the one picked the way
    `rabies session --resume` would, history and all; `/fork [name]` continues in a
    copy and leaves the session as it was; `/export [file]` writes the conversation as
    Markdown, or copies it to the clipboard;
  - `/model` alone lists the models the provider offers, filtered as you type, as
    Claude Code's does; "Another provider…" lists the providers, asks for the key of
    one that has none the way `rabies configure` does, then lists its models. The
    pick holds for the session; `/model <name>` still switches by name;
  - `/effort` sets how hard the model thinks, as [Claude Code's
    does](https://code.claude.com/docs/en/model-config.md): alone it lists the
    levels the model takes (GLM 5.3 takes low, high and max), or it takes one by
    name. Max is the default, sent unless another level is saved, so rabies thinks
    as hard as the model allows; a model without max gets its highest. Another level
    holds for the session and is saved; picking max, or `auto`, clears the saved
    one. A level the model lacks falls back to the next one below. The same list turns
    ultra mode on or off for the session, where Claude Code has its ultracode toggle:
    each turn then reminds Lyssa to split work too broad for one context across
    subagents with `orchestrate`. The status line shows the level and `ultra`;
  - `/mode` alone lists the modes to pick from, as `/model` lists models;
  - a paste of more than three lines or 800 characters collapses to
    `[Pasted text #1 +42 lines]`, as in [Claude
    Code](https://code.claude.com/docs/en/terminal-config.md#paste-large-content), at
    the prompt and in the box under a running turn. The full text is sent, and
    Backspace or Ctrl+W right after a chip removes all of it;
  - Claude Code's custom commands, `.claude/commands/*.md` in the project and in
    `~/.claude/commands`, are skills here, as Claude Code itself now treats them:
    `/name args` runs one with `$ARGUMENTS` filled in. A skill of the same name wins.
    Claude Code's `` !`command` `` lines and `allowed-tools` are not supported;
  - Option+Enter adds a newline (with "Use Option as Meta key" on, as Claude Code
    has Terminal.app set), as Ctrl+J and `\` then Enter do, in the prompt and in the
    box under a running turn. Terminal.app sends Shift+Enter as a plain Enter, so no
    program there can tell the two apart; Claude Code's [terminal
    notes](https://code.claude.com/docs/en/terminal-config) leave Terminal.app off the
    list where Shift+Enter works;
  - a status line at the bottom of every turn that says what the turn is doing
    (waiting for the model, writing, running a command, editing a file) and for how
    long, with output scrolling above it;
  - the input box stays under it while the agent works, and queues as Claude Code's
    does ([its docs](https://code.claude.com/docs/en/interactive-mode.md)). Enter
    queues what you type, and goose's steer queue puts it in before the model's next
    call. A command that only changes a setting applies at once, so the turn can be
    steered: `/mode <name>`, `/plan` (its task, if any, goes to the model) and
    `/effort <level>` or `/effort ultra`; Shift+Tab cycles the mode, as at the
    prompt. Any other slash command queues to run when the turn ends. Esc interrupts, as Ctrl+C
    does, and what is queued goes next. Shift+Enter sends what is queued and typed
    now: a tool still running is stopped and comes back with what it printed, and the
    turn goes on to the message; with no tool to stop, the turn is interrupted and the
    message goes next. Ctrl+Enter does the same. Both need a terminal that tells them
    from Enter: kitty, Ghostty, WezTerm, foot and iTerm2 speak the
    [kitty keyboard protocol](https://sw.kovidgoyal.net/kitty/keyboard-protocol/),
    which the box turns on while it reads keys. Terminal.app sends plain Enter for
    both, and Return isn't among the keys its profiles can remap. Ctrl+X Ctrl+S
    works in every terminal, and the box names whichever key yours can send. Up
    from the box's first line takes back what is
    queued into it, one entry per line, to edit or drop. Text typed and not sent comes
    back in the prompt;
  - tool output collapsed as in Claude Code: a read shows how many lines it read,
    anything else its first four lines and how many more there are. Ctrl+O at the
    prompt opens all of it in `$PAGER` (`less -R` by default), newest first, and
    `/r` prints it in full;
  - a bell and a macOS notification after long turns;
  - diffs for edits;
  - `@file` mentions;
  - a bat beside the session info that flaps until it scrolls off the top. A terminal
    can't tell a program where its output has scrolled to, so rabies runs an
    interactive session in a pseudo-terminal it hosts, as script(1) and tmux do, and
    tracks the screen itself. `RABIES_HOST=off` runs a session unhosted, with a still
    bat;
  - no flicker from the status line and the box under it: each redraw, and each
    lift-print-redraw around output, is one [synchronized
    update](https://gist.github.com/christianparpart/d8a62cc1ab659194337d73e399004036)
    (mode 2026), which a terminal that supports it shows at once. The host holds
    output while an update is open, up to 50 ms, and writes it whole, so a terminal
    that ignores the mode gets whole redraws too;
  - the screen drawn again when the terminal's width changes, as Claude Code draws
    it: a terminal rewraps its lines, which breaks the rules and the input box. Once
    the width holds, the host has the session clear the screen and draw the session
    info, the conversation and the input again, with what was typed kept, and the
    bat drawn again flaps again. A resize during a turn is caught up at the next
    prompt;
  - markdown tables drawn with box-drawing borders and wrapped to the terminal's
    width by [comfy-table](https://crates.io/crates/comfy-table), so a row longer
    than the window keeps its columns instead of being folded by the terminal.
    [pulldown-cmark](https://crates.io/crates/pulldown-cmark) reads each table as
    GitHub does ([GFM tables](https://github.github.com/gfm/#tables-extension-)):
    escaped pipes stay in their cells, columns keep their alignment, bold, italics
    and code are styled, and a link shows its address. A rule parts the rows only
    when a cell wraps;
  - Nerd Font glyphs where goose used emoji, so the terminal font should be a
    [Nerd Font](https://www.nerdfonts.com/).
- **No telemetry.** The CLI is built without goose's usage telemetry and its
  consent prompt.
- **`rabies update` installs rabies releases.** It is goose's own updater, pointed at
  this fork. It downloads the latest release, checks the release's
  [SLSA build provenance](https://slsa.dev/spec/v1.0/provenance) with
  [Sigstore](https://docs.sigstore.dev/) to confirm that this repository's
  `rabies-release` workflow built it, and then replaces the binary.

## Install

Releases are built for Apple silicon Macs and x86-64 Linux:

```sh
curl -fsSL https://github.com/mojibake-dev/rabies/releases/latest/download/rabies-aarch64-apple-darwin.tar.bz2 \
  | tar -xj -C ~/.local/bin rabies
rabies configure
rabies session
```

On Linux, the archive is `rabies-x86_64-unknown-linux-gnu.tar.bz2`. It needs glibc
2.28 or later (RHEL 8, Debian 10, Ubuntu 18.10 and on), and the `bubblewrap`
package for the shell sandbox. On Ubuntu 23.10 and later, load Ubuntu's AppArmor
profile for bubblewrap too, which lets it make user namespaces with the
restriction left on (the release workflow tests the sandbox this way):

```sh
sudo apt install bubblewrap apparmor-profiles
sudo install -m 644 /usr/share/apparmor/extra-profiles/bwrap-userns-restrict /etc/apparmor.d/
sudo apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict
```

After that, `rabies update` installs each new release. Each release is a new
ad-hoc-signed binary, so macOS asks once per release whether rabies may read the
keychain items it saved before.

From source, building needs the Rust toolchain pinned in `rust-toolchain.toml`:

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
`cargo clean` when you are done. goose's unit tests keep to files of their own: without
`RABIES_PATH_ROOT` a test build uses a temporary root, never your config, sessions,
plugins or keychain.

## Configuration

Settings go in the config file or the environment. Every goose setting `GOOSE_X`
is also `RABIES_X`, which wins when both are set, and the config file is written
with the `RABIES_` names. The code keeps goose's names, so upstream merges stay
small.

| Key | Default | Effect |
| --- | --- | --- |
| `RABIES_SHELL_SANDBOX` | `workspace` | `off` runs the shell unsandboxed |
| `RABIES_SHELL_SANDBOX_WRITABLE` | | Extra writable paths, `:`-separated, `~` for home; "always" at a sandbox-write prompt adds one |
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
- **bubblewrap** builds a sandbox from Linux namespaces an unprivileged user may
  make: a mount namespace whose tree it assembles, plus process and network
  namespaces. Kerrisk's [Namespaces in operation](https://lwn.net/Articles/531114/)
  (LWN) explains them; Biederman's
  [Multiple Instances of the Global Linux Namespaces](https://www.kernel.org/doc/ols/2006/ols2006v1-pages-101-112.pdf)
  (OLS 2006) is the design they come from. Paths reach bubblewrap as separate
  arguments, never through a shell.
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
  The code fixes the order of steps, not a model. Its votes follow the panel in
  Anthropic's published `claude-security` scan workflow (up to three voters, a
  quorum of two, the count done in code), and `/deep-research` follows the
  [bundled workflow](https://code.claude.com/docs/en/workflows#bundled-workflows) of
  that name and Anthropic's deep-research skill: concepts, not code.
- **Peer messaging** writes the line format Claude Code 2.1.224 uses for
  cross-session messages. That format is undocumented and was read off the wire, so
  a Claude Code update can break it.

## Not done yet

- Workflow scripts with loops and resume; background agents and shells; `/loop`.
- LSP and notebook tools.
- A network allowlist and a deny-by-default profile. Submodules'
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

This repository is a GitHub fork of `aaif-goose/goose`. Upstream history is merged
in, not squashed, so `git diff upstream/main...master` lists every change rabies
makes to goose. New code goes in its own modules where possible, marked `rabies`
in their headers, to keep merges small.

Two workflows keep it current, and they are the only workflows that run here:

- **`rabies-sync`, nightly.** It merges goose's `main` into master with
  [`-X ours`](https://git-scm.com/docs/merge-strategies#Documentation/merge-strategies.txt-ours):
  - where upstream and rabies changed the same lines, the rabies side is kept, and
    the merge commit lists those files;
  - all other upstream changes come in;
  - a conflict that keeping the rabies side can't settle stops the merge before
    the upstream commit that causes it. One example is upstream changing a file
    that rabies deleted. That commit gets an `upstream-conflict/<sha>` branch and an
    issue, to merge by hand.

  The merge goes to the `upstream-sync` branch, and master moves there only when
  clippy and the goose and goose-cli tests pass. The workflow also turns off any
  workflow that upstream adds. The script is `.github/rabies/upstream-sync.sh`, and
  `DRY_RUN=1` runs it locally without pushing.
- **`rabies-release`, Thursdays.** It builds master for Apple silicon and x86-64
  Linux, tests the Linux shell sandbox under bubblewrap, attests both archives'
  provenance and publishes one release, unless master hasn't changed since the
  last one. Run it from the Actions tab to release sooner, or from a branch with
  `publish` off to build and test that branch without releasing. macOS builds on
  an Intel runner (`macos-15-intel`) and cross-compiles for arm64, since GitHub's
  arm64 runners went short of machines for days; Linux builds in goose's
  manylinux_2_28 container. Neither publishes unless `lipo` or `readelf` reports
  the right architecture, and `rabies update` accepts only a release this workflow
  signed on master.

`dev/mock-model.mjs` is a scripted stand-in for the Anthropic API. It drives the
real binary through these features without a paid model.

## License

Apache-2.0, as goose is. See [LICENSE](LICENSE). rabies is a modified version of
goose; the [Upstream](#upstream) section shows how to list the changes.

The bat is the top-left bat of an open-use GIF posted to
[r/IndieGaming](https://www.reddit.com/r/IndieGaming/comments/qef5ay/), transcribed
cell for cell.
