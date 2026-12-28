# Plan: temporary PC pairings

Status: built in 0.7.0. The test on two real PCs is still open. The Send to menu became **Send with pcsend** in the right-click menu. This is step 6 of [phone-plan.md](phone-plan.md).

## What changes for you

| | Now | After |
|---|---|---|
| Pairing PCs | Once, forever | Each time, until pcsend closes on either PC |
| Receiving | A background program, also at login | Only while pcsend is open |
| `send photo.jpg laptop`, AI agents | Always | While pcsend is open and paired on both PCs |
| Send to menu in Explorer | Yes | Gone |
| On disk | Keys, paired PCs, settings, list of arrivals | Settings, the log and the list of arrivals |

The cost: nothing arrives at a PC where pcsend is closed, and after a restart you pair again.

## How it works

- **Keys:** the app makes a new key each time it opens. The key and the paired PCs are only in memory, as phones are today.
- **Receiving:** the open app receives. If port 47810 is taken it uses another one, and tells the other PC while pairing. The firewall rule already allows the program on any port.
- **Commands:** `send`, `devices` and `pair` ask the open app to do the work, through a named pipe that only your Windows user can open, and only from this PC. The app does the sending, so keys never leave it. Without an open app they stop with "pcsend is not open" and exit code 4.
- **`pcsend pair` without the app:** it stays open after pairing and does the same job until you press Enter, as it does for phones now. So a terminal is enough.
- **Closing:** pcsend tells connected PCs, and they remove it from their list. If it crashes, or the network drops, it shows as offline. If it only lost the network, it comes back by itself. Closing during a transfer asks first.
- **Continuing a transfer** still works after pairing again, because unfinished files are recognized by their content and not by the key.
- **A second window** says that pcsend is already open.

## Order

Each step passes all tests and is a working version. Old parts go last.

1. **Memory and receiving in the app.** PCs paired in the app are temporary and shown under **Connected**. The background receiver, saved pairings and commands still work as today.
2. **Commands through the app.** They use the open app if there is one, and the old way if not. `pcsend pair` stays open. Tests: another Windows user cannot use the pipe, closing the app halfway, two commands at once.
3. **You try it** on both PCs, with the old parts still there.
4. **Remove the old parts:** background receiver, start at login, saved keys and pairings, Send to menu, and `receive`. Only the firewall rule stays, as **Allow in the firewall** in Settings and `pcsend firewall`.
5. **Clean up what older versions left.** The first start removes the saved keys, the list of PCs and pcsend's Send to shortcuts. The login task needs admin approval, so pcsend asks first. Then the docs and the skill for Claude.

Both PCs need the new version. An older one gets a message that says to update.

## Not included

Remembering devices, receiving while pcsend is closed, and syncing.
