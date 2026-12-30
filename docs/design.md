# Design

pcsend sends files and folders to another PC you own, over LAN or Tailscale. It is made to be driven by scripts and AI agents, so sending never asks anything, prints JSON on request, and has clear exit codes.

## Scope

The app, and the commands `send`, `devices`, `menu`, `pair` and `receive`, on 64-bit Windows.

Not included: syncing folders, Git history, macOS and Linux. An earlier version synced projects too. It was removed because Git and GitHub do that well, and it was the only part that could change or delete existing files. Commit `c0439ef` is the last one that has it.

TCP with TLS 1.3 was chosen over QUIC because it uses less CPU on a fast LAN.

`%USERPROFILE%\.pcsend\arrived` lists what arrived, because the inbox is normally Downloads, which has other files too.

## Phones

`src/phone.rs` serves one page over plain HTTP on port 47812, from the first time the Pair screen opens until pcsend closes. The page is in `phone/`.

- The page and the PC run SPAKE2 with the code, then encrypt each message with ChaCha20-Poly1305. `phone/src` has this once, in Rust, and the page uses it as WebAssembly, because browsers offer no cryptography to pages without HTTPS. `phone/page.wasm` is built with `phone/build.ps1` and committed, so installing needs no extra tools.
- The QR code is `HTTP://<address>/#<code>`. Browsers never send the part after `#`, and the page removes it from the address and pairs with it. Someone who opens the link by hand types the code.
- PCs and phones share one code object, so there are 3 tries in total and one use.
- Keys are only in memory. Closing pcsend disconnects every phone.
- Files travel in 2 MiB pieces, 3 at a time. A lost request is encrypted again and repeated, and repeating a message changes nothing. Files are written to `<inbox>\.pcsend\phone`, then moved into the inbox under the first free name.
- The page asks every second which files it can get, and then for their pieces. It can only read files that were chosen for it. It keeps them until the person saves them, because a page without HTTPS cannot write to disk or share.
- Requests must name an address of this PC, and must not come from another website.

[phone-plan.md](phone-plan.md) has the reasons, and what is still missing.

## Sending

Each file or folder that is named is one item:

1. The sender connects and lists its files at the same time. Git folders and links are left out, and so are secrets inside folders.
2. If nothing there has that name yet, small files are sent while the rest is still being read. Otherwise the sender hashes everything first, to send only what is missing.
3. If the inbox has an identical item, under any number, nothing is sent. Files with the right content in an older version are copied instead of sent. For a changed file over 1 MB, the receiver describes the pieces of its old version, and only the changed pieces travel.
4. Everything arrives in `<inbox>\.pcsend\staging` and is verified there with BLAKE3. The finished item is then moved into the inbox at once, so nothing half-finished is ever visible. The hidden `<inbox>\.pcsend` is removed when nothing unfinished is left in it.
5. A taken name gets the next free number. The move fails if the name exists, so nothing can be replaced.

Small files travel in batches. Data is compressed when that helps. Both versions of a changed file are cut where their content says so, so an insertion only changes the pieces around it.

An interrupted transfer keeps what arrived, and the next one continues from there. That includes a large file that was cut off, whose whole content is verified at the end.

## The app

It opens when pcsend is run without a command in a terminal, or when `send` gets files but no PC. With `--json`, or if input or output is not a terminal, it never opens.

- Slow work runs on other threads, which report with a `Msg`. Only `app.rs` changes the state, and `view.rs` only draws it.
- Each transfer or pairing has a number, so late results of an abandoned one are ignored.
- Stopping a transfer makes its progress callback return an error. What arrived is kept, so sending again continues.
- It uses the terminal's own 16 colors, respects `NO_COLOR`, and only uses symbols that old Windows console fonts have.
- Terminals type the path of a file that is dropped on them. The picker recognises paths that arrive at once and selects them.
- On the home screen letters are commands, so many different letters at once are taken as a paste and ignored.

## The window

`window/` builds `pcsend-app.exe`. It uses the same library as the commands and draws everything itself with Direct2D and DirectWrite, so there is no web engine and nothing to install.

