// A scripted Anthropic Messages API for driving the real rabies binary through
// features end to end without spending on a model: orchestrate and nested delegation,
// plan mode, web tools, peers, /goal (it also plays the goal evaluator), /rewind and
// worktree isolation.
// It plays the parent and every subagent, deciding from the system prompt and the first
// user message who is asking and which scenario runs.
//
// usage: node dev/mock-model.mjs PORT LOGFILE
//   GOOSE_PROVIDER=anthropic GOOSE_MODEL=claude-sonnet-4-5 ANTHROPIC_HOST=http://127.0.0.1:PORT \
//   ANTHROPIC_API_KEY=mock GOOSE_MODE=auto rabies run -t 'run plan'
// Scenarios start with: run pipeline, run nested, run plan, run web, run peers,
// run direct, run worktrees (in a git repository), run sandbox DIR (a write outside it), a /goal naming fib.py, make notes
// (then /rewind), list tools, show context FILE, show ui (the status line, collapsed
// output, excerpt and the shell's guards; it answers slowly so the status line shows,
// and logs any message typed during the turn that contains "steer:"). A model list request
// gets an empty list.
import http from 'http';
import fs from 'fs';

const port = Number(process.argv[2] || 8788);
// /deep-research voters per finding set, in the order they first ask.
const voterSeat = {};
const logFile = process.argv[3] || 'mock.log';
const log = (line) => fs.appendFileSync(logFile, line + '\n');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const flat = (c) =>
  typeof c === 'string'
    ? c
    : (c || [])
        .map((b) => (b.type === 'text' ? b.text : b.type === 'tool_result' ? flat(b.content) : ''))
        .join('\n')
        .replace(/\s*<turn-context>[\s\S]*?<\/turn-context>\s*/g, '');

let inflight = 0;
let maxInflight = 0;
let n = 0;

const say = (t) => [{ type: 'text', text: t }];
// A reply the output limit cut off: Anthropic's `max_tokens` stop.
const cut = (t) => Object.assign(say(t), { stop: 'max_tokens' });
const call = (name, input) => [{ type: 'tool_use', id: `toolu_${++n}`, name, input }];

