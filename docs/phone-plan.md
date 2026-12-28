# Plan: temporary pairing, and phones by QR code

Status: phones are done. Step 6 has its own plan, [temporary-plan.md](temporary-plan.md).

## Goal

Pair a PC or a phone in seconds, send files, and close pcsend when done. Closing it forgets every pairing. Phones need nothing installed. There is no account and no cloud.

## How it looks

One **Pair** screen for everything:

```text
  Pair

  █▀▀▀▀▀█ ▄▀ █▀▀▀▀▀█      Code   482 913      1:47
  █ ███ █ ▀▄ █ ███ █
  █ ▀▀▀ █ █▀ █ ▀▀▀ █      Phone  scan this, or open 192.168.1.20:47812
  ▀▀▀▀▀▀▀ ▀▄ ▀▀▀▀▀▀▀      PC     open pcsend there and choose Pair

  Esc back
```

1. **Scanning the QR code** connects the phone, because it contains the code. **Opening the link** by hand opens the page, which asks for the code.
2. **Entering the code**, on a phone or another PC, pairs them. The screen closes, and the device appears under **Connected**.
3. **Closing pcsend** on either side ends the pairing. The next time, pair again.

On the phone:

```text
  Send to desktop

  [      Choose photos or files      ]

  IMG_2041.jpg        done
  IMG_2042.mov        62%   38 MB/s
```

## Ways to do it

| | How | Good | Bad |
|---|---|---|---|
| **1. The PC serves the page** (recommended) | Plain `http://`, and the page itself encrypts files with a key made from the code | Any browser, no internet, no warnings to click through, small | Someone on the same Wi-Fi who can change traffic could replace the page |
| 2. The PC serves it over HTTPS | A certificate the PC made itself | Standard encryption | Every phone shows a full-page security warning, and accepting it proves nothing |
| 3. A page on Cloudflare or Vercel connects to the PC | The page comes over real HTTPS, and the QR code says which PC to trust | Safest | Needs internet, and the page must be public. Chrome asks for permission. Reports about Safari disagree |

Start with 1. The part that encrypts and uploads can be kept if 3 becomes worth it.

## What changes for PCs

Today PCs pair once, and a background program receives even when the app is closed. With temporary pairing:

- Receiving works only while pcsend is open. The background program, start at login and `receive --install` go away. Only the firewall rule stays.
- `send photo.jpg laptop` and AI agents work while pcsend is open and paired on both PCs. Otherwise they stop with a clear "not paired" error.
- The Send to menu in Explorer goes away, because its list of PCs would nearly always be out of date.
- Saved keys and the list of paired PCs are no longer stored. Each launch makes a new key that exists only in memory.

## Security of the first version

- Every device needs the 6-digit code. The QR code contains it, so a photo of the screen is enough to connect, but only once and only for 2 minutes.
- The code works once, for 2 minutes and 3 tries. SPAKE2 turns it into a strong key, on the page too, so someone listening on the Wi-Fi cannot work it out.
- The page encrypts and signs every piece with that key. A listener cannot read files, and cannot send any.
- **What it does not stop:** someone on the same network who actively changes traffic could serve a fake page to a phone. So phones are for networks you trust. If the phone has Tailscale, the QR code can use that address instead, which closes this gap. PCs do not have it.
- The page is only served while pcsend is open.
- A phone can only add files. It cannot see the inbox or anything else on the PC.
- Names are checked and numbered by the same code as today. Nothing is replaced, and nothing that arrives is run.

## Decided

- **Phone to PC first.** PC to phone comes later. Without HTTPS a browser must hold the whole decrypted file in memory, so large videos could fail.
- It uses its own port, 47812. The existing firewall rule covers it, because the rule allows the program and not a port.
- The page is one small file inside `pcsend.exe`. It loads nothing from the internet.
- Files travel in pieces, so a dropped connection continues while the page stays open. A piece counts only after its signature is checked.
- A new code appears when one expires or is used. The QR code changes with it, and the link stays the same.
- Commands talk to the open app, which holds the keys. Only programs of the same Windows user can do that.
- The page's encryption is the same Rust code as the PC's, compiled to WebAssembly, so there is only one version to get right.
- Not included: remembering devices after pcsend closes, sending folders, and an installable phone app.

## Steps

1. **Try the risky part on a real phone.** A throwaway page that opens by QR code, pairs with the 6-digit code, then encrypts and uploads one large video. It must work in Safari on iPhone and Chrome on Android, and shows the speed. If encryption in the page is too slow, or a browser refuses the address, stop and choose again.
2. **Server and encryption.** Only the few requests the page needs, with limits on size, time and connections. Tests for wrong keys, repeated, reordered and changed pieces, bad names, and requests from other websites.
3. **Into the inbox.** Reuse the staging folder, name checks and numbering. Tests for interruptions, a full disk and names already taken.
4. **The page.** Choose files, progress, continue, clear errors. Light and dark, large text, screen readers.
5. **The PC side.** The new Pair screen, and the connected devices on the home screen.
6. **Temporary PCs.** Keys only in memory, receiving inside the app, commands through the open app. Then remove the background program, start at login, saved pairings and the Send to menu. Clear help if the window is too small for the code.
7. **Real test and docs.** iPhone and Android on Wi-Fi, a locked screen halfway, and a phone on another network.

## Only a real phone can prove

- Speed, and how the page behaves when the phone locks its screen. Browsers usually pause it.
- Whether the router lets Wi-Fi devices reach each other. Guest networks often do not.
- That the terminal draws the code clearly enough to scan.
