# Test on two real PCs

The automated tests simulate two PCs on one machine. They cannot check discovery, the firewall, start at login, Tailscale or real network speed. This takes about 20 minutes.

**A** is the PC that sends, and **B** the one that receives. Run everything in PowerShell.

## 1. Copy the program

On A:

```powershell
cargo build --release
Get-FileHash target\release\agentsend.exe
```

Copy `agentsend.exe` to `C:\Tools\agentsend` on both PCs. On B, check that `Get-FileHash C:\Tools\agentsend\agentsend.exe` shows the same value. On both, for this window:

```powershell
$env:Path += ";C:\Tools\agentsend"
git --version
```

## 2. Firewall

On B:

```powershell
mkdir C:\agentsend-test -Force
agentsend receive --root C:\agentsend-test --install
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
agentsend pair --list
```

- [ ] A found B on its own.
- [ ] The list shows B online over `lan`.

## 4. Overwrite and restore

On A:

```powershell
mkdir C:\agentsend-a\demo -Force; cd C:\agentsend-a\demo
git init; "one" > a.txt; git add .
git -c user.name=Test -c user.email=test@example.com commit -m first
agentsend sync <B>
```

On B, make work that exists nowhere else:

```powershell
cd C:\agentsend-test\demo
git switch -c only-on-b; "idea" > idea.txt; git add .
git -c user.name=Test -c user.email=test@example.com commit -m idea
"loose" > loose.txt
```

On A:

```powershell
agentsend sync <B> --overwrite --dry-run
agentsend sync <B> --overwrite
```

- [ ] Both list the commit, the branch `only-on-b` and `loose.txt`.
- [ ] On B, `git branch` no longer shows `only-on-b`.

On B, run the restore command that A printed.

- [ ] `git log --oneline -1` shows `idea`, and `loose.txt` is back.

## 5. Sending files

On A, with any photo and folder:

```powershell
agentsend send <photo> <folder> <B>
agentsend send <photo> <B>
```

- [ ] Both are in `Downloads\agentsend` on B.
- [ ] The second command says B already has it.
- [ ] After `agentsend menu`, right-clicking a file and choosing **Send to** shows B, and the file arrives. `agentsend menu --remove` takes it out again.

## 6. Speed

On A:

```powershell
mkdir C:\agentsend-a\big -Force; cd C:\agentsend-a\big
$f = [IO.File]::Create("$PWD\big.bin"); $b = [byte[]]::new(64MB)
1..80 | % { [Random]::Shared.NextBytes($b); $f.Write($b) }; $f.Close()
agentsend sync <B>
```

Needs PowerShell 7. This sends 5 GB, so gigabit Ethernet needs at least 43 seconds. The first step hashes the file.

- [ ] It takes less than about 55 seconds. Time: ______
- [ ] A second sync takes a few seconds and sends almost nothing. Time: ______

Then sync a real project with many small files, and note the time: ______

## 7. Interruption

Delete `C:\agentsend-test\big` on B and `C:\agentsend-a\big\.agentsend` on A. Start the sync again and unplug B's network cable for a minute.

- [ ] A stops with a clear message, and `$LASTEXITCODE` is 8.
- [ ] `big.bin` is not in the folder on B.
- [ ] After plugging it back in, the same command finishes, and sends only the rest of the file.

## 8. Tailscale

With Tailscale connected on both, put them on different networks, for example B on a phone hotspot. On A:

```powershell
agentsend pair --list
agentsend sync <B>
```

- [ ] B is online over `tailscale`, and the sync works.

## 9. Restart

Restart B, log in, and run `agentsend pair --list` on A.

- [ ] B is online without starting anything by hand.

## Clean up

On B: `agentsend receive --uninstall`, then `agentsend receive --stop`. On both, delete the test folders. To forget the pairing too, delete `%USERPROFILE%\.agentsend`.
