<h1><img src="docs/brand/logo.svg" alt="Wren" width="320"></h1>

A tiny personal agent that lives on one server and works for one person. You message her on Telegram or in the terminal, she works in the background, and she reports back.

![An investigation in the terminal: why last night's backup failed, with the evidence and a suggestion](docs/screenshots/chat.png)

- **Ask**: a quick question about the server or a project.
- **Investigate**: a long task that ends in a written report, and survives restarts.
- **Watch**: a check on a schedule that stays silent until something changes.
- **Review**: once a week she looks for things to improve, and suggests them.

She remembers facts about you and the server, and saves the steps of tasks that come back. Nothing is remembered or changed until you approve it.

She backs herself up every day, and a monitor of your choice can tell you when she goes silent.

One Rust binary, one SQLite file, no agent framework, no open ports. She works with any OpenAI-compatible API that supports tool calls, OpenRouter by default.

> **Status: early.** Developed and used on Windows so far. The systemd setup has been rehearsed in a Debian 12 container, but not on a real server yet.

## A look around

**You can watch her work.** In Telegram and in the terminal you see each step in plain words while she takes it. In Telegram only the answer stays, with how long it took and what it cost.

![The chat while she works: five steps in plain words, each with its command, and the time and cost so far](docs/screenshots/working.png)

**She suggests, you approve.** After a job she may want to remember a fact or save the steps. You see every line first.

![The memory screen: a changed fact shown as a diff, and a new skill waiting for approval](docs/screenshots/memory.png)

**Watches stay silent until something changes.** Say when to look and what to look for. A problem that stays open is repeated once a day, and she tells you when it is over. A check that finds everything as it was costs nothing, except for the first one each day.

![The watches screen: three checks with their schedules and latest results](docs/screenshots/watches.png)

The screenshots show the real `wren ui`, with an invented server and scripted answers. The colors come from your terminal's theme; these use [Wren's own](docs/BRAND.md#terminal-theme).

**Triggers do a task when something happens.** Ask her in the chat: "when something is merged to main, write a release note". You approve it once, and get a draft after each merge. Looking whether something happened costs nothing. [How to set that up](docs/DEPLOY.md#8-triggers).

## Try it

You need Rust 1.98 or newer, a C compiler, `git`, and a key for a model API.

```bash
cargo run --release -- ui
```

Fill in the API key and the model, press Ctrl+S, then Tab to chat. Telegram is optional.

She can run no commands and read no files until you allow some. Copy the example lists and edit them:

```bash
cp docs/safe-commands.example.txt data/safe-commands.txt
cp docs/safe-folders.example.txt data/safe-folders.txt
```

`wren --help` lists all commands and settings. To run her on a server, see [docs/DEPLOY.md](docs/DEPLOY.md).

## What she may do

- **Commands** run only when they match your safe list, and never through a shell. Options such as `-n` have to be on the list too. She never edits it, but when she needs one more command or folder she asks you in the chat. Her work on your question waits for your answer and then goes on by itself. You approve exactly what you see, once, for the conversation or always, and `/disallow` takes it back. If you [set it up](docs/DEPLOY.md#12-open-folders-from-the-chat), your approval also opens folders that the server keeps closed to her, inside those you name.
- **Files**: she can read text files in the folders you list, except those that look like secrets by name. Run her as a user of her own, as the deploy guide does.
- **Changes** to a file are shown to you line by line and written only after you approve. The old file and the diff are kept.
- **Telegram**: only your user ID is answered.

What she reads, including file contents and command output, is sent to the model provider you choose. Passwords and keys she recognises are blanked out first, but that catches common cases, not all of them. Model calls cost money; every job has a limit, and so do all jobs together: $5 a day and $30 a month unless you change it. She warns you at 80%. Watches, triggers and weekly reviews run without you asking. The limits need a provider that reports what a call cost, as OpenRouter does; set one at the provider as well.

## Contributing

Wren is meant to stay tiny: one owner, one channel, no plugins, no web dashboard. Please read [AGENTS.md](AGENTS.md) before you suggest a feature. These have to pass:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

[MIT](LICENSE)
