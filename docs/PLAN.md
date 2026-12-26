# Wren — build plan

Saved from the Claude Docs plan on 2026-11-11.

> **Changes from the doc, decided on 2026-11-11 before phase 0:**
>
> - **Language: Rust**, not TypeScript on Node. The language row, the repo layout and phase 0 below are adapted to match.
> - **Model provider: an OpenAI-compatible API**, behind one small model interface.
> - **Terminal UI added** on 2026-12-23, between phases 3 and 4: `wren ui` for settings and chats.
> - **Conversations in Telegram** added on 2026-12-26: she sees earlier messages, and the one you reply to.
> - **Git:** local only until 2026-12-23, when Wren became open source.

## What Wren is

Wren is a tiny personal agent that lives on one VPS and works for one person. You message her, she works in the background, and she reports back when she is done.

She does three kinds of job:

- **Ask**: a quick question about the server or a project, answered in a minute or two.
- **Investigate**: a long task (minutes to hours) that ends in a written report.
- **Watch**: a scheduled check that stays silent until something changes, except for one reminder a day of an open problem.

Over time she keeps memory and skills about you and the environment she runs in. They exist to serve your daily tasks and to improve the server and the deploy process, nothing else.

What she is not (this is what keeps her tiny):

- No multi-user or team features. One owner only.
- One channel and one model provider. No plugin marketplace.
- No web dashboard.
- No rewriting her own code, and no general self-improvement beyond memory and skills about you and the environment.
- Nothing runs on your own PC. The VPS does the work.

## Assumptions to confirm

These are my guesses, picked to keep the build small. Change any of them before the first Claude Code session.

| Decision | Assumed | Why |
| --- | --- | --- |
| Language | Rust (changed from TypeScript on Node) | Owner's choice on 2026-11-11 |
| Agent loop | Her own small loop over a model API | A few hundred lines she fully owns, with no framework and no tie to one model |
| Channel | Telegram bot chat, owner-only, plus a CLI over SSH | Already on your phone; one allowed user ID |
| Storage | SQLite for jobs, plain markdown files for memory and skills | You can read and fix everything by hand |
| Process | One systemd service (or one Docker container) | Restarts on crash, nothing else to operate |
| Changes to the server | Commands on a safe list run freely. For anything else she proposes, you approve, then she applies | Routine work is never blocked, and risky changes still wait for you |

The safe list is a plain file, `data/safe-commands.txt`, that only you edit. She can ask for a command to be added, but she never changes the file herself. Start it with read-only commands such as service status, logs, disk usage and `git status`, and grow it as trust grows.

## Architecture

Wren is one long-running process with seven small modules. Every job takes the same path through them.

| Module | Job |
| --- | --- |
| Channel | Receives your message, checks it is you, sends results back |
| Queue | A SQLite table of jobs with status, budget and timestamps |
| Worker | Runs one question, one investigation and one watch check at a time, and survives restarts |
| Agent | Her own loop: build the prompt, call the model, run the tool calls, repeat until done or over budget |
| Memory | Markdown files about you and the environment |
| Skills | Saved procedures for tasks that repeat |
| Scheduler | Turns watches into jobs on a cron schedule |

How a job flows:

1. You send a message in Telegram or `wren ask`.
2. The channel confirms the sender is the owner and creates a job row.
3. The worker picks it up and builds the prompt: your request, memory, and any matching skills.
4. The agent runs inside a tool allowlist and a budget (time, turns, cost). It writes notes to the job folder as it goes.
5. The result is saved as a markdown report and sent back to you.
6. A short reflection step proposes memory or skill updates for your approval.

Repo layout (adapted to Rust):

```
wren/
  src/
    main.rs         # entry point
    cli.rs          # wren ask | job | watch | memory | skill | review
    daemon.rs       # starts channel, worker, scheduler
    channel/        # telegram
    settings.rs     # environment and data/wren.env
    ui/             # wren ui: settings and chats in the terminal
    jobs/           # queue, worker
    agent/          # agent loop, model, prompt, tools
    memory/         # load, propose
    skills/         # index, propose
    watches/        # scheduler
    suggestions.rs  # what waits for the owner's word
    backup.rs       # daily backups, and going back to one
    update.rs       # wren update and /update, for the owner
    heartbeat.rs    # sign of life for an outside monitor
    notices.rs      # what the owner should hear once
    spending.rs     # what model calls cost, and the limits
    changes.rs      # approved edits to files on the server
    review.rs       # weekly environment review
  tests/
  data/             # gitignored in the code repo
    wren.db
    memory/         # user.md, environment.md, journal/
    skills/         # <name>/SKILL.md
    safe-commands.txt, safe-folders.txt  # only the owner edits these
    jobs/           # <id>/notes.md, report.md, log, progress.json
    backups/        # one a day, seven kept
    changes/        # log.md, and each file as it was before a change
  AGENTS.md
  docs/PLAN.md
```

