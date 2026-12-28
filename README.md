# pcsend

Send files and folders between your Windows PCs with one command, over your local network or Tailscale. No cloud, no account, no size limit.

```console
> send photo.jpg laptop
photo.jpg -> C:\Users\you\Downloads\pcsend\photo.jpg
Sent 1 file (2.5 MB) to laptop over lan in 0.1 s.
```

- **No clicking accept.** Files go straight to the other PC's inbox. Nothing there is ever replaced.
- **Fast.** Files that are already there are not sent again. If a large file changed, only the changed parts are sent.
- **Private.** Everything is encrypted, and only PCs you paired can connect.
- **Reliable.** Every file is checked on arrival, and interrupted transfers continue where they stopped.
- **An app in your terminal.** Run `pcsend` to pair, choose files and watch progress without typing commands.
- **Made for scripts and AI agents.** Commands ask no questions, can print JSON, and have clear exit codes.

> **Status:** early version. Keep a separate backup of anything important.

## Install

You need 64-bit Windows 10 or 11.

Download `pcsend-windows-x64.zip` from [Releases](https://github.com/carlomagnos/pcsend/releases) and unzip it to a folder in your `PATH`, on both PCs. Keep `pcsend.exe` and `send.exe` together. The program is not code-signed, so Windows may warn you the first time you run it.

Or build it with [Rust](https://rustup.rs) 1.89 or newer:

```powershell
cargo install --git https://github.com/carlomagnos/pcsend
```

## The app

Run `pcsend` without a command on both PCs:

1. Press `s`, choose **Firewall and start at login**, and approve it. Do this on each PC that receives.
2. Choose **Pair a PC**. Show a code on one PC and enter it on the other.
3. Choose a PC, then the files. Type to filter, press `Space` to select several, or drop files on the window.

The keys you can use are always at the bottom. `send photo.jpg`, without a PC, opens the app to choose one.

Everything can also be done with commands, as shown below.

## Set up once

**1. On each PC that receives**, run this. It allows pcsend in the firewall and starts it at login, so Windows asks for admin approval.

```powershell
pcsend receive --install
```

**2. Pair the PCs.** On one, run `pcsend pair`. It shows a code to enter on the other:

```console
> pcsend pair
Code: 482913
On the other PC, run: pcsend pair 482913
```

If the PCs do not find each other, add `--address` with the first PC's IP address.

## Send files

```powershell
send photo.jpg laptop
send report.pdf D:\videos laptop    # several files and folders
pcsend devices                      # paired PCs, and which are online
```

`send` is short for `pcsend send`. Use the long form in scripts, in case a PC has another program called `send`.

To send from Explorer instead, run `pcsend menu` once. Your paired PCs then appear when you right-click files and choose **Send to**. On Windows 11, that is under **Show more options**. `pcsend menu --remove` takes them out again.

Files arrive in `Downloads\pcsend`. To use another folder, run `pcsend receive --inbox <folder>` on the PC that receives.

If a name is taken, the new file becomes `photo (2).jpg`. A file that is already there is not sent again. Inside folders, files that look like secrets, such as `.env`, are left out unless you add `--include-secrets`. `.git` folders and links are always left out. pcsend lists everything it skipped.

## More

- [For scripts and AI agents](docs/agents.md): JSON fields, exit codes and a skill for Claude Code
- [Design](docs/design.md)

```powershell
pcsend receive --status          # is it running, and is anything blocking it?
pcsend receive --stop
pcsend receive --uninstall       # remove the firewall rule and start at login
pcsend pair --remove laptop      # stop trusting a PC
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
| The other PC is offline | `pcsend receive --status` there. It lists firewall and network problems |
| LAN does not work, Tailscale does | The network is probably marked Public. If you trust it, set it to Private in Windows Settings |
| You use another firewall or a VPN | Allow `pcsend.exe` in the firewall, and local network sharing in the VPN |
| PCs do not find each other | `--address <ip>` on `pair` or `send` |

Settings and logs are in `%USERPROFILE%\.pcsend`.

## Development

```powershell
cargo test
cargo clippy --all-targets
```

The tests simulate two PCs with separate settings on one machine. [docs/design.md](docs/design.md) explains how it works, and [docs/two-pc-test.md](docs/two-pc-test.md) covers what only real PCs can prove.

## License

[MIT](LICENSE)
