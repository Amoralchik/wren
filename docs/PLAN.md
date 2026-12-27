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

She does four kinds of job:

- **Ask**: a quick question about the server or a project, answered in a minute or two.
- **Investigate**: a long task (minutes to hours) that ends in a written report.
- **Watch**: a scheduled check that stays silent until something changes, except for one reminder a day of an open problem.
- **Trigger**: a task she does each time something happens, such as a release note after a merge.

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

The safe list is a plain file, `data/safe-commands.txt`, that only you edit. She can ask for one more command or folder, and your approval in the chat allows it (phase 16), but she never changes the file herself. Start it with read-only commands such as service status, logs, disk usage and `git status`, and grow it as trust grows.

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
    cli.rs          # wren ask | job | watch | trigger | memory | skill | review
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
    markup.rs       # the simple formatting of her answers
    triggers.rs     # tasks she does when something happens
    access.rs       # commands and folders the owner allowed in the chat
    opening.rs      # opens approved folders on the server, as root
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

Nineteen small phases, one pull request each, and Wren is usable from phase 1. Do not start a phase until the previous check passes.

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
| 14 | Triggers (added on 2026-12-26) | A cheap check without the model that starts a job when its result changes, suggested by her and approved by you. Details below | A merge to `main` of a test repository brings one release note, and 50 checks without a merge make no model call |
| 15 | Live look (added on 2026-12-26) | Her steps in plain words while she works, in Telegram and `wren ui`, answers with simple formatting, time and cost instead of job numbers, a button to try again | A long task shows its steps in one message, and only the answer stays |
| 16 | Access from the chat (added on 2026-12-26) | She asks for one exact command or one folder that she needs and may not use, with buttons, `/allowed` and `/disallow` | A refused command runs after one press on Approve, and is refused again after `/disallow` |
| 17 | Open folders from the chat (added on 2026-12-26) | A root service, set up once by the owner, that opens approved folders for her user to read, inside folders the owner named | A folder in a closed home folder is read after one press on Approve and closed again by `/disallow`, while an `.env` in it and everything outside the named folders stay closed |
| 18 | Permissions for a while (added on 2026-12-26) | `/allow`, the line for it with every refusal, and the choice between once, this conversation and always | Refused, asked how, line sent back, allowed once: she answers one time and is refused again. The same for a conversation until `/new`, and for always until `/disallow` |
| 19 | Wait for the owner's answer (added on 2026-12-27) | A job that needs a permission is set aside until the owner presses a button, then goes on at the same step | Asked, allowed, and the answer comes without asking again. A no ends in an answer without it. Other questions are answered meanwhile, and a restart loses nothing |

Phases 0 to 3 are the core. If you stop there you already have a working remote agent. Phases 6 to 8 are what make her yours.

## Phase 14 in detail: triggers

> Approved by the owner on 2026-12-26.

You tell her "when something is merged to main, write a release note". She suggests a trigger, you approve it in the chat, and from then on she does the task each time it happens.

A **watch** answers "has this changed?" and tells you. A **trigger** does a task because something changed. The model is asked only when there is something to do.

### How it works

A trigger has two parts: a **check**, which is one command from the safe list, and a **task** in plain words.

1. You ask for it in a normal question. She calls a new tool, `propose_trigger`, with the check, the task and a reason.
2. Her code runs the check twice, a few seconds apart. It refuses one that is not on the safe list, that fails, or that returns something else each time, such as `uptime`. When a line is missing on the safe list, she tells you which one to add.
3. You get the whole trigger with buttons: the check, what it returns now, the task and the reason. Nothing runs before you approve it.
4. The first check after your approval is the starting point. Nothing from before it counts.
5. Once a minute the code runs the check, without the model. Same output: nothing happens.
6. Other output: one job starts, with the task, the old output and the new output.
7. You get the result like any other. When there was nothing to do, such as a direct push instead of a merge, she answers `NOTHING` and stays silent.

### The first use: release notes

No new tool is needed. You set this up once on the server:

- A mirror of the repository, made with `git clone --mirror`, in `/var/lib/wren/repos/myapp.git`. Her service can write only below `/var/lib/wren`.
- Three exact lines on the safe list:

```
=git ls-remote https://github.com/me/myapp refs/heads/main
=git -C /var/lib/wren/repos/myapp.git fetch
=git -C /var/lib/wren/repos/myapp.git log main --first-parent -n 20 --stat
```