## Memory and skills

Memory and skills are plain markdown files that Wren reads before each job and proposes changes to after it.

| File | Holds | Loaded |
| --- | --- | --- |
| `memory/user.md` | How you work, what you prefer, what you ask for often | Every job |
| `memory/environment.md` | The server: services, paths, deploy steps, known quirks | Every job |
| `memory/journal/YYYY-MM.md` | One line per finished job: what was asked, what was found | Searched, not loaded |
| `skills/<name>/SKILL.md` | Steps, commands and gotchas for one repeatable task | Only when the job matches |

Rules:

- **She proposes, you approve.** An update arrives as a short diff in the Telegram chat. You answer approve or reject.
- **Everything is versioned.** The `data/memory` and `data/skills` folders are their own git repo on the VPS, so every change is a commit you can revert.
- **Small on purpose.** `user.md` and `environment.md` are capped at about 200 lines each. When one is full she must merge or drop lines, not append.
- **Skills are earned.** She proposes a skill only after finishing a task that is likely to repeat.
- **Scope is fixed.** Memory covers you and this environment only. No secrets, tokens or passwords ever go into it.

## Build phases

Fourteen small phases, one pull request each, and Wren is usable from phase 1. Do not start a phase until the previous check passes.

| # | Phase | What gets built | Done when |
| --- | --- | --- | --- |
| 0 | Skeleton | Repo, Rust setup, lint, tests, `AGENTS.md`, empty CLI | `wren --version` runs on the VPS |
| 1 | Ask | `wren ask "..."` runs one job through her own loop (model call, tool calls, repeat) with read-only shell and file tools | She correctly answers a question about the server, such as disk usage |
| 2 | Queue and daemon | SQLite jobs table, worker, per-job log, `wren job list` and `wren job show` | A job started before a daemon restart still finishes after it |
| 3 | Channel | Telegram bot, owner ID check, status replies, long results sent as a file | You send a job from your phone and get the report back |
| 4 | Investigate | Budgets (time, turns, cost), notes checkpointed to disk, resume, final `report.md` | A 30-minute investigation survives a restart and delivers a report |
| 5 | Watch | Cron schedule, stored last state per watch, notify only on change | A watch runs five times and messages you only on the one change |
| 6 | Memory | `user.md`, `environment.md`, journal, reflection step, approve or reject in Telegram, `wren memory show` | A fact approved in one job is used correctly in the next |
| 7 | Skills | Skill proposals after a job, skill index, matching at job start | The second run of a repeated task uses the saved skill |
| 8 | Environment review | A weekly job that reads the journal and proposes server or deploy improvements | One proposal is approved, applied, and logged with its diff |
| 9 | Hardening (added on 2026-12-23) | Options on the safe list, a list of readable folders, secrets blanked out of tool results, a warning about orders in what she reads | A command or a file read that would show a fake password does not |
| 10 | Deploy rehearsal (added on 2026-12-23) | The deploy guide followed in a Debian container with systemd, and its mistakes fixed | Every step of the guide works as written, and she survives a crash and a restart there |
| 11 | Spending limits (added on 2026-12-23) | Every model call counted, a daily and a monthly limit, `wren spending` and `/spending` | With the day used up no model call is made, and raising the limit lets her go on |
| 12 | Reliability (added on 2026-12-23) | Daily backups and `wren restore`, a heartbeat for an outside monitor, approved changes finished after a crash, `wren memory history` | She knows a fact again after her database is damaged and restored, a half-written file is completed at the next start, and the heartbeat stops while the chat is down |
| 13 | Quieter watches (added on 2026-12-25) | No model call when a check finds everything as it was, a daily reminder of an open problem, a message when it recovers, a warning at 80% of a spending limit | An unchanged check makes no model call, the first check of a day still does, and a problem brings one reminder a day and one message when it is over |

Phases 0 to 3 are the core. If you stop there you already have a working remote agent. Phases 6 to 8 are what make her yours.

## Open decisions

- [ ] Which model and how to pay for it. Provider type is settled (an OpenAI-compatible API); the exact provider and model are still open. The monthly cost cap is a setting since phase 11, $30 by default.
- [x] Channel: settled, Telegram bot chat.
- [ ] Which VPS she lives on, and whether she shares it with other services or gets her own.
- [ ] What she may do without asking: settled, a safe command list. The first version of the list still needs writing.
- [ ] Whether the name is free where you need it. npm, GitHub, crates.io and domains have not been checked for `wren`.