- `core.rs` knows the devices, transfers and pairing. Slow work runs on other threads, which only wake the window.
- `page.rs` decides where everything goes and what is under the pointer. It does not use Windows, so tests cover it at many sizes.
- `draw.rs` draws that. A test draws every page to a picture. Set `PCSEND_PICTURES` to a folder to look at them.
- `win.rs` handles the messages, tray icon, dialogs, dropped files and notifications. Its state is never borrowed while a dialog is open, because Windows can call the window again at that time.
- `Settings.tray` decides if closing and minimizing hide the window or not. Only then is there a tray icon. No code is shown while the window is hidden.
- `login.rs` writes the entry that starts it with Windows, with `startup` as argument. It then opens hidden or minimized, and shows no code until someone opens it.
- A notification can show a file in its folder. Nothing that arrives is ever opened.
- It follows light, dark and high contrast mode, the text size, and the setting that turns animations off. Everything works with the keyboard. Screen readers cannot read it yet.

## Safety

- The receiver checks every name and path. It refuses `..`, drive letters, names reserved by Windows, `.git` and its own folder.
- It only writes inside the inbox, apart from pcsend's own settings and log.
- Nothing that arrives is ever run.
- Both PCs need the same message version, `VERSION` in `proto.rs`.

## Connection

- pcsend makes a new key each time it opens. Both sides must present the key they saw while pairing.
- Pairing uses a 6-digit code that works once, for 2 minutes and 3 attempts. SPAKE2 turns it into a shared secret tied to the TLS session, so the code cannot be guessed offline or intercepted.
- Order: saved LAN addresses, then mDNS discovery, then Tailscale.
- Only private, link-local and Tailscale addresses are accepted.

## Temporary pairings

`Config` keeps the key, the connected PCs and the port in memory. Only settings, the log and the list of arrivals are on disk.

- The app, or `pcsend pair` in a terminal, receives while it is open (`service::Receiver`). It tells the other PC its port while pairing.
- When it closes it sends `Request::Bye`, and the other PC forgets it. After a crash, the old entry shows as offline and is replaced when that PC pairs again.
- Commands find the app through a lock, `open.lock`, and a named pipe (`door.rs`). The pipe allows one Windows user and rejects other PCs. The app does the work, so keys never leave it.

"Send with pcsend" in Explorer starts `pcsend-open.exe` once for each selected file. It has no window, and runs `pcsend open`. The first one opens the app if necessary, and all of them hand over their file through the pipe.

`old.rs` removes what versions before 0.7 saved. The app asks before it removes their login task, because that needs admin approval.

`pcsend hold` keeps pcsend open without a window for tests. It refuses to run unless `PCSEND_LOCAL_ONLY` is set.

## Module map

| File | Responsibility |
|---|---|
| `cli.rs`, `main.rs` | Arguments, output, exit codes |
| `bin/send.rs` | The short `send` command, which only starts `pcsend send` |
| `app.rs`, `view.rs`, `picker.rs` | The app: state and keys, drawing, choosing files |
| `look.rs` | Sizes, times, colors and the progress line |
| `bin/pcsend-open.rs` | What Explorer starts |
| `config.rs` | Settings, and the key and connected PCs in memory |
| `tls.rs`, `net.rs` | Encryption, finding and connecting to a PC |
| `pair.rs` | Pairing |
| `proto.rs` | Messages |
| `send.rs` | Both sides of sending, and the inbox |
| `transfer.rs` | Moves file contents |
| `staging.rs` | Where incoming files are put together |
| `delta.rs` | Finds the changed pieces of large files |
| `files.rs`, `paths.rs` | Reading and hashing, safe paths, names that look like secrets |
| `menu.rs` | Send with pcsend in Explorer |
| `build.rs`, `assets/` | The logo and program icons. `assets/icon.py` draws them |
| `door.rs` | Lets commands use the open app |
| `service.rs` | Receiving while pcsend is open, the firewall rule |
| `old.rs` | Removes what older versions left |