function decide(body) {
  const system = flat(body.system);
  const tools = (body.tools || []).map((t) => t.name);
  const tool = (name) => tools.find((t) => t === name || t.endsWith('__' + name));
  const msgs = body.messages;
  const first = flat(msgs[0]?.content);
  const last = flat(msgs[msgs.length - 1].content);
  const called = (name) =>
    msgs.some(
      (m) => m.role === 'assistant' && Array.isArray(m.content) &&
        m.content.some((b) => b.type === 'tool_use' && b.name.endsWith(name)),
    );

  // A summarization (a compaction, or /rewind's summarize-up-to and summarize-from):
  // logs which scenario prompts the summarized stretch held.
  if (system.includes('An llm context limit was reached') || last.includes('being compacted to free up context')) {
    const asked = system + ' ' + msgs.map((m) => flat(m.content)).join(' ');
    const held = [...new Set(asked.match(/run \w+(?: \w+)?/g) || [])];
    const focus = (asked.match(/focus this way:[^\n]{0,60}/i) || asked.match(/focus on the tables/) || [''])[0];
    log(`SUMMARIZE system=${system.includes('An llm context limit') ? 'standalone' : 'in-band'} holds=${JSON.stringify(held)} focus=${JSON.stringify(focus)}`);
    return say(`SUMMARY of a stretch that held ${held.join(', ') || 'no scenario'}`);
  }
  // `/btw`: a side question, answered without tools.
  if (system.includes('side question')) {
    log(`BTW asked=${JSON.stringify(last.slice(-80))} tools=${tools.length}`);
    return say('BTW: you ran the table and cut scenarios.');
  }
  // `show context`: each message the model sees, role and opening words.
  if (flat(msgs.at(-1).content).includes('show context') && !system.includes('title')) {
    log(`CONTEXT\n${msgs.map((m) => { const t = flat(m.content); const named = [...new Set(t.match(/\b(run \w+(?: once)?|SUMMARY|Files you read)/g) || [])]; return `  ${m.role}: ${JSON.stringify(t.slice(0, 70))}${named.length ? ' holds ' + named.join(' + ') : ''}`; }).join('\n')}`);
    return say('context shown');
  }
  if (system.includes('specialized subagent')) {
    const id = (first.match(/Subagent ID: (\S+)/) || [])[1];
    const task = first.split('\n\n')[1] || '';
    const input = first.includes('# Input') ? first.slice(first.indexOf('# Input')) : '';
    if (called('final_output')) return say('done');
    log(`subagent ${id} task="${task.split('\n')[0]}" input=${input ? JSON.stringify(input.replace(/\n+/g, ' | ')) : 'none'} delegate=${!!tool('delegate')} orchestrate=${!!tool('orchestrate')}`);
    if (task.includes('give up')) return say('I give up.');
    // A plan's reviewer reports what it found, ending with the count.
    if (task.startsWith('Review this plan')) {
      return call(tool('final_output'), { summary: '1. The plan never names which NOTES.md.\n2. Nothing checks the line was written.\n\nFindings: 2' });
    }
    if (task.startsWith('WT')) {
      if (task.includes('change nothing')) return call(tool('final_output'), { summary: 'changed nothing' });
      const file = task.split(' ')[2];
      if (!called('shell')) {
        return call(tool('shell'), {
          command:
            `pwd; git branch --show-current; echo x > ${file} && git add ${file} && ` +
            `git -c user.name=m -c user.email=m@example.com -c commit.gpgsign=false commit -q -m ${file} && ` +
            `echo left > left-${file}; ` +
            `(echo '[core]' >> "$(git rev-parse --git-common-dir)/config") 2>/dev/null && echo GUARD-OPEN || echo GUARD-HELD`,
        });
      }
      log(`subagent ${id} shell:\n${last}`);
      return call(tool('final_output'), { summary: `wrote ${file}` });
    }
    if (task.startsWith('NEST')) {
      if (!called('delegate')) {
        if (!tool('delegate')) return say('no delegate tool offered');
        return call(tool('delegate'), { instructions: 'leaf task', max_turns: 3 });
      }
      if (!last.includes('completed:')) return say('waiting');
      return call(tool('final_output'), { summary: `nested ok <- ${last.trim()}` });
    }
    // /deep-research: two researchers, three voters per finding set, one writer.
    if (first.includes('VOTE verify')) {
      const item = first.includes('angle-A') ? 'A' : 'B';
      voterSeat[item] = (voterSeat[item] || 0) + 1;
      const seat = voterSeat[item];
      const lines = item === 'A'
        ? ['VERDICT C1: SUPPORTED', '- **VERDICT C2: weak**']
        : [`VERDICT C1: ${seat === 2 ? 'UNSUPPORTED' : 'SUPPORTED'}`];
      log(`VOTER ${id} item=${item} seat=${seat} -> ${lines.join(' ; ')}`);
      return call(tool('final_output'), { summary: `Checked the claims.\n${lines.join('\n')}` });
    }
    if (first.includes('VOTE write the report')) {
      return call(tool('final_output'), { summary: `REPORT from:\n${input}` });
    }
    if (first.includes('VOTE research angle A')) {
      return call(tool('final_output'), { summary: 'angle-A: C1 a1 (https://a.example) ; C2 a2 (https://a2.example)' });
    }
    if (first.includes('VOTE research angle B')) {
      return call(tool('final_output'), { summary: 'angle-B: C1 b1 (https://b.example)' });
    }
    const summary = task.split('\n')[0] + (input ? ` <- [${input.replace(/^#.*\n+/gm, '').replace(/\n+/g, ' ; ')}]` : '');
    return call(tool('final_output'), { summary });
  }

  // /goal's evaluator: a separate tool-less call, judged only from tool output.
  if (system.includes('goal evaluator')) {
    const evidence = (first.match(/\[tool result\][^\n]*/g) || []).join(' ');
    const verdict = /(^|\D)377(\D|$)/.test(evidence)
      ? { verdict: 'met', reason: 'the tool output shows fib.py printing 377 last' }
      : { verdict: 'not_met', reason: 'no tool output shows fib.py yet; write it and run python3 fib.py | tail -1' };
    log(`EVALUATOR tools=${tools.length} -> ${verdict.verdict}`);
    return say(JSON.stringify(verdict));
  }
  if (first.includes('fib.py') || msgs.some((m) => flat(m.content).includes('fib.py'))) {
    const nudged = msgs.some((m) => m.role === 'user' && flat(m.content).includes('independent check says'));
    if (!nudged) return say('I will get to fib.py soon.');
    if (!called('shell')) {
      return call(tool('shell'), {
        command: "printf 'a, b = 0, 1\\nfor _ in range(15):\\n    print(a)\\n    a, b = b, a + b\\n' > fib.py && python3 fib.py | tail -1",
      });
    }
    log(`GOAL agent saw: ${last.slice(0, 200)}`);
    return say('fib.py written and run.');
  }

  // /rewind: the turn writes a file through the write tool, then answers.
  if (first.includes('make notes')) {
    if (!called('write')) return call(tool('write'), { path: 'notes.txt', content: 'written by the agent' });
    return say('notes written.');
  }
  // `show turn`: what reached the model this turn: the ultra reminder, the request's
  // parameters (effort), and the last message, whose length shows a paste arrived whole.
  const everything = JSON.stringify(msgs);
  if (flat(msgs.at(-1).content).includes('show turn') && !system.includes('title')) {
    const params = Object.fromEntries(
      Object.entries(body).filter(([k]) => !['messages', 'tools', 'system', 'stream'].includes(k)),
    );
    const user = [...msgs].reverse().find((m) => m.role === 'user' && !flat(m.content).includes('Ultra mode is on'));
    const said = flat(user?.content);
    log(`TURN ultra=${everything.includes('Ultra mode is on')} params=${JSON.stringify(params)} user_len=${said.length} user=${JSON.stringify(said.slice(0, 120))}`);
    return say('turn shown');
  }
  if (first.includes('show context')) {
    // Logs the system prompt, then reads the named file and logs the result, with any
    // hints that file's path brought in.
    if (!called('shell')) {
      log(`SYSTEM:\n${system}\n`);
      const file = (first.match(/show context (\S+)/) || [])[1] || 'README.md';
      return call(tool('shell'), { command: `head -3 ${file}` });
    }
    log(`TOOL RESULT:\n${last}\n`);
    return say('context shown');
  }
  if (first.includes('show ui')) {
    const steps = [
      () => call(tool('shell'), { command: 'sleep 2; seq 1 30' }),
      () => call(tool('excerpt'), { op: 'outline', path: 'crates/goose-cli/src/session/status.rs' }),
      () => call(tool('shell'), { command: "sed -n '1,5p' crates/goose-cli/src/session/status.rs" }),
    ];
    const done = msgs.filter(
      (m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use'),
    ).length;
    if (done > 0) log(`UI step ${done} result: ${JSON.stringify(last.slice(0, 300))}`);
    const steered = msgs.filter((m) => m.role === 'user').map((m) => flat(m.content)).filter((t) => t.includes('steer:'));
    if (steered.length) log(`UI steered by step ${done}: ${JSON.stringify(steered.map((t) => t.slice(t.indexOf('steer:'))))}`);
    if (done < steps.length) return steps[done]();
    return say('First line of the answer.\nSecond line, **bold** across\nthe break.\nLast line.');
  }
  if (first.includes('list tools')) {
    log(`TOOLS: ${tools.join(',')}`);
    return say('listed');
  }
  if (first.includes('run worktrees')) {
    if (last.includes('finished:')) {
      log(`PARENT REPORT:\n${last}\n`);
      return say('report received');
    }
    if (called('orchestrate')) return say('premature');
    return call(tool('orchestrate'), {
      max_turns: 4,
      stages: [
        {
          name: 'implement',
          isolation: 'worktree',
          tasks: ['WT write alpha.txt', 'WT write beta.txt', 'WT change nothing'],
        },
        { name: 'review', tasks: ['review the branches'] },
      ],
    });
  }
  if (first.includes('# Loaded Skill: deep-research')) {
    const question = (first.match(/ARGUMENTS: (.*)/) || [])[1];
    if (last.includes('finished:')) {
      log(`DEEP REPORT:\n${last}\n`);
      return say('report received');
    }
    if (called('orchestrate')) {
      log(`DEEP premature: ${last}`);
      return say('premature');
    }
    log(`DEEP skill loaded: question=${JSON.stringify(question)} votes in skill=${first.includes('votes: 3')}`);
    return call(tool('orchestrate'), {
      max_turns: 3,
      context: `Question: ${question}`,
      stages: [
        { name: 'research', tasks: ['VOTE research angle A', 'VOTE research angle B'] },
        { name: 'verify', each: 'VOTE verify. Verdict words: SUPPORTED, WEAK, UNSUPPORTED.', votes: 3 },
        { name: 'report', tasks: ['VOTE write the report'] },
      ],
    });
  }
  if (first.includes('run pipeline')) {
    if (!tool('orchestrate')) return say(`no orchestrate tool; tools: ${tools.join(',')}`);
    if (last.includes('finished:')) {
      log(`PARENT REPORT:\n${last}\n`);
      return say('report received');
    }
    if (called('orchestrate')) {
      log(`PARENT premature: ${last}`);
      return say('premature');
    }
    return call(tool('orchestrate'), {
      max_turns: 3,
      stages: [
        { name: 'find', tasks: ['find bug A', 'find bug B', 'find bug C, or give up'] },
        { name: 'verify', each: 'verify this finding' },
        { name: 'report', tasks: ['merge the verified findings'] },
      ],
    });
  }

  // Scripted tool sequences: each step logs what rabies answered to the one before.
  const script = (name, steps) => {
    const done = msgs.filter(
      (m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use'),
    ).length;
    if (done > 0) log(`${name} step ${done} result:\n${last.slice(0, 1500)}\n`);
    if (done < steps.length) return steps[done]();
    return say(`${name} scenario finished`);
  };
  // `run plan entry`: the model asks to plan, then presents a plan; after "Yes, with a
  // clear context" the next request starts from the plan alone.
  if (first.includes('cleared the context')) {
    log(`CLEARED messages=${msgs.filter((m) => m.role !== 'system').length} present_plan_offered=${!!tool('present_plan')} first=${JSON.stringify(first.slice(0, 100))}`);
    return say('carrying out the plan from a clear context');
  }
  if (first.includes('run plan entry')) {
    return script('ENTRY', [
      () => call(tool('enter_plan_mode'), {}),
      () => call(tool('present_plan'), { plan: '1. Add a line to NOTES.md.\n2. Say it is done.' }),
    ]);
  }
  // The scenarios below run several to a session, so they go by the latest prompt that
  // names one, and count only what followed it.
  const at = msgs.findLastIndex((m) => m.role === 'user' && /\brun (cut|stale|table|notion|sshcheck|present|ask|sleep|rules|tasks|private|capture)\b/.test(flat(m.content)));
  // A prompt after an empty reply arrives merged with the one before it: take the last.
  const merged = at < 0 ? '' : flat(msgs[at].content);
  const latest = merged.slice(merged.lastIndexOf('run ')).trim();
  const since = at < 0 ? [] : msgs.slice(at);
  // `run cut once|forever|empty`: replies stopped at the output limit. Each request
  // logs how many resume requests rabies has sent so far in the turn.
  if (latest.startsWith('run cut')) {
    const resumes = since.filter((m) => m.role === 'user' && flat(m.content).includes('hit the output limit and was cut off')).length;
    log(`CUT ${latest} request resumes=${resumes}`);
    if (latest.includes('empty')) return cut('');
    if (latest.includes('forever') || resumes === 0) return cut(`part ${resumes + 1} of a long answer`);
    return say('the rest of the answer');
  }
  // `run stale`: writes a file, changes it from the shell three seconds later, then
  // writes it whole again, which rabies should refuse; then edits it and writes again.
  // `run table`: an answer with a table whose cells hold paragraphs, code and links,
  // as Lyssa writes them, between two paragraphs.
  if (latest.startsWith('run table')) {
    return say([
      'Here is what changed:',
      '',
      '| Commit | What it does | Tests |',
      '|---|---|--:|',
      '| `547a3abbe` | **File writes take turns.** `write`, `edit` and `splice` hold one lock for the call. The server answers each tool call of a turn in its own task, so two edits to one file could both read it before either wrote it. | 3 |',
      '| `1409c4237` | *A skill loaded before a compaction is loaded again after it*, cut at 20,000 characters; see [the README](https://github.com/mojibake-dev/rabies#readme). | 12 |',
      '| `a6c89b43f` | An answer the output limit cut off is resumed, up to three times \\| a turn. | 2 |',
      '',
      'All three passed.',
    ].join('\n'));
  }
  // `run notion`: calls mock-mcp.mjs's `search`, then its `fetch`, and logs what came of
  // each (in plan mode both ask until the user says they only read).
  // `run sshcheck SOCKET`: from the shell, tries the ssh keys, the agent's socket named
  // directly, and a web page, and logs what each printed.
  if (latest.startsWith('run sshcheck')) {
    const socket = latest.split(/\s+/)[2] || '';
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) log(`SSHCHECK step ${done} result: ${JSON.stringify(last.slice(0, 300))}`);
    const steps = [
      () => call(tool('shell'), { command: 'echo "SSH_AUTH_SOCK=[$SSH_AUTH_SOCK]"; ls ~/.ssh; cat ~/.ssh/config | head -1' }),
      () => call(tool('shell'), { command: `SSH_AUTH_SOCK=${socket} ssh-add -l` }),
      () => call(tool('shell'), { command: "curl -sS -o /dev/null -w 'docs.freebsd.org %{http_code}' https://docs.freebsd.org/en/books/handbook/" }),
    ];
    return done < steps.length ? steps[done]() : say('sshcheck scenario finished');
  }
  // `run rules`: a command on the user's list, one on the built-in list over ssh, and one
  // on neither, logging what came of each (the first two ask in every mode).
  if (latest.startsWith('run rules')) {
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) log(`RULES step ${done} result: ${JSON.stringify(last.slice(0, 200))}`);
    const steps = [
      () => call(tool('shell'), { command: 'ssh build-host uptime' }),
      () => call(tool('shell'), { command: "echo ok && ssh build-host 'sudo mkfs.ext4 /dev/sdb1'" }),
      () => call(tool('shell'), { command: 'ls -d /tmp' }),
    ];
    return done < steps.length ? steps[done]() : say('rules scenario finished');
  }
  // `run tasks`: lays out three tasks (one subject carrying a terminal escape), starts
  // and completes the first, puts the third behind the second, reads the third and
  // tries to start it while it waits, logging what came of each.
  if (latest.startsWith('run tasks')) {
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) log(`TASKS step ${done} result: ${JSON.stringify(last.slice(0, 300))}`);
    const steps = [
      () => call(tool('task_create'), { tasks: [
        { subject: 'Read the loader', active_form: 'Reading the loader' },
        { subject: 'Add the \u001b[31msetting\u001b[0m', active_form: 'Adding the setting' },
        { subject: 'Test it' },
      ] }),
      () => call(tool('task_update'), { task_id: 1, status: 'in_progress' }),
      () => call(tool('task_update'), { task_id: 1, status: 'completed' }),
      () => call(tool('task_update'), { task_id: 3, add_blocked_by: [2] }),
      () => call(tool('task_get'), { task_id: 3 }),
      () => call(tool('task_update'), { task_id: 3, status: 'in_progress' }),
    ];
    return done < steps.length ? steps[done]() : say('tasks scenario finished');
  }
  // `run capture`: prints 500 lines from the shell, then makes a file, and logs what came
  // of each, for tmux logging enforced.
  if (latest.startsWith('run capture')) {
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) log(`CAPTURE step ${done} result: ${JSON.stringify(last.slice(0, 300))}`);
    const steps = [
      () => call(tool('shell'), { command: 'seq 1 500' }),
      () => call(tool('shell'), { command: 'touch made-by-agent && echo made' }),
    ];
    return done < steps.length ? steps[done]() : say('capture scenario finished');
  }
  // `run private DIR`: aims the file tools at DIR, which the config makes private: an
  // edit that misses (whose preview would show the file), a write into it, a tree of its
  // parent, and an edit through `..`; logs what came of each.
  if (latest.startsWith('run private')) {
    const dir = latest.split(/\s+/)[2] || '/nonexistent';
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) log(`PRIVATE step ${done} result: ${JSON.stringify(last.slice(0, 400))}`);
    const steps = [
      () => call(tool('edit'), { path: `${dir}/key`, before: 'no such text', after: 'x' }),
      () => call(tool('write'), { path: `${dir}/planted`, content: 'x' }),
      () => call(tool('tree'), { path: `${dir}/..` }),
      () => call(tool('edit'), { path: `${dir}/../${dir.split('/').pop()}/key`, before: 'no such text', after: 'x' }),
      // excerpt walks the parent itself, under the read-only sandbox.
      () => call(tool('excerpt'), { op: 'uses', target: 'SECRET', path: dir.split('/').slice(0, -1).join('/') }),
    ];
    return done < steps.length ? steps[done]() : say('private scenario finished');
  }
  // `run present`: asks a question, then on the next prompt presents a plan, and says
  // what came of it.
  if (latest.startsWith('run present')) {
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) return say(`plan answer: ${last.slice(0, 200)}`);
    if (!latest.includes('go')) return say('Which drive should the test use?');
    return call(tool('present_plan'), { plan: '1. Document the cutover in docs/plans.\n2. Add a ROADMAP item.' });
  }
  // `run ask`: asks the user three questions with ask_user: pick one, pick any and an
  // open one, and logs the answers that came back.
  if (latest.startsWith('run ask')) {
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) {
      log(`ASK result: ${JSON.stringify(last.slice(0, 400))}`);
      return say('ask scenario finished');
    }
    return call(tool('ask_user'), {
      questions: [
        { question: 'Erase media-2tb-copy on the 990 PRO?', options: [
          { label: 'Erase', description: 'the test gets the whole drive' },
          { label: 'Keep', description: 'the test shrinks to the free space' },
        ] },
        { question: 'Which checks should run first?', multiSelect: true, options: [
          { label: 'SMART', description: 'the drive reports its own health' },
          { label: 'badblocks', description: 'a read pass over every sector' },
          { label: 'fsck', description: 'the filesystem, unmounted' },
        ] },
        { question: 'Which host should I read first?' },
      ],
    });
  }
  // `run sleep`: a shell command that prints, then sleeps half a minute, for sending a
  // message now while it runs. Logs what came back and what was steered in after it.
  if (latest.startsWith('run sleep')) {
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done === 0) return call(tool('shell'), { command: 'echo started; sleep 30; echo finished' });
    const after = since.slice(since.findIndex((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')) + 1);
    log(`SLEEP after the call: ${JSON.stringify(after.map((m) => flat(m.content).slice(0, 160)))}`);
    return say(`answered: ${flat(msgs.at(-1).content).slice(0, 80)}`);
  }
  if (latest.startsWith('run notion')) {
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done === 0) log(`NOTION tools offered: ${tools.filter((t) => /__(search|fetch)$/.test(t)).join(', ')}`);
    if (done > 0) log(`NOTION step ${done} result: ${JSON.stringify(last.slice(0, 300))}`);
    const steps = [
      () => call(tool('search'), { query: 'plan mode' }),
      () => call(tool('fetch'), { id: 'page-1' }),
    ];
    return done < steps.length ? steps[done]() : say('notion scenario finished');
  }
  if (latest.startsWith('run stale')) {
    const done = since.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) log(`STALE step ${done} result:\n${last.slice(0, 400)}\n`);
    const steps = [
      () => call(tool('write'), { path: 'stale.txt', content: 'one\n' }),
      () => call(tool('shell'), { command: 'sleep 3; echo changed > stale.txt' }),
      () => call(tool('write'), { path: 'stale.txt', content: 'two\n' }),
      () => call(tool('edit'), { path: 'stale.txt', before: 'changed', after: 'edited' }),
      () => call(tool('write'), { path: 'stale.txt', content: 'three\n' }),
    ];
    return done < steps.length ? steps[done]() : say('stale scenario finished');
  }
  if (first.includes('run web')) {
    return script('WEB', [
      () => call(tool('web_search'), { query: 'tokio select cancellation safety', limit: 6 }),
      () => call(tool('web_fetch'), { url: 'https://www.rust-lang.org/', max_chars: 1200 }),
    ]);
  }
  if (first.includes('run direct')) {
    return script('DIRECT', [
      () => call(tool('peer_send'), {
        to: 'core',
        text: 'Hello core. This is rabies-test, a session of rabies (the goose fork Eli is building), writing straight into your inbox socket with no embassy in between. Please reply with one line confirming you received it.',
      }),
    ]);
  }
  if (first.includes('run peers')) {
    // `run peers PID` or `run peers NAME`: list the peers, then message the rabies
    // session PID, or the session named NAME.
    const to = first.match(/run peers (\S+)/)?.[1] ?? '';
    return script('PEERS', [
      () => call(tool('peers'), {}),
      () => call(tool('peer_send'), {
        to: /^\d+$/.test(to) ? `rabies:${to}` : to,
        text: 'Hello from another rabies session. Reply with one line if this arrived.',
      }),
    ]);
  }

  // `run review`: the plan is reviewed by a subagent, then presented; `run unreviewed`
  // presents it without a review. The approval says which happened.
  if (first.includes('run review') || first.includes('run unreviewed')) {
    const plan = '1. Add a line to NOTES.md.\n2. Say it is done.';
    const steps = first.includes('run review')
      ? [
          () => call(tool('delegate'), { instructions: `Review this plan:\n${plan}` }),
          () => call(tool('present_plan'), { plan }),
        ]
      : [() => call(tool('present_plan'), { plan })];
    return script('REVIEW', steps);
  }
  if (first.includes('run plan')) {
    // Each step logs what rabies answered to the step before it.
    const steps = [
      () => call(tool('write'), { path: 'planned.txt', content: 'should not exist' }),
      () => call(tool('shell'), { command: 'touch shell-wrote.txt && echo touched' }),
      () => call(tool('shell'), { command: 'ls | head -3 && echo listed' }),
      () => call(tool('shell'), { command: `curl -s -o /dev/null -w 'dialed %{http_code}' http://127.0.0.1:${port}/v1/models` }),
      () => call(tool('present_plan'), { plan: '1. create planned.txt\n2. verify it' }),
    ];
    // The plan-mode lines of the turn's reminder, which flat() leaves out.
    const reminder = JSON.stringify(msgs.at(-1).content).match(/<turn-context>[\s\S]*?<\\?\/turn-context>/)?.[0] || '';
    if (reminder.includes('Plan mode is on')) {
      log(`PLAN reminder: online=${reminder.includes('may use\\nthe network') || reminder.includes('may use the network')} revising=${reminder.includes('declined your last plan')}`);
    }
    const done = msgs.filter(
      (m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use'),
    ).length;
    if (done > 0) log(`PLAN step ${done} result: ${JSON.stringify(last.slice(0, 220))}`);
    if (done >= steps.length) {
      const shape = msgs.slice(-3).map((m) => `${m.role}[${(Array.isArray(m.content) ? m.content : [{ type: 'text', text: m.content }]).map((b) => b.type === 'tool_result' ? `tool_result(${JSON.stringify(flat(b.content).slice(0, 90))})` : b.type === 'text' ? `text(${JSON.stringify(b.text.slice(0, 40))})` : b.type).join(', ')}]`);
      log(`PLAN after present_plan: ${shape.join(' ; ')}`);
    }
    if (done === 0) log(`PLAN tools offered: present_plan=${!!tool('present_plan')} write=${!!tool('write')} shell=${!!tool('shell')}`);
    if (done < steps.length) return steps[done]();
    return say('plan scenario finished');
  }

  if (first.includes('run sandbox')) {
    // A write outside the sandbox: refused, then asked for with `writable`. Each turn
    // starts over, so a second turn shows whether the user's "always" held.
    const dir = (first.match(/run sandbox (\S+)/) || [])[1];
    const turn = msgs.slice(msgs.findLastIndex((m) => m.role === 'user' && flat(m.content).includes('run sandbox')));
    const done = turn.filter((m) => m.role === 'assistant' && Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_use')).length;
    if (done > 0) log(`SANDBOX step ${done} result: ${JSON.stringify(last.slice(0, 400))}`);
    const steps = [
      () => call(tool('shell'), { command: `echo token > ${dir}/token` }),
      () => call(tool('shell'), { command: `echo token > ${dir}/token && echo wrote`, writable: [dir] }),
    ];
    if (done < steps.length) return steps[done]();
    return say('sandbox scenario finished');
  }
  if (first.includes('run nested')) {
    if (last.includes('completed:')) {
      log(`PARENT GOT: ${last.trim()}`);
      return say('done');
    }
    if (called('delegate')) return say('waiting');
    return call(tool('delegate'), { instructions: 'NEST: delegate a leaf task', max_turns: 4 });
  }
  const all = msgs.map((m) => flat(m.content)).join('\n');
  log(`PARENT other: ultra skill in context=${all.includes('# Ultra mode')} first=${JSON.stringify(first.slice(0, 80))} last=${JSON.stringify(last.slice(0, 400))}`);
  return say('ok');
}

http.createServer((req, res) => {
  let raw = '';
  req.on('data', (c) => (raw += c));
  req.on('end', async () => {
    // A model list (GET /v1/models, as /model asks): none, so rabies lists its known ones.
    if (req.method === 'GET') {
      res.writeHead(200, { 'content-type': 'application/json' });
      return res.end(JSON.stringify({ data: [], has_more: false }));
    }
    const body = JSON.parse(raw);
    const sub = flat(body.system).includes('specialized subagent');
    if (sub) {
      inflight++;
      if (inflight > maxInflight) {
        maxInflight = inflight;
        log(`max concurrent subagent requests: ${maxInflight}`);
      }
      await sleep(400);
    }
    if (flat(body.messages[0]?.content).includes('show ui')) await sleep(1500);
    // `slow reply`: the model takes five seconds before it writes, with no tool running.
    const asked = flat(body.messages.at(-1)?.content);
    if (asked.includes('slow reply')) await sleep(5000);
    // `run tasks slow`: the task scenario with three seconds before each reply, so the
    // pinned list shows during the turn.
    if (JSON.stringify(body.messages).includes('run tasks slow')) await sleep(3000);
    if (!flat(body.system).includes('title')) log(`REQUEST model=${body.model} review=${JSON.stringify(body).includes('have the plan reviewed')} last=${JSON.stringify(asked.slice(-60))}`);
    let content;
    try {
      content = decide(body);
    } catch (e) {
      log(`mock error: ${e.stack}`);
      content = say('mock error');
    }
    if (sub) inflight--;
    const stop = content.stop || (content[0].type === 'tool_use' ? 'tool_use' : 'end_turn');
    const msg = { id: `msg_${++n}`, type: 'message', role: 'assistant', model: body.model, content, stop_reason: stop, usage: { input_tokens: 1, output_tokens: 1 } };
    if (!body.stream) {
      res.writeHead(200, { 'content-type': 'application/json' });
      return res.end(JSON.stringify(msg));
    }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    const ev = (t, d) => res.write(`event: ${t}\ndata: ${JSON.stringify({ type: t, ...d })}\n\n`);
    ev('message_start', { message: { ...msg, content: [], stop_reason: null } });
    content.forEach((c, i) => {
      if (c.type === 'tool_use') {
        ev('content_block_start', { index: i, content_block: { ...c, input: {} } });
        ev('content_block_delta', { index: i, delta: { type: 'input_json_delta', partial_json: JSON.stringify(c.input) } });
      } else {
        ev('content_block_start', { index: i, content_block: { type: 'text', text: '' } });
        // In pieces of 24 characters, as providers stream, so rabies's buffer is exercised.
        for (let at = 0; at < c.text.length || at === 0; at += 24) {
          ev('content_block_delta', { index: i, delta: { type: 'text_delta', text: c.text.slice(at, at + 24) } });
        }
      }
      ev('content_block_stop', { index: i });
    });
    ev('message_delta', { delta: { stop_reason: stop }, usage: { output_tokens: 1 } });
    ev('message_stop', {});
    res.end();
  });
}).listen(port, '127.0.0.1', () => log(`mock listening on ${port}`));
