# agentsend v1 design

agentsend sends files to another PC you own, and syncs folders and Git repos with it, over LAN or Tailscale. It is made to be driven by scripts and AI agents, so every command is non-interactive, prints JSON on request, and has clear exit codes.

## Scope

In v1: `send`, `devices`, `menu`, `pair`, `receive`, `sync`, `sync --overwrite`, `--dry-run`, `handoff`, `restore`, and JSON output, on 64-bit Windows.

Not in v1: two-way sync in one command, submodules, linked worktrees on the receiving PC, shallow or partial clones, empty folders, macOS and Linux.

## Approaches considered

| Option | Trade-off | Result |
|---|---|---|
| Git moves history, agentsend moves working files | Branches, stashes and uncommitted work arrive safely. Both PCs need Git. | **Chosen** |
| Copy `.git` like any folder | Simple, but corrupts the repo when both PCs have new commits. | Rejected |
| Git only | Uncommitted work would need temporary commits. | Rejected |

TCP with TLS 1.3 was chosen over QUIC because it uses less CPU on a fast LAN.

## Sending

`send` needs no project and no Git. Each file or folder is one item:

1. The sender lists it. If nothing there has that name yet, small files are sent while the rest is still being read. Otherwise it hashes everything first, to send only what is missing. Git folders and links are left out, and so are secrets inside folders.
2. If the inbox has an identical item, under any number, nothing is sent. Files with the right content in an older version are copied instead of sent. For a changed large file, only the changed pieces travel.
3. Everything arrives in a hidden folder inside the inbox and is verified there. The finished item is then moved into the inbox at once, so nothing half-finished is ever visible.
4. A taken name gets the next free number. The move fails if the name exists, so nothing can be replaced.

## Rules

### Sync, file by file

"Last" is the content both PCs had after the previous sync between them.

| Situation | Result |
|---|---|
| Only here | Added there |
| Only there | Kept and reported |
| Same content | Nothing |
| Changed only here | Replaced there, old version backed up |
| Changed only there | Kept and reported |
| Changed on both, or differs with no history to explain it | Theirs is kept. Ours is saved beside it as `name.from-<pc>.ext` |

In a repo, commits also explain a difference. If the other PC's file is committed and unmodified, and its commit is already part of our history, our version is newer.

### Sync, Git history

- Missing branches, tags and stashes are added.
- A branch that is behind is moved forward.
- If both PCs have new commits on a branch, ours arrives as `agentsend/<pc>/<branch>`. If that is the current branch, the other PC's working files are left alone.
- If the other PC's current commit is part of ours, it follows our current branch, commit and staged changes.

### Handoff

`handoff` updates a marked section in `HANDOFF.md`, then runs a normal sync. It never touches text outside its markers, and refuses if they are damaged or if the file is ignored. If the state is the same as last time, the file does not change. If the sync fails before reaching the other PC, the file is put back.

### Overwrite

The other folder becomes an exact mirror: files, branches, tags, stashes, current branch and staged changes. Before that:

1. Work that exists only on the other PC is listed as `at_risk`: commits, branches, stashes and uncommitted changes. This is shown by `--dry-run`, and printed before a real run changes anything.
2. All new data is received and verified.
3. Everything that will be replaced or deleted is backed up.

### Never touched

- Files ignored on either PC
- Untracked files whose names look like secrets, such as `.env` or private keys
- `.git/config` and `.git/hooks`, which can run commands or hold passwords
- Anything outside `<root>\<folder name>` on the receiving PC, apart from agentsend's own settings

Files already tracked by Git do sync even if they look like secrets, with a warning, because they are part of the history.

### Backup and restore

- A backup is made whenever a sync replaces or deletes something, in either mode.
- It lives in `.git/agentsend/backups/<id>` in a repo, or `.agentsend/backups/<id>` in a plain folder. The last 10 are kept.
- Old commits, stashes and staged content are held by refs under `refs/agentsend/backup/<id>/`, so `git gc` cannot remove them.
- `restore <id>` puts back files, branches, tags, stashes, current branch and staged changes. It backs up the current state first, so a restore can be undone.
- If a sync fails or the PC loses power while applying changes, the backup is used to roll back.

## Connection

- Each PC has its own key, protected with Windows DPAPI. Both sides must present a key saved while pairing.
- Pairing uses a 6-digit code that works once, for 2 minutes and 3 attempts. SPAKE2 turns it into a shared secret tied to the TLS session, so the code cannot be guessed offline or intercepted.
- Order: saved LAN addresses, then mDNS discovery, then Tailscale.
- Only private, link-local and Tailscale addresses are accepted.

