# Putting Wren on the VPS

She is one binary, one systemd service and one data folder. She opens no port.

## 1. Create the bot

1. In Telegram, message **@BotFather**, send `/newbot`, and keep the token it gives you.
2. Find your numeric user ID. If you do not know it, enter `0` as the user ID in step 3, message the bot, and read the ID from `journalctl -u wren` ("ignored a message from user ..."). Then put in the real ID and restart.

## 2. Install

Build on the VPS from a checkout of this repo. It needs Rust 1.98 or newer and a C compiler. She also uses `git` to keep versions of her memory, and section 7 uses `setfacl`. On Debian or Ubuntu:

```bash
sudo apt install build-essential git acl
```

Then:

```bash
cargo build --release
sudo install target/release/wren /usr/local/bin/wren
sudo useradd --system --home-dir /var/lib/wren --shell /usr/sbin/nologin wren
sudo install -d -m 700 -o wren -g wren /var/lib/wren
sudo install -m 644 docs/safe-commands.example.txt /var/lib/wren/safe-commands.txt
sudo install -m 644 docs/safe-folders.example.txt /var/lib/wren/safe-folders.txt
sudo install -m 644 docs/wren.service /etc/systemd/system/wren.service
```

`safe-commands.txt` lists the commands she may run, and `safe-folders.txt` the folders she may read. Without them she can do neither. Both stay owned by root, so she can read them but not write to them. Edit them to taste; changes apply to the next job.

You can also allow more from the chat. Ask her for something she may not do, such as "check the version of hermes", and she suggests the exact command or the folder, with buttons. She waits up to 6 hours for your answer and then goes on with your question by herself. What you approve is kept in her database, and your two lists stay as they are. You choose for how long: once, for this conversation, or always. You can also start it yourself, with `/allow run git --version` or `/allow read /srv/myapp`. When she is refused something, ask her how to allow it: she gives you that line to send back. `/allowed` shows it all, and `/disallow 12` takes number 12 back. She cannot judge whether a command is harmless, so approve only what you know changes nothing.

