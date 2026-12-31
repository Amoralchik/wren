# AGENTS.md

Rules for any agent (or person) working on this repo. The plan is in [docs/PLAN.md](docs/PLAN.md).

## What Wren is

Wren is a tiny personal agent that lives on one VPS and works for one person. She does four kinds of job: **ask**, **investigate**, **watch** and **trigger**. She keeps memory and skills about the owner and the environment she runs in, and nothing else.

## Scope rules

These keep her tiny. Do not add anything that breaks them.

- No multi-user or team features. One owner only.
- One channel (Telegram) and one model provider. No plugin marketplace.
- No web dashboard.
- No rewriting her own code, and no general self-improvement beyond memory and skills about the owner and the environment.
- Nothing runs on the owner's own PC. The VPS does the work.
- No secrets, tokens or passwords in memory, skills or the repo.
- She never edits `data/safe-commands.txt` or `data/safe-folders.txt`. Only the owner does. What they approve in the chat is stored apart from the lists.

## How work is done

- **One phase per pull request.** Branches are named `phase-N-<name>`.
- **Never start the next phase without the owner's approval.** Finish the phase, show the "done when" check passing, and stop.
- **Keep it as small as possible.** If a dependency or a file is not needed for the current phase, do not add it.
- No agent framework. The agent loop is her own code.

## Decisions on record

