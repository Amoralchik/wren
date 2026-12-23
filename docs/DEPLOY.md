# Putting Wren on the VPS

She is one binary, one systemd service and one data folder. She opens no port.

## 1. Create the bot

1. In Telegram, message **@BotFather**, send `/newbot`, and keep the token it gives you.
2. Find your numeric user ID. If you do not know it, enter `0` as the user ID in step 3, message the bot, and read the ID from `journalctl -u wren` ("ignored a message from user ..."). Then put in the real ID and restart.

## 2. Install

Build on the VPS from a checkout of this repo. It needs Rust 1.98 or newer and a C compiler. She also uses `git` to keep versions of her memory.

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

**Coming from a version without `safe-folders.txt`?** Add it, or she can read no files. In `safe-commands.txt`, a line no longer allows options after it: write out those you need, or end the line with ` *`. The example file explains when that is safe.

## 3. Start and set up

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now wren
sudo -u wren WREN_DATA_DIR=/var/lib/wren wren ui
```

The service keeps retrying until she has a key and a model. Fill them in on the Settings screen, press Ctrl+S, then Tab to chat. While the window is open it may run her itself; the service takes over when you close it.

The settings are saved in `/var/lib/wren/wren.env`, private to her user. After changing them later, run `sudo systemctl restart wren`.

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

As installed above, she cannot write anywhere outside `/var/lib/wren`, so an approved change fails with "read-only file system" or "permission denied", and nothing is changed. You can then make the change by hand, or let her write to that one file. For example, for `/etc/logrotate.d/myapp`:

```bash
sudo setfacl -m u:wren:rw /etc/logrotate.d/myapp
sudo systemctl edit wren
```

In the editor, add these lines, then restart her:

```ini
[Service]
ReadWritePaths=/etc/logrotate.d/myapp
```

```bash
sudo systemctl restart wren
```

Give her single files, not whole folders. Never give her a file that root runs or that decides who may log in, such as anything in `/etc/sudoers.d`, `/etc/cron.d` or `/etc/systemd`.

Applied changes are logged with their diff in `/var/lib/wren/changes/log.md`. The file as it was before is next to it, as `<suggestion>.before`. To undo a change, copy its contents back:

```bash
sudo cat /var/lib/wren/changes/<suggestion>.before | sudo tee /etc/logrotate.d/myapp
```
