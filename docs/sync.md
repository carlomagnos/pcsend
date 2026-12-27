# Syncing in detail

`agentsend sync laptop`, run inside a project, updates the folder with the same name on the other PC. The folder is created if needed.

A repo with 10,000 files takes about 0.2 s when nothing changed, 0.4 s after an edit and 0.9 s after a commit, measured between two simulated PCs on one machine. After an edit to a large file, only the changed pieces travel.

## What a normal sync does

| File | Result on the other PC |
|---|---|
| New or changed here | Added or updated |
| Changed only there | Left alone and reported |
| Exists only there | Left alone and reported |
| Deleted there, unchanged here | Stays deleted and is reported |
| Changed on both PCs | Theirs stays. Yours is saved beside it, as `app.from-desktop.ts`. That copy stays on their PC until someone merges and deletes it |

If both PCs have new commits on the same branch, yours arrive as a separate branch, such as `agentsend/desktop/main`. The other PC's files are left alone until you merge.

## What `--overwrite` does

The other folder becomes an exact mirror, including branches, stashes and staged changes. Extra files are deleted. Ignored files and secrets are not touched.

If the other PC has work that is not on this one, you are warned first:

```console
> agentsend sync laptop --overwrite --dry-run
WARNING: laptop has work that is not on this PC. --overwrite would back it up, then remove it:
  1 commit
    3f2a91c04b Try new login (login-idea)
  1 branch
    login-idea
  1 uncommitted change
    notes.md (new file, never committed)
Dry run: nothing was changed on laptop (D:\projects\shop).
```

A real run prints the same warning, makes the backup and continues.

## Hand off work

```powershell
agentsend handoff laptop --note "Login works. Next: fix the logout test"
```

This writes a summary to `HANDOFF.md`, then runs a normal sync. The summary has the branch, latest commits, uncommitted changes and your note, so you or an agent can continue on the other PC. Each handoff replaces only its own marked section. The rest of the file stays as you wrote it.

Use `--note-file <file>` for longer notes, or `--note-file -` to read from standard input.

## Undo a sync

Run this **on the PC that was changed**:

```powershell
agentsend restore                         # list backups of the current folder
agentsend restore 20261226-184502-9c1e    # go back to before that sync
```

This brings back files, commits, branches, tags, stashes and staged changes. A restore is backed up too, so you can undo it. The last 10 backups of each folder are kept.

## Sync as you save

```powershell
agentsend sync laptop --watch
```

This keeps running and syncs shortly after every change, until you press Ctrl+C. If the other PC goes offline, it catches up later. To keep two PCs the same, run it on both.

## What is not synced

- Files covered by `.gitignore`, on either PC. This works in plain folders too, where common folders such as `node_modules` and `target` are also skipped.
- Untracked files that look like secrets: `.env`, `*.pem`, `*.key`, `id_ed25519` and similar. **If Git already tracks such a file, it does sync**, because it is part of the history. You get a notice.
- `.git/config` and Git hooks. A new repo gets its remote addresses, without passwords.
- Empty folders, links, submodules and nested repos.
- Renames that only change upper or lower case, in plain folders. `--overwrite` does sync them, and so do repos after `git mv`.

Like Git, agentsend treats a file as unchanged while its size and modified time stay the same.

Shallow clones, and linked worktrees as the folder to sync, are not supported yet. Git LFS files sync as working files, but older versions are not copied.