- **Language: Rust** (2026-11-11). This overrides the TypeScript assumption in the original plan doc.
- **Model provider: an OpenAI-compatible API**, behind one small model interface (2026-11-11). Exact provider and model are still open.
- **Provider: OpenRouter** by default, set through `WREN_API_BASE`, `WREN_API_KEY` and `WREN_MODEL` (2026-11-11).
- **HTTP: blocking `ureq`**, no async runtime (2026-11-11).
- **Shell tool: no shell.** Commands are split on whitespace and started directly, and must match a prefix in `data/safe-commands.txt`. A line starting with `=` allows exactly that command.
- **Options have to be allowed too** (2026-12-23). After a listed command only names and paths may follow, unless its line ends with ` *`: `du --files0-from` prints any file, and `systemctl -H` connects to another server.
- **She reads files only in the folders of `data/safe-folders.txt`** (2026-12-23). Without that file she reads none. The check is on the real path, after symlinks.
- **She may ask for one more command or folder** (2026-12-26), in `src/access.rs`. The owner's approval in the chat, `wren ui` or the CLI is the permission; the two lists stay untouched, and `/disallow` takes it back. Only a question or an investigation can ask, never a trigger's own job, a watch or a review. A command is allowed exactly as shown, without anything after it: wider lines are for the owner to write in the list. Refused are her own program, her data folder, secret files, the whole server, and what the server itself would not let her start or open, since allowing that would not help.
- **Quick answers are brief** (2026-12-27). A question gets what was asked and nothing about how it was found, unless the owner would decide wrongly without it. Reports stay as long as they need to be. That a permission ended by itself is not told either, only when closing the folder failed.
- **Asked for a change, she gives the command** (2026-12-29). She stays read-only, so for a backup or a restart she looks for what the server already has for it and hands the owner the command, instead of using up her steps. She is told when 3 steps are left, and asks for a folder only when something ties it to the request.
- **A job that needs a permission waits for the answer** (2026-12-27). `propose_access` returns the owner's word, and the job goes on at the same step, so nobody has to ask twice. Meanwhile it is `asking` and set aside: its lane is free, and it survives a restart. After 6 hours without a word it answers with what it has. Only jobs of a chat wait, not `wren ask`. "Once" then means this job.
- **The owner can give a permission without the model** (2026-12-26). A refused tool call comes with the exact `/allow` line, she hands it on, and the owner sends it back. Our own code reads it and asks for how long: once (the first job that needs it), this conversation, or always. What ends is closed on the server too. Watches, triggers and reviews get only what is allowed always.
- **The owner's approval can open a folder on the server** (2026-12-26), in `src/opening.rs`, off until the owner sets it up. Like for `/update`, she only leaves an empty file, and a systemd service outside of her does the rest as root. It gives read access only, and only inside the folders of `/etc/wren/open-folders.txt`, which only root can write. It trusts nothing of hers: it checks each path itself, follows no links, and closes files that look like secrets to her user. It cannot check that the owner approved, so whoever takes her over could read what is in those folders. The owner accepted that.
- **Secrets are blanked out of every tool result** (2026-12-23), in `src/agent/redact.rs`: named values, passwords in URLs, private keys and keys of well-known services. It is a safety net, not a guarantee.
- **The owner can watch her work** (2026-12-26). `src/jobs/steps.rs` reads the steps from the job's log. The model says in the `doing` argument of a tool call what it is for; without it a plain phrase does. In Telegram that is one silent message per job, changed as she goes and deleted once the answer is there. Nothing shown is made up: a step is shown only when she takes it, and the phrases in `wren ui` claim nothing.
- **The owner sees time and cost, not jobs and turns** (2026-12-26). Job numbers stay in the CLI, which needs them. The `results` table knows which Telegram message holds which result, so replies work without a number in the text.
- **Simple Markdown only** (2026-12-26), in `src/markup.rs`, for Telegram and `wren ui`. Links stay as written, so the owner sees where they lead. What Telegram refuses with formatting goes without it.
- **`wren ask` goes through the queue** (2026-11-11). It adds a job row and waits; only the daemon runs jobs.
- **A job cut off by a restart goes on from its last step** (2026-12-23), saved in `data/jobs/<id>/progress.json`. It is given up on only after 3 starts without getting any further. A failed job keeps its progress for `wren job retry`.
- **One lane per kind of job** (2026-12-23): a question, an investigation and a watch check can run at the same time, so an hour of digging does not block a question.
- **Watches compare with what the owner was last told** (2026-12-23), not with the check before, so slow drift is noticed. The first check runs at once and reports how things are. Three failed checks in a row are reported once.
- **An unchanged check does not ask the model** (2026-12-25). Her tool calls from the last check run again, under the current safe lists. When all return the same, the check is done. The first check of each day always asks the model, because a backup that stopped looks the same every day.
- **A trigger is a safe command and a task** (2026-12-26), in `src/triggers.rs`. The command runs once a minute without the model. When it returns something new, one job starts with the output before and now. No webhooks: the VPS opens no port, and a delay of a minute is fine. What happens while she is down or out of money is found afterwards.
- **The owner approves every trigger** (2026-12-26). Only a question or an investigation can suggest one, never a trigger's own job, a watch or a review: what those read comes from outside. Before that the command runs twice, so one that always changes is refused.
- **A trigger runs one job at a time and at most 10 a day** (2026-12-26), read-only like all her jobs, with the budget of an investigation. A failing check is told after 30 minutes, and never counts as something new. `NOTHING` as the answer keeps a job silent. She does not look back on these jobs.
- **An open problem is reminded of once a day** (2026-12-25), the one exception to silence until something changes. The model marks each new state as OK or a problem. A reminder comes only with a check that worked, and going back to OK is reported as recovered.
- **She suggests, the owner approves** (2026-12-23). After each finished question or investigation, one extra model call may suggest changes to `data/memory/user.md` or `environment.md`. Nothing is written until the owner approves it in Telegram, `wren ui` or the CLI. Lines that look like secrets are refused.
- **The owner gets all of a result or a suggestion** (2026-12-25). What does not fit in a message, or is refused as one, goes as a file. Only what Telegram accepted counts as sent; the rest is tried again.
- **`data/memory` is its own git repo** (2026-12-23), using the `git` program. Without git, facts are still saved, but not versioned. The journal is not committed.
- **Skills use the same approval as memory** (2026-12-23), in `src/suggestions.rs`. `data/skills` is its own git repo. A suggested skill is dropped if the owner changed the file since. Skills are at most 3000 characters, so the owner always sees all of what they approve.
- **The model matches skills, not our code** (2026-12-23). Every job sees each skill's name and its `When:` line, and loads one with `use_skill`.
- **Reviews are their own kind of job** (2026-12-23), with the budget of an investigation. One runs every Monday at 09:00 (`WREN_REVIEW`, a schedule or `off`), or on `/review` and `wren review`. A week without any job is skipped.
- **She changes the server only through approved edits to one text file** (2026-12-23), in `src/changes.rs`. She suggests whole lines to replace, the owner sees all of them, and only then are they written. Commands are never part of a suggestion: they go in the report for the owner to run. Her data folder, program and service file are off limits, so she cannot lift her own limits. The old file and the diff are kept in `data/changes`.
- **Schedules are in the server's local time** (2026-12-23), parsed by our own code in `src/watches/schedule.rs`. Runs missed while she was down count as one.
- **An empty model reply is an error, not an answer** (2026-12-25). It is asked for again at most twice, since each one costs money. An answer that was cut off is delivered, marked as stopped early.
- **A used-up budget ends in an answer** (2026-12-23): one last model call, without tools, sums up what was found.
- **Daily and monthly spending limits** (2026-12-23), in `src/spending.rs`: $5 and $30 by default, in the server's local time. Every answered model call is counted as it happens, looking back included. When a limit is reached, a running job sums up, new questions and tasks fail with the reason, and watches, scheduled reviews and looking back wait. The owner is told once, and warned once at 80% of each limit (2026-12-25). The limits are read before every call, so raising one in `data/wren.env` helps at once.
- **A change cut off by a crash is finished at the next start** (2026-12-23). `data/changes/<id>.applying` holds the new text while a file is written. When the file holds something else by then, she leaves it alone and tells the owner.
- **One backup a day, seven kept, on the same disk** (2026-12-23), in `src/backup.rs`. No settings in it, since those hold the keys. Copying backups elsewhere is up to the owner. A restore sets everything aside first, job folders too, or new jobs would go on with the work of old ones with the same number.
- **Updates are for the owner only** (2026-12-25), in `src/update.rs`: `wren update` on the server, or `/update` in the chat. It builds the newest `main` in the checkout she was built from, makes a backup, installs and restarts, and goes back to the old version when the new one does not stay up. It needs root, which her own user does not have. For `/update` she only leaves an empty file; a systemd service that the owner sets up once, outside of her, does the rest and takes nothing else from her. No tool of the model can ask for an update.
- **Heartbeat to an outside monitor, off by default** (2026-12-23), in `src/heartbeat.rs`. She opens one address of the owner's choice every 5 minutes, only while the database and the chat work. The request says nothing about her.
- **Telegram: long polling, no webhook** (2026-12-23), so the VPS opens no port. Results still to be sent are tracked in the job table and survive restarts.
- **Settings are `WREN_*` environment variables or lines in `data/wren.env`** (2026-12-23). The environment wins. The file is private to her user and written by `wren ui`. Commands do not inherit her secrets, and tool results have their values blanked out.
- **Terminal UI: `wren ui`, with `ratatui`** (2026-12-23), asked for by the owner. It is for settings and chats only, uses the job queue like everything else, and starts a daemon only when none is running. Still no web dashboard.
- **Telegram is one conversation at a time** (2026-12-26). It ends with `/new` or after 6 hours without a word; replying to an older answer goes back to its conversation. `wren ui` has as many chats as the owner wants, and shows the ones from Telegram too. A job sees the last 10 questions of its own chat with their answers, and what is unfinished or failed. `wren ask` stands alone.
- **A message that the owner replies to is quoted to the model** (2026-12-26), marked as a quote. It is information, like what tools return, and never an order.
- **One daemon per data folder** (2026-12-23), enforced with `data/daemon.lock`. Two more lock files (2026-12-25): everything that has the database open shares `data/wren.lock`, and a restore needs it alone. Whatever changes or copies memory, skills and changed files holds `data/files.lock`, so the database is never locked while git runs or files are copied.
- **A busy database is waited for** (2026-12-25). It ends neither a job nor the daemon.
- **Open source** (2026-12-23), MIT license, at `github.com/Amoralchik/wren`. The public history starts with one commit; the branches from before that stay on the owner's PC and are never pushed. Nothing is pushed until the owner says so.

## Checks

Run all three before calling a phase done:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```