## Transfer

1. The sender lists and hashes its files with BLAKE3. Hashes are remembered, and reused while a file's size and time stay the same.
2. Both PCs split their file list into 256 parts and compare a digest of each. Only parts that differ are sent. The receiver answers with a plan.
3. Only missing content is sent, compressed when that helps. Small files travel in batches. Content the receiver already has under another name is copied locally.
   For a newer version of a file over 1 MB, the receiver first describes the pieces of its old version. Both versions are cut where their content says so, so an insertion only changes the pieces around it. Only pieces the receiver lacks are sent.
4. Files are staged and verified. An interrupted sync keeps finished files, so the next run continues from there. A file over 1 MB that was cut off continues from where it stopped, and its whole content is verified at the end.
5. If anything changed on either PC in the meantime, nothing is applied.

## Speed

Starting Git and opening files are the slow parts on Windows, so a sync avoids both:

- **Listing.** Reading a folder returns the size and time of every file in it at once. If those and Git's own files are the same as last time, Git's last answer still holds.
- **Edits and commits.** `quick.rs` works out the new state itself for ordinary edits, deletions, commits and branch changes. It asks Git about new files, and leaves anything unusual to Git: staged changes, filters, Windows line endings in changed files, conflicts, hidden index flags, or a changed ignore rule.
- **First sync.** File contents are sent once. The receiver builds Git's objects and index from them, Git verifies the objects, and Git checks that the history is complete. A new folder is prepared next to its final place and moved in as whole folders.
- **Head start.** The receiver looks at its folder while the sender still reads its own.

None of this decides what is safe to replace. Just before applying, both PCs check again that nothing changed. In test builds, every answer from `quick.rs` is compared with real Git (`AGENTSEND_TEST_COMPARE`), and `tests/speed.rs` runs it through 30 kinds of change.

## Undoing and conflicts

- After a restore, that sync no longer counts as something both PCs agreed on. If the undone version is synced back, the other PC's newer work is kept as a conflict instead of being replaced.
- Undoing a sync that saved a conflict copy opens the conflict again.
- A name that only changes upper or lower case follows Git's staged files in a repo. In a plain folder nothing says which name is newer, so only `--overwrite` changes it.

## Random test

`tests/random.rs` edits, renames, commits, merges and syncs at random on two simulated PCs. After every sync it checks, among other things, that:

- no content or commit disappears from the other PC unless the sending PC had it or a mirror was asked for
- ignored files and secrets stay where they are
- everything that did not arrive is mentioned
- a dry run changes nothing and predicts the real run
- a restore brings back exactly what was there

A failure prints its seed and every step, and can be repeated with `AGENTSEND_TEST_SEED`.

## Module map

| File | Responsibility |
|---|---|
| `cli.rs`, `main.rs` | Arguments, output, exit codes |
| `config.rs` | Settings, identity, paired PCs |
| `tls.rs`, `net.rs` | Encryption, finding and connecting to a PC |
| `pair.rs` | Pairing |
| `proto.rs` | Messages |
| `scan.rs`, `paths.rs` | Listing, ignore and secret rules, safe paths |
| `git.rs` | Every call to Git |
| `send.rs` | Sending, and the inbox |
| `menu.rs` | The Send to menu in Explorer |
| `watch.rs` | Waits for changes, for `--watch` |
| `delta.rs` | Finds the changed pieces of large files |
| `quick.rs` | Notices changes without starting Git |
| `gitfiles.rs` | Reads and writes Git's own files |
| `plan.rs` | The rules above, as pure functions |
| `client.rs`, `server.rs` | The two sides of a sync |
| `handoff.rs` | The section in `HANDOFF.md` |
| `apply.rs` | Backup, apply, rollback, restore |
| `service.rs` | Background receiver, firewall, start at login |

## Build plan

1. Paths, plan rules and secret names, with unit tests
2. Identity, TLS and pairing: right, wrong and expired codes, unpaired PCs refused
3. Folder sync: every row of the table, ignored files, secrets, interrupted transfers
4. Repo sync: branches, stashes, staged changes, diverged history
5. Overwrite: `at_risk`, backup, rollback and restore, including branches after `git gc`
6. README, license, CI, release build, two-PC test steps
7. Secret scan, then a private GitHub repo
