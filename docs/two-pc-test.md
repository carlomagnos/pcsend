# Test on two real PCs

The automated tests simulate two PCs on one machine. They cannot check discovery, the firewall, start at login, Tailscale or real network speed. This takes about 15 minutes.

**A** is the PC that sends, and **B** the one that receives. Run everything in PowerShell.

## 1. Copy the program

Copy the same `agentsend.exe` to `C:\Tools\agentsend` on both PCs. On both, for this window:

```powershell
$env:Path += ";C:\Tools\agentsend"
(Get-FileHash C:\Tools\agentsend\agentsend.exe).Hash
```

- [ ] Both show the same value.

## 2. Firewall

On B:

```powershell
agentsend receive --install
agentsend receive --status
```

- [ ] Windows asked for admin approval once.
- [ ] Status says it is receiving and starts at login, with no warnings.

If it warns that the network is Public and you trust it, set it to Private in Windows Settings, then check the status again.

If either PC has another firewall, such as simplewall, allow `agentsend.exe` there too. If a VPN is on, allow local network sharing in it.

## 3. Discovery and pairing

Run `agentsend pair` on B, then on A enter the code **without** `--address`:

```powershell
agentsend pair <code>
agentsend devices
```

- [ ] A found B on its own.
- [ ] B is online over `lan`.

## 4. Sending

On A, with any photo and folder:

```powershell
agentsend send <photo> <folder> <B>
agentsend send <photo> <B>
```

- [ ] Both are in `Downloads\agentsend` on B.
- [ ] The second command says B already has it.
- [ ] After `agentsend menu`, right-clicking a file and choosing **Send to** shows B, and the file arrives. `agentsend menu --remove` takes it out again.

In the app, on A:

- [ ] `agentsend` shows B as online. Sending a file dropped on the window works, and the progress looks right.
- [ ] `agentsend` open on B shows the file when it arrives.

## 5. Speed

On A, make a 1 GB file that does not compress:

```powershell
$f = [IO.File]::Create("$HOME\agentsend-test.bin"); $b = [byte[]]::new(64MB); $r = [Random]::new()
1..16 | % { $r.NextBytes($b); $f.Write($b, 0, $b.Length) }; $f.Close()
agentsend send "$HOME\agentsend-test.bin" <B>
```

Gigabit Ethernet needs at least 9 seconds.

- [ ] Time: ______
- [ ] The same file with LocalSend: ______

Then send a folder with many small files, and note the time: ______

## 6. Interruption

Delete `agentsend-test.bin` from the inbox on B. Send it again, and unplug B's network for a minute.

- [ ] A stops with a clear message, and `$LASTEXITCODE` is 8.
- [ ] The file is not in the inbox on B.
- [ ] After plugging it back in, the same command finishes, and sends only the rest.

## 7. Tailscale

With Tailscale connected on both, put them on different networks, for example B on a phone hotspot. Run `agentsend devices` on A, then send a file.

- [ ] B is online over `tailscale`, and the file arrives.

## 8. Restart

Restart B, log in, and run `agentsend devices` on A.

- [ ] B is online without starting anything by hand.

## Clean up

Delete `agentsend-test.bin` on both. To remove agentsend from B, run `agentsend receive --uninstall`, then `agentsend receive --stop`. To forget the pairing too, delete `%USERPROFILE%\.agentsend`.