The first line is the check. The job runs the other two, takes the commits after the old one, and writes the note. Tried on 2026-12-26 with Wren's own repository: the check took about half a second, and the log shows each merge with its title and changed files.

- The log gives titles, descriptions and file names, not the code itself. That is enough for a release note when pull requests have good titles.
- More than 20 commits between two checks do not fit. She has to say so in the note.
- A private repository needs a read-only deploy key for her user. It never goes in the address, because that ends up in the safe list and in logs.
- She sends you the draft. She does not publish it on GitHub.

### Rules

- **You approve every trigger**, as it starts jobs that nobody watches. A trigger cannot be changed, only removed and suggested again.
- **Only a question or investigation from you can suggest one.** Jobs started by a trigger, watch checks and reviews do not have the tool, so text in a commit message cannot create more triggers.
- **A job from a trigger can do no more than a question can.** Same safe lists, read-only. The output of the check is marked as data from outside, not as orders.
- **One job at a time per trigger.** What changes meanwhile goes into the next one, from the last output that was handled to the newest.
- **At most 10 jobs a day per trigger.** Then it waits for the next day, and you are told once.
- **Spending limits count.** When one is reached, triggers wait. The change is still found afterwards.
- **Nothing is lost or done twice.** The new output is stored in the same database step that queues the job, so a crash falls before or after both. Changes while she was down are found by the first check after it.
- **A failed check is not a change**, and neither is output over 16,000 characters, which is too long to compare. After 30 minutes of failures you are told once, and once more when it works again.
- **A failed job is reported**, and `wren job retry` goes on with it.
- **She does not look back on these jobs** for things to remember. They say nothing about the owner, and their text comes from outside.

### Why not webhooks

Hermes Agent, which we looked at for this, lets GitHub call it. That is faster and catches each event, but it needs an open port, a public address, a secret per source, and a hook that you set up on GitHub. Wren opens no port, and that stays. The price is a delay of up to a minute, and that something which changes and changes back between two checks is missed.

### What gets built

| Where | What |
| --- | --- |
| `src/triggers.rs` (new) | The table's rows, the check once a minute, when a job starts, the texts for you |
| `src/jobs/queue.rs` | A `triggers` table, `trigger_id` on jobs, and a new kind of job with its own lane |
| `src/agent/` | `propose_trigger`, a way to tell a failed command from its output, the prompt of a trigger's job |
| `src/suggestions.rs` | A trigger as one more thing that waits for your word |
| `src/daemon.rs` | One thread for the checks, on its own because a command can take 30 seconds, and one for the jobs |
| `src/channel/telegram.rs`, `src/cli.rs` | `/triggers` and `/untrigger <id>`, `wren trigger list` and `wren trigger remove <id>` |
| `AGENTS.md`, `README.md`, `docs/DEPLOY.md` | A fourth kind of job in the scope, the decisions above, and the setup for release notes |

No new dependency. The jobs have the budget of an investigation. Triggers are in the database, so the daily backup has them; the mirror is not in it and can be cloned again.

### How it is checked

Tests, with a made-up model and commands:

- 50 checks with the same output ask the model nothing. One change starts exactly one job, which gets the old and the new output.
- Three changes during a running job lead to one more job.
- A crash before or after the job is queued neither loses the change nor repeats it.
- A failed check starts nothing and does not move the starting point.
- The 11th job of a day waits, and so does every job while a spending limit is reached.
- A check that is not on the safe list, or was taken off it later, does not run.
- A trigger's own job cannot suggest a trigger, and nothing runs before the approval.

Then for real, in the container of phase 10 with a test repository: approve the trigger, merge one pull request, get one release note. Push directly to `main`, get nothing. Merge while she is stopped, start her, get the note.

### Not in this phase

- Webhooks, or any other open port.
- Publishing on GitHub.
- Triggers on files, on a web address or on other triggers. A command on the safe list covers the first use.

## Open decisions

- [ ] Which model and how to pay for it. Provider type is settled (an OpenAI-compatible API); the exact provider and model are still open. The monthly cost cap is a setting since phase 11, $30 by default.
- [x] Channel: settled, Telegram bot chat.
- [ ] Which VPS she lives on, and whether she shares it with other services or gets her own.
- [ ] What she may do without asking: settled, a safe command list. The first version of the list still needs writing.
- [ ] Whether the name is free where you need it. npm, GitHub, crates.io and domains have not been checked for `wren`.
- [x] Phase 14: triggers are the fourth kind of job, settled on 2026-12-26.
