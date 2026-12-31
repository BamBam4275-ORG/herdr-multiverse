# Multiverse on Windows through WSL

On Windows itself Multiverse cannot start agents yet: only a part of it works
([Windows (preview)](install.md#windows-preview)). Until it can, you can run
the Linux version inside WSL. This page is a stopgap for that.

WSL (Windows Subsystem for Linux) is a Microsoft feature that runs a real
Linux system, such as Ubuntu, inside Windows.

## What was tested

Tested on 2026-12-29 with WSL 2, Ubuntu 24.04 and x86_64:

- Herdr 0.9.5 and Multiverse 0.1.85 installed, Multiverse with the normal
  plugin command.
- `multiverse onboard`, `check`, `doctor` and `workers` ran.
- One Herdr plugin action ran.

Not tested: a signed-in agent, dispatching a task, the timer, arm64, WSL 1,
and long use. Steps marked **(not yet tried)** come from the vendor's
documentation or from our Linux instructions. Nobody has run them for this
guide.

## 1. Install WSL 2 and Ubuntu

You need Windows 11, or Windows 10 version 2004 or newer. Open PowerShell
with "Run as administrator" and run **(not yet tried in this exact form)**:

```powershell
wsl --install -d Ubuntu-24.04
```

Restart Windows if asked. Then open **Ubuntu** from the Start menu; its name
there may include the version. The first time, it asks you to create a Linux
user name and password. These are separate from your Windows ones.

In PowerShell, `wsl --list --verbose` should show `2` under `VERSION`.
Microsoft's [Install WSL](https://learn.microsoft.com/en-us/windows/wsl/install)
page has the details.

Run every command below in the Ubuntu window unless the step says
PowerShell.

## 2. Install Herdr and Multiverse

1. Make sure the download tools are there **(not yet tried)**:

   ```sh
   sudo apt update && sudo apt install -y curl git
   ```

2. Install Herdr with the Linux command on
   [Herdr's install page](https://herdr.dev/tui/docs/install/). Do this even
   if you already have Herdr for Windows. If the installer says its
   directory is not in your `PATH`, add the line it prints to `~/.bashrc`
   and open a new Ubuntu window.
3. Install Multiverse with the command in
   [Install via Herdr](install.md#install-via-herdr).
4. Make the `multiverse` command available in your shell
   **(not yet tried)**. Follow
   [Put `multiverse` on your `PATH`](install.md#put-multiverse-on-your-path).

## 3. Create the config

This writes the config where the Herdr plugin reads it **(`onboard` was
tested; this exact form is not yet tried)**:

```sh
multiverse onboard --config "$(herdr plugin config-dir multiverse)/config.toml"
```

`onboard` asks questions as it goes. Two of them depend on later steps:

- If you add a first project, use a folder inside Linux (step 4).
- If it offers to run `multiverse start`, answer `n` until you have signed
  in to your agent programs (step 5).

A `multiverse` command that you type yourself does not look in the plugin's
config folder. Give it the same `--config` option each time, or set
`MULTIVERSE_CONFIG` to that file's path. See
[Where the config file lives](ONBOARDING.md#where-the-config-file-lives),
and [Configure before invoking an action](install.md#configure-before-invoking-an-action)
for what goes in the file.

## 4. Keep your files inside Linux

Put projects in your Linux home folder, for example `~/code/my-app`. Do not
put them, or the Multiverse config, under `/mnt/c`, which is your Windows
drive. There are two reasons:

- Microsoft says files are fastest in the
  [WSL file system](https://learn.microsoft.com/en-us/windows/wsl/filesystems)
  when you work from a Linux command line.
- By default, Linux
  [file permissions](https://learn.microsoft.com/en-us/windows/wsl/file-permissions)
  do not fully work on Windows files. Multiverse's config should be readable
  only by you.

To see a Linux folder in File Explorer, run `explorer.exe .` in it
**(not yet tried)**.

## 5. Sign in to each agent program

**(Not yet tried.)** Install and sign in to each agent program inside
Ubuntu, even if you already use it on Windows. The Linux programs keep their
sign-ins in your Linux home folder, so they do not see your Windows ones.

- Claude Code: [setup](https://code.claude.com/docs/en/setup) and
  [sign-in](https://code.claude.com/docs/en/authentication).
- Codex: [WSL setup](https://learn.chatgpt.com/docs/windows/wsl) and
  [sign-in](https://learn.chatgpt.com/docs/auth). Current versions need
  WSL 2.
- Grok: [install and sign-in](https://docs.grok.com/build/overview).

Each Multiverse account has its own sign-in folder. Follow
[Accounts](ONBOARDING.md#accounts), and the section for your agent program
after it, so that you sign in to the right one.

Then continue with step 4 of the README's
[Quick start](../README.md#quick-start). The timer below is optional.

## 6. The timer needs systemd

The [host timer](install.md#host-timer-for-the-quota-park) is optional. It
uses systemd, the Linux service manager. Microsoft says systemd is on by
default in the current Ubuntu that `wsl --install` installs. To check, run:

```sh
systemctl --user show-environment
```

If that prints an error, see [Common problems](#common-problems). The timer
itself is **not yet tried** in WSL.

## When WSL stops

Everything inside WSL stops with it: Herdr, running agents and the timer.
Your files stay. WSL stops when:

- you shut down or restart Windows;
- you run `wsl --shutdown` in PowerShell;
- Windows decides WSL is idle. Microsoft documents
  [idle timeouts](https://learn.microsoft.com/en-us/windows/wsl/wsl-config),
  and says that
  [systemd services do not keep WSL running](https://learn.microsoft.com/en-us/windows/wsl/systemd).

So the timer cannot wake a stopped WSL. Keep an Ubuntu window open while
agents work. We have not tested how long WSL stays up without one. To carry
on after a stop, open Ubuntu, start `herdr`, then run `multiverse start` in
your project's folder, with the config from step 3 **(not yet tried)**.

## Update

**(Not yet tried.)** Stop active work first.

- WSL: run `wsl --update` in PowerShell.
- Ubuntu: `sudo apt update && sudo apt upgrade`.
- Herdr: `herdr update`, if you used Herdr's own installer.
- Multiverse: follow
  [Upgrade to the latest release](install.md#upgrade-to-the-latest-release).
  A new version can land in a new folder, so that section also covers
  re-pointing the link from step 2.

## Common problems

These fixes come from the documentation and are **not yet tried**.

- **`wsl --install` only prints help text.** WSL is already installed. Run
  `wsl --list --online` to see the Ubuntu names, then
  `wsl --install -d <name>`.
- **`herdr` or `multiverse` is "command not found".** Open a new Ubuntu
  window. If it still fails, check that `~/.local/bin` is in your `PATH`.
  For `multiverse`, also check that you made the link in step 2.
- **An agent program is not signed in, or behaves like the Windows one.**
  Run `command -v claude` (or `codex`, or `grok`). WSL adds Windows programs
  to the Linux `PATH` by default. A path that starts with `/mnt/c` is the
  Windows copy, so install the program inside Ubuntu.
- **`multiverse timer install` prints a crontab line and installs nothing.**
  systemd is not available. Follow Microsoft's
  [systemd steps](https://learn.microsoft.com/en-us/windows/wsl/systemd),
  run `wsl --shutdown` in PowerShell, open Ubuntu and try again.

For anything else, see
[Verification and troubleshooting](install.md#verification-and-troubleshooting).
