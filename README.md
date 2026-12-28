# agentsend

Send files and folders between your Windows PCs with one command, over your local network or Tailscale. No cloud, no account, no size limit.

```console
> agentsend send photo.jpg laptop
photo.jpg -> C:\Users\you\Downloads\agentsend\photo.jpg
Sent 1 file (2.5 MB) to laptop over lan in 0.1 s.
```

- **No clicking accept.** Files go straight to the other PC's inbox. Nothing there is ever replaced.
- **Fast.** Files that are already there are not sent again. If a large file changed, only the changed parts are sent.
- **Private.** Everything is encrypted, and only PCs you paired can connect.
- **Reliable.** Every file is checked on arrival, and interrupted transfers continue where they stopped.
- **An app in your terminal.** Run `agentsend` to pair, choose files and watch progress without typing commands.
- **Made for scripts and AI agents.** Commands ask no questions, can print JSON, and have clear exit codes.

> **Status:** early version. Keep a separate backup of anything important.

## Install

You need 64-bit Windows 10 or 11.

Download `agentsend-windows-x64.zip` from [Releases](https://github.com/carlomagnos/agentsend/releases) and unzip it to a folder in your `PATH`, on both PCs. The program is not code-signed, so Windows may warn you the first time you run it.

Or build it with [Rust](https://rustup.rs) 1.89 or newer:

```powershell
cargo install --git https://github.com/carlomagnos/agentsend
```

## The app

Run `agentsend` without a command on both PCs:

1. Press `s`, choose **Firewall and start at login**, and approve it. Do this on each PC that receives.
2. Choose **Pair a PC**. Show a code on one PC and enter it on the other.
3. Choose a PC, then the files. Type to filter, press `Space` to select several, or drop files on the window.

The keys you can use are always at the bottom. `agentsend send photo.jpg`, without a PC, opens the app to choose one.

Everything can also be done with commands, as shown below.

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

If a name is taken, the new file becomes `photo (2).jpg`. A file that is already there is not sent again. Inside folders, files that look like secrets, such as `.env`, are left out unless you add `--include-secrets`. `.git` folders and links are always left out. agentsend lists everything it skipped.

## More

- [For scripts and AI agents](docs/agents.md): JSON fields, exit codes and a skill for Claude Code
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
- A paired PC can add files to your inbox, so only pair PCs you control. It cannot write anywhere else, or change files that are already there.
- Received files are never run.

Found a security problem? Please report it privately through the repo's Security tab.

## If something does not work

| Problem | Try |
|---|---|
| The other PC is offline | `agentsend receive --status` there. It lists firewall and network problems |
| LAN does not work, Tailscale does | The network is probably marked Public. If you trust it, set it to Private in Windows Settings |
| You use another firewall or a VPN | Allow `agentsend.exe` in the firewall, and local network sharing in the VPN |
| PCs do not find each other | `--address <ip>` on `pair` or `send` |

Settings and logs are in `%USERPROFILE%\.agentsend`.

## Development

```powershell
cargo test
cargo clippy --all-targets
```

The tests simulate two PCs with separate settings on one machine. [docs/design.md](docs/design.md) explains how it works, and [docs/two-pc-test.md](docs/two-pc-test.md) covers what only real PCs can prove.

## License

[MIT](LICENSE)
