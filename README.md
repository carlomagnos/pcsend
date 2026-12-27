# agentsend

Send files and sync folders between your Windows PCs, over your local network or Tailscale. No cloud, no account, no size limit.

```console
> agentsend send photo.jpg laptop
photo.jpg -> C:\Users\you\Downloads\agentsend\photo.jpg
Sent 1 file (2.5 MB) to laptop over lan in 0.1 s.
```

- **Send** puts files or folders in the other PC's inbox. Nothing there is ever replaced.
- **Sync** updates a project on the other PC, including unfinished work and Git history. Anything it replaces is backed up first.
- **Private.** Everything is encrypted, and only PCs you paired can connect.
- **Reliable.** Every file is checked on arrival, and interrupted transfers continue where they stopped.
- **Made for scripts and AI agents.** No questions, JSON output and clear exit codes.

> **Status:** early version. Keep a separate backup of anything important.

## Install

You need 64-bit Windows 10 or 11. Syncing also needs [Git](https://git-scm.com/download/win).

Download `agentsend-windows-x64.zip` from [Releases](https://github.com/carlomagnos/agentsend/releases) and unzip it to a folder in your `PATH`, on both PCs. The program is not code-signed, so Windows may warn you the first time you run it.

Or build it with [Rust](https://rustup.rs) 1.89 or newer:

```powershell
cargo install --git https://github.com/carlomagnos/agentsend
```

## Set up once

**1. On each PC that receives**, run this. It allows agentsend in the firewall and starts it at login, so Windows asks for admin approval.

```powershell
agentsend receive --install
```

**2. Pair the PCs.** On one, run `agentsend pair`. It shows a code to enter on the other:

```console
> agentsend pair
Code: 482913
On the other PC, run: agentsend pair 482913
```

If the PCs do not find each other, add `--address` with the first PC's IP address.

## Send files

```powershell
agentsend send photo.jpg laptop
agentsend send report.pdf D:\videos laptop    # several files and folders
agentsend devices                             # paired PCs, and which are online
```

To send from Explorer instead, run `agentsend menu` once. Your paired PCs then appear when you right-click files and choose **Send to**. On Windows 11, that is under **Show more options**. `agentsend menu --remove` takes them out again.

Files arrive in `Downloads\agentsend`. To use another folder, run `agentsend receive --inbox <folder>` on the PC that receives.

If a name is taken, the new file becomes `photo (2).jpg`. A file that is already there is not sent again. Inside folders, files that look like secrets, such as `.env`, are left out unless you add `--include-secrets`.

## Sync a folder

On the PC that receives, choose once where your projects are:

```powershell
agentsend receive --root D:\projects
```

Then run `sync` inside a project:

```powershell
agentsend sync laptop                # add and update, delete nothing
agentsend sync laptop --dry-run      # only show what would happen
agentsend sync laptop --watch        # keep syncing as you save
agentsend sync laptop --overwrite    # make an exact mirror
```

If both PCs changed the same file, both versions are kept. Ignored files and secrets are never sent or deleted.

To undo a sync, run `agentsend restore` **on the PC that was changed**. It lists the backups, and `agentsend restore <id>` brings one back.

[docs/sync.md](docs/sync.md) has the exact rules. To leave a summary for whoever continues the work, use [`agentsend handoff`](docs/sync.md#hand-off-work).

## More

- [For scripts and AI agents](docs/agents.md): JSON fields, exit codes and a skill for Claude Code
- [How syncing works](docs/sync.md)
- [Design](docs/design.md)

```powershell
agentsend receive --status          # is it running, and is anything blocking it?
agentsend receive --stop
agentsend receive --uninstall       # remove the firewall rule and start at login
agentsend pair --remove laptop      # stop trusting a PC
```

## Security

- Each PC has its own key, stored with Windows DPAPI. Both sides must present a key saved during pairing, over TLS 1.3.
- The pairing code works once, for 2 minutes and 3 attempts. It is never sent, and SPAKE2 keeps it from being guessed offline.
- Only local network and Tailscale addresses can connect.
- A paired PC can add files to your inbox and change any project inside your `--root` folder, so only pair PCs you control. It cannot write anywhere else.
- Received files are never run.

Found a security problem? Please report it privately through the repo's Security tab.

## If something does not work

| Problem | Try |
|---|---|
| The other PC is offline | `agentsend receive --status` there. It lists firewall and network problems |
| LAN does not work, Tailscale does | The network is probably marked Public. If you trust it, set it to Private in Windows Settings |
| You use another firewall or a VPN | Allow `agentsend.exe` in the firewall, and local network sharing in the VPN |
| PCs do not find each other | `--address <ip>` on `pair` or `sync` |
| It refuses to overwrite a folder | It was never synced from this PC. Run a normal sync first |

Settings and logs are in `%USERPROFILE%\.agentsend`. Sync backups are in `.git\agentsend` in repos, and in `.agentsend` in other folders.

## Development

```powershell
cargo test
cargo clippy --all-targets
```

The tests simulate two PCs with separate settings on one machine. [docs/design.md](docs/design.md) explains how it works, and [docs/two-pc-test.md](docs/two-pc-test.md) covers what only real PCs can prove.

## License

[MIT](LICENSE)
