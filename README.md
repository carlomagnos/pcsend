<img src="assets/logo.svg" alt="" width="64">

# pcsend

Send files between your phone and your PC, and between your Windows PCs, over your local network or Tailscale. No cloud, no account, no size limit.

```console
> pcsend send photo.jpg laptop
photo.jpg -> C:\Users\you\Downloads\photo.jpg
Sent 1 file (2.5 MB) to laptop over lan in 0.1 s.
```

- **No clicking accept.** Files go straight to the other PC's inbox. Nothing there is ever replaced.
- **Fast.** Files that are already there are not sent again. If a large file changed, only the changed parts are sent.
- **No app on the phone.** Scan a QR code and choose photos or files.
- **Private.** Everything you send is encrypted, and only phones and PCs you paired can send. Pairing ends when pcsend closes.
- **Reliable.** Every file is checked on arrival, and interrupted transfers continue where they stopped.
- **A small Windows app.** Click a device and choose files, or drop them on it. There is also an app for the terminal.
- **Made for scripts and AI agents.** Commands ask no questions, can print JSON, and have clear exit codes.

> **Status:** early version. Keep a separate backup of anything important.

## Install

You need 64-bit Windows 10 or 11.

Download `pcsend-windows-x64.zip` from [Releases](https://github.com/carlomagnos/pcsend/releases) and unzip it to a folder in your `PATH`, on both PCs. Keep the programs together. The program is not code-signed, so Windows may warn you the first time you run it.

Or build it with [Rust](https://rustup.rs) 1.89 or newer:

```powershell
cargo install --git https://github.com/carlomagnos/pcsend pcsend pcsend-window
```

## The app

Open `pcsend-app.exe` on both PCs:

1. Windows asks once to approve pcsend, so other devices can reach the PC. Choose **Yes**.
2. Type the code that one PC shows on the other. For a phone, scan the QR code.
3. Click a device and choose files, or drop files and folders on it. Its square fills up while they are sent.

Closing the window quits pcsend and disconnects your devices. Two settings change that, and both are off at first. Open them with the gear:

- **Minimize to tray** keeps pcsend open next to the clock when you close or minimize it. Click its icon to open it again, or right-click it to quit.
- **Start with Windows** opens pcsend when you sign in, minimized or next to the clock.

A notification tells you when something arrived, and can show it in its folder.

To only send from a PC, turn off **Receive files** in settings.

You can also copy files in Explorer and press `Ctrl+Alt+S` in any app, then choose a device.

## The terminal app

Run `pcsend` without a command on both PCs. Only one of the two apps can be open at a time. Then:

1. Press `s`, choose **Allow in the firewall**, and approve it. Do this once on each PC.
2. Press `p` on both. Type the code that one shows on the other.
3. Choose a PC, then the files. Type to filter, press `Space` to select several, or drop files on the window.

PCs stay connected until pcsend closes on either one. After that, pair again. Files only arrive while pcsend is open.

The keys you can use are always at the bottom. `send photo.jpg`, without a PC, opens the app to choose one.

### From Explorer

In settings, turn on **Right-click menu in Explorer**. Then right-click files or folders and choose **Send with pcsend**. On Windows 11 it is under **Show more options**. The app opens with them already chosen.

## Phones

1. In the app, click **Pair**, or press `p` in the terminal. It shows a QR code and a code.
2. On the phone, scan the QR code to connect. Or open the link and type the code.
3. Choose photos, videos or files. They arrive in `Downloads` on the PC.

To send **to** the phone, choose it in the app, then the files. They appear on the page, each with a **Save** button. Very large files may not fit in the memory of the phone's browser.

The phone must be on the same network as the PC, or on your Tailscale. It stays connected until you close pcsend, and then needs a new code. Keep the page open while it sends. If the phone locks, the transfer continues when you unlock it.

## Commands

Commands use the open app, so open pcsend and pair first.

```powershell
send photo.jpg laptop
send report.pdf D:\videos laptop    # several files and folders
pcsend devices                      # connected PCs, and which are online
pcsend pair                         # show a code, or enter one: pcsend pair 482913
pcsend firewall --status            # does something block other devices?
```

`send` is short for `pcsend send`. Use the long form in scripts, in case a PC has another program called `send`.

A terminal is enough too. Without the app, `pcsend pair` stays connected and receives until you press Enter there. If the PCs do not find each other, add `--address` with the first PC's IP address.

Files arrive in `Downloads`. To use another folder, choose **Save files to** in settings.

If a name is taken, the new file becomes `photo (2).jpg`. A file that is already there is not sent again. Inside folders, files that look like secrets, such as `.env`, are left out unless you add `--include-secrets`. `.git` folders and links are always left out. pcsend lists everything it skipped.

## More

- [For scripts and AI agents](docs/agents.md): JSON fields, exit codes and a skill for Claude Code
- [Design](docs/design.md)

## Security

- pcsend makes a new key each time it opens. Keys and connected devices are only in memory, never on disk. Both sides must present the key they saw while pairing, over TLS 1.3.
- Commands reach the open app only on this PC, and only as the same Windows user.
- The pairing code works once, for 2 minutes and 3 attempts. It is never sent, and SPAKE2 keeps it from being guessed offline. The QR code contains it, so only show that screen to people who may connect.
- Only local network and Tailscale addresses can connect.
- The phone page opens without HTTPS, because a browser would warn about a certificate your PC made itself. The page encrypts everything it sends with a key that both sides make from the code. Someone who can change traffic on your Wi-Fi could still replace the page itself, so use Tailscale on networks you do not trust.
- A paired phone or PC can add files to your inbox, so only pair devices you control. It cannot write anywhere else, or change files that are already there.
- Received files are never run.

Found a security problem? Please report it privately through the repo's Security tab.

## If something does not work

| Problem | Try |
|---|---|
| The other PC is offline | Is pcsend open there? `pcsend firewall --status` lists firewall and network problems |
| LAN does not work, Tailscale does | The network is probably marked Public. If you trust it, set it to Private in Windows Settings |
| You use another firewall or a VPN | Allow `pcsend-app.exe` and `pcsend.exe` in the firewall, and local network sharing in the VPN |
| PCs do not find each other | `--address <ip>` on `pair` or `send` |

Settings and logs are in `%USERPROFILE%\.pcsend`.

Version 0.7 no longer runs in the background. It removes the saved keys and shortcuts of older versions, and asks before it removes their start at login.

## Development

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets
./phone/build.ps1    # only after changing phone/src
```

The tests simulate two PCs with separate settings on one machine. [docs/design.md](docs/design.md) explains how it works, and [docs/two-pc-test.md](docs/two-pc-test.md) covers what only real PCs can prove.

## License

[MIT](LICENSE)