This does not open what the server keeps closed to her user. When a folder is out of her reach, such as one in the home folder of another user, she gives you the commands that open it. With [section 12](#12-open-folders-from-the-chat), your approval does that instead. The commands let her read that folder, with everything in it, also after an update:

```bash
sudo setfacl -m u:wren:x /home/ubuntu /home/ubuntu/.hermes
sudo setfacl -R -m u:wren:rX,d:u:wren:rX /home/ubuntu/.hermes/hermes-agent
```

Check first that no keys are in there. If a folder on the way holds a file with keys, make sure that it is private: `sudo chmod 600 /home/ubuntu/.hermes/.env`. A program that is installed for another user only may still not start for her, but she can often read its version from a file.

**Coming from a version without `safe-folders.txt`?** Add it, or she can read no files. In `safe-commands.txt`, a line no longer allows options after it: write out those you need, or end the line with ` *`. The example file explains when that is safe.

Two things need a word from you before she can see them:

- **Logs.** Most of `/var/log`, and the log lines in `systemctl status`, are closed to her. To let her read them, add her to the `adm` group. Logs can hold private data, and what she reads goes to your model provider.

  ```bash
  sudo usermod -aG adm wren
  ```

- **Git repositories.** Git refuses to look into another user's repository. Allow each one, and add a line such as `=git -C /srv/myapp status` to `safe-commands.txt`:

  ```bash
  sudo git config --system --add safe.directory /srv/myapp
  ```

If she is running already, restart her after adding the group.

## 3. Start and set up

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now wren
sudo -u wren WREN_DATA_DIR=/var/lib/wren wren ui
```

The service keeps retrying until she has a key and a model. Fill them in on the Settings screen, press Ctrl+S, then Tab to chat. While the window is open it may run her itself; the service takes over when you close it.

The settings are saved in `/var/lib/wren/wren.env`, private to her user. After changing them later, run `sudo systemctl restart wren`.

She stops at $5 a day and $30 a month for all jobs together. She warns you in the chat at 80% of either. Change both on the Settings screen. `/spending` in the chat, or `wren spending`, shows where the money went. The limits only work when the provider reports what each call cost, so set a limit there too: on OpenRouter, each key can have one.

## 4. Check

```bash
journalctl -u wren -f
```

Send the bot `/start`, then a question such as "how full is the disk?".

Every other command also runs as her user, so it finds the same data:

```bash
sudo -u wren WREN_DATA_DIR=/var/lib/wren wren job list
```

## 5. Time zone

Watches such as `daily 08:00` follow the server's clock, and many servers run on UTC. To use your own time (`timedatectl list-timezones` shows the names):

```bash
sudo timedatectl set-timezone Area/City
sudo systemctl restart wren
```

## 6. Her memory

What she remembers is in `/var/lib/wren/memory/user.md` and `environment.md`. You can edit both by hand; keep them under 200 lines. Every change is a git commit, so you can look back and undo one:

```bash
sudo -u wren git -C /var/lib/wren/memory log -p
sudo -u wren git -C /var/lib/wren/memory -c user.name=me -c user.email=me@localhost revert <commit>
```

Skills, the saved steps for tasks that come back, work the same way. Each is a file `/var/lib/wren/skills/<name>/SKILL.md`, and that folder has its own git history. The file needs a line that starts with `When:`, which tells her when to use it. Commands in a skill still have to be on the safe list.

## 7. Her reviews

Every Monday at 09:00 she looks over the server and may suggest up to three changes to files. You see each one as a diff and approve or reject it. Change the time with `WREN_REVIEW` on the Settings screen, or enter `off`. It costs up to the budget of an investigation.

As installed above, she cannot write anywhere outside `/var/lib/wren`, so an approved change fails with "read-only file system" or "permission denied", and nothing is changed. You can then make the change by hand, or let her write to that one file. For example, for `/srv/myapp/config.toml`:

```bash
sudo setfacl -m u:wren:rw /srv/myapp/config.toml
sudo systemctl edit wren
```

In the editor, add these lines, then restart her. The `-` lets her start even when the file is gone:

```ini
[Service]
ReadWritePaths=-/srv/myapp/config.toml
```

```bash
sudo systemctl restart wren
```

Give her single files, not whole folders. Never give her a file that root runs or that decides who may log in, such as anything in `/etc/sudoers.d`, `/etc/cron.d`, `/etc/logrotate.d` or `/etc/systemd`. Make those changes by hand. (logrotate also ignores a file that others may write to.)

Applied changes are logged with their diff in `/var/lib/wren/changes/log.md`. The file as it was before is next to it, as `<suggestion>.before`. To undo a change, copy its contents back:

```bash
sudo cp /var/lib/wren/changes/<suggestion>.before /srv/myapp/config.toml
```

`wren memory history` shows what you approved and rejected, and when.

If she crashes while writing an approved change, she finishes it when she starts again and tells you. If the file holds something unexpected by then, she leaves it alone and says where both versions are.

## 8. Triggers

A trigger is a task she does each time something happens. You ask for it in the chat, and approve what she suggests. `/triggers` shows them, and `/untrigger 1` removes the first.

A trigger watches the output of one command, which has to be on the safe list, like the commands its task needs. For a release note after each merge to `main`, give her a copy of the repository:

```bash
sudo -u wren mkdir -p /var/lib/wren/repos
sudo -u wren git clone --mirror https://github.com/me/myapp /var/lib/wren/repos/myapp.git
```

Add these lines to `safe-commands.txt`:

```
=git ls-remote https://github.com/me/myapp refs/heads/main
=git -C /var/lib/wren/repos/myapp.git fetch
=git -C /var/lib/wren/repos/myapp.git log main --first-parent -n 20 --stat
```

Or let her suggest them one by one, and approve each. Then ask her, with the commands, since she cannot see the list:

> When something is merged to main of myapp, write a release note. Check with `git ls-remote https://github.com/me/myapp refs/heads/main`. Then run `git -C /var/lib/wren/repos/myapp.git fetch` and `git -C /var/lib/wren/repos/myapp.git log main --first-parent -n 20 --stat`.

You get a draft up to a minute after a merge has reached GitHub, plus the time she needs to write it. She sees titles, descriptions and the names of changed files, not the code, and publishes nothing.

For a private repository, give her user a read-only deploy key and use the SSH address. Never put a password or token in the address: it would be in the safe list, in her database and in what your model provider gets.

## 9. Backups

She makes one every day in `/var/lib/wren/backups`, checks that it can be read, and keeps the latest seven. If one fails, she tells you. A backup holds her database, memory, skills, applied changes and your two lists. It does not hold `wren.env`, because your keys are in there, so keep those somewhere safe yourself.

The backups are on the same disk. To survive losing the server, copy them to another machine regularly. They hold your questions and her answers, so treat them as private. For example, run this on the other machine, as a user who may log in as root:

```bash
rsync -a root@your-server:/var/lib/wren/backups/ wren-backups/
```

To go back to one, stop her, close `wren ui` and any waiting `wren ask`, list the backups, and pick a name:

```bash
sudo systemctl stop wren
sudo -u wren WREN_DATA_DIR=/var/lib/wren wren restore
```

```bash
sudo -u wren WREN_DATA_DIR=/var/lib/wren wren restore <name>
sudo systemctl start wren
```

What was there before is kept in `backups/replaced-1`. Delete it when all is well.

On a new server, follow this guide up to step 2, copy a backup into `/var/lib/wren/backups`, make it hers with `sudo chown -R wren:wren /var/lib/wren/backups`, and restore it before you start her.

## 10. Know when she is down

systemd starts her again after a crash. But she cannot tell you when the whole server is down, so let something outside watch her. A free service such as healthchecks.io works, and so does your own.

1. Create a check there that expects a sign every 5 minutes, with 10 minutes of grace.
2. Put its address in `Heartbeat address` on the Settings screen, and restart her.
3. Try it: stop her for 20 minutes and see that the message arrives.

She opens that address every 5 minutes while her database and Telegram work. The service sees your server's IP address and the times, nothing else.

## 11. Update her

Send her `/update` in the chat, or run this on the server. It asks for your password when it needs it:

```bash
wren update
```

`/update` has to be set up once, in the checkout:

```bash
sudo install -m 644 docs/wren-update.path docs/wren-update.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now wren-update.path
```

It works only when her data is in `/var/lib/wren`, as in this guide. She gets no extra rights from this. She can only ask for an update, and a separate service installs the newest `main` of the repository your checkout came from. Whoever can push to that repository decides what runs on your server, so use one you trust. To turn it off, run `sudo systemctl disable --now wren-update.path`.

An update gets the newest version from GitHub and builds it, which takes a few minutes. Then it makes a backup, installs the new version and restarts her. If she does not stay up, the old version comes back by itself. It is kept as `/usr/local/bin/wren.previous`.

It needs the checkout from step 2 in the same place, on the branch `main` and without changes of your own. It does not touch your two lists, the settings or the service files. `journalctl -u wren-update` shows what an update from the chat did.

**Is `update` an unknown argument?** Then her version is older than this command. Update by hand once, in the checkout:

```bash
git pull
cargo build --release
sudo install target/release/wren /usr/local/bin/wren
sudo systemctl restart wren
```

## 12. Open folders from the chat

This is optional. Without it, she gives you commands to paste when the server keeps a folder closed to her. With it, your press on Approve opens the folder, and `/disallow` closes it again.

First name the folders in which she may ask. Then turn it on, in the checkout:

```bash
sudo install -d /etc/wren
sudo install -m 644 docs/open-folders.example.txt /etc/wren/open-folders.txt
sudo nano /etc/wren/open-folders.txt
sudo install -m 644 docs/wren-open.path docs/wren-open.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now wren-open.path
```

She knows this list, so you can ask "which version of myapp is this?" without giving her the path.

**Name as little as will do.** You approve each folder, but a separate service that runs as root carries that out, and it has to believe her that you did. So whoever takes over Wren could read what is in the folders you name, without you. Outside of them, nothing changes.

What the service does, whatever she asks for:

- It lets her user read, and never write. It runs nothing of hers as root.
- It opens nothing outside your list, no whole home folder, and nothing that a link leads to.
- Files and folders that look like secrets by name, such as `.env`, `.ssh` and `*.key`, are closed to her user, even if everyone may read them. It cannot know about keys in files with other names, or about files that come later. She refuses to read those by name herself.
- On the closed folders above, her user may pass through, but not list them. Secrets right in them are closed to her too. Other files there that everyone may read are then open to her user on the server, though Wren herself still reads only what you allowed.

It uses access lists (`setfacl`, from the package `acl`) and needs her data in `/var/lib/wren`. When an update of a program brings files that she cannot read, she asks again. `journalctl -u wren-open` shows what it did. To turn it off, run `sudo systemctl disable --now wren-open.path`. What is open then stays open, so use `/disallow` first.
