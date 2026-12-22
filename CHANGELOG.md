# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.18.0-beta] - 2026-12-22
> Commits: `05ced91`, `afca440`, `2244058`, `ecc7dd3`, `edb8da7`

### Space
- **Refine**: While btrfs is still freeing deleted snapshots, `snapg space` shows that space in its own row, "sendo liberado", with the number of subvolumes left, and says under the disk line how much free space there will be at the end. It used to be added to "metadados", so right after a big cleanup the space looked lost. The free space is also measured after the disk reading, not before it.
- **Refine**: Enter in `snapg space` now asks right away whether to delete what is recommended, with the total and one row per kind, starting on "Não". It used to open the full list with everything already marked, and only then a review. "Ver a lista" opens that list with the recommendation marked, and `e` in the report opens it with nothing marked, to choose item by item.
- **Feature**: `snapg space` lists and deletes the Snapper snapshots that snapgroup did not make, in "Outros do Snapper": each snap-pac pre/post pair as one item, and the loose ones, with their folder and date (`s` marks them all). They were only a total before, under "outros snapshots". A snapshot that is mounted, set for the next boot, or on another disk is left out. One that Snapper's own cleanup removes in the meantime does not stop the deletion.
- **Feature**: The recommendation now includes what snap-pac left more than 30 days ago, when none of its hooks run anymore and `pacman.log` shows that it made them, and "não fixos" from `snapg save` older than 30 days, always keeping the newest one. Loose Snapper snapshots, and the ones snap-pac marked `important=yes`, are listed but never recommended. A line under it tells how many fixed checkpoints are older than 30 days and how much more they would free; they are never marked for you.
- **Fix**: What fixed checkpoints share with Snapper's own snapshots now counts as "fixos", since it only leaves when the fixed ones do. It showed under the other snapshots, which looked much bigger than what deleting them would free.

## [0.17.0-beta] - 2026-12-22
> Commits: `3713dd8`, `f8f54a2`, `9f7881c`, `150294a`, `0e1099c`, `579e412`, `47a68d6`

### Space
- **Feature**: `snapg space` shows where the disk went and what to delete first. One bar covers the whole disk, split into the current system, the trash, orphan backups, "não fixos", "fixos", other snapshots (the Regret and Snapper's own) and btrfs metadata, each with its size and count, and the total held by snapshots. "Maiores" lists the five checkpoints or backups that free the most when deleted alone. Blocks shared between snapshots are counted once: each kind shows what it frees after the ones above it, so the rows add up to the disk. On a disk the exact reading does not support (RAID, several devices), it still shows the free space, says why the split is missing, and gives the recommendation with counts instead of sizes. A checkpoint or backup that cannot be read is named and left out, instead of ending the command.
- **Feature**: `snapg space` recommends what to delete, with the total it frees and the reason for each kind: everything in the trash, orphan backups older than 30 days, and "não fixos" beyond the 5 newest from `snapg save` and the 5 newest from pacman, counted apart so a burst of installs does not push your saves out. Fixed checkpoints outside the trash, the Regret, backups whose name has no `YYYY-MM-DD` date and mounted snapshots are never recommended. Fixed ones already in the trash are recommended with it, counted in the reason and tagged `fixo` in the list, which also shows the days left before the automatic purge. Enter opens the list with the trash, orphan backups and checkpoints together and the recommendation already marked (`r` marks it again, `l` the trash); fixed ones show unmarked. What you confirm is deleted for good, not moved to the trash, and the confirmation starts on "Não". Deletion stops at the first failure and ends with what left and the space measured. The disk is read again when subvolumes change during the reading or the report stays open for over a minute. Outside a terminal it only prints. Booted from a snapshot, it recommends and deletes nothing: Snapper does not see the root checkpoints from there, and deleting would leave half of each one.

### Delete and trash
- **Fix**: Booted from a snapshot, `snapg delete` and `snapg trash` refuse and ask for a reboot into the normal system, and the cleanups that run on their own (retention and the purge of expired trash, in `save`, `delete` and the pacman hook) wait for the next run there. Snapper does not see the root checkpoints from a snapshot boot, so deleting removed only the `/home` and `/root` part of each one, and the checkpoint could no longer restore the whole system. Where `/.snapshots` is its own mounted subvolume, Snapper sees them all and nothing is refused.
- **Fix**: `snapg trash` now handles a restore still waiting for the reboot as `snapg delete` does, offering to finish or cancel it, and `snapg space` points to `snapg doctor`.
- **Refine**: The space a selection frees shows about 1 s sooner in `snapg delete` and `snapg trash` (7.1 s to 6.2 s on a disk with 493 subvolumes): the same exact reading, with a cheaper sum.
- **Fix**: With the root written as `subvol=@/` in the fstab, the orphan backups of `/` were missing from the list. The slash at the end no longer counts.

## [0.16.0-beta] - 2026-11-21
> Commits: `6b697a7`, `00713fa`, `b609bca`, `90853d8`, `f141181`

### Restore
- **Refine**: Tab in the restore picker cycles through `Todos · Fixos · Saves · Pacman` instead of `Todos · Manuais · Pacman`, and each checkpoint shows under exactly one of the three. Fixos are the checkpoints outside retention (a chosen name, renamed, or saved from the Regret), from any origin, which only `snapg delete` removes; Saves are the ones `snapg save` took with the default name, which retention sends to the trash, plus the Regret not yet kept, which the next restore replaces (a kept Regret is fixed and shows under Fixos); Pacman are the ones the hook took with the default name, and a renamed one moves to Fixos. "Manuais" mixed checkpoints that stay with ones that rotate out, and the pacman ones no longer crowd the few saves out of view. The filter line and Tab show whenever a filter would leave something out, no longer only when there are pacman checkpoints, a starting filter that would show nothing opens on Todos, and an empty filter is left out of the line and skipped by Tab. `RESTORE_FILTER` takes `todos`, `fixos`, `saves` or `pacman`; the old `manuais` still works and opens on Todos, since Fixos would hide the Regret it used to show.

### Delete and setup
- **Refine**: Checkpoints with the default name are called "não fixos" instead of "automáticos", which read like checkpoints taken on a schedule: `n não fixos` marks them in `snapg delete` (the key was `a`), the freed space reads "… GiB não fixos", the `save` retention line says "não fixos mantidos", and `snapg setup` names the two retention settings "Não fixos do save" (`KEEP_GROUPS`) and "Não fixos do pacman" (`KEEP_PACMAN`).

## [0.15.0-beta] - 2026-11-20
> Commits: `cb7f5ca`, `12e095b`, `a5a920a`, `6cbf8ab`, `407a508`

### Restore
- **Feature**: Before snapg reboots, or tells you to reboot by hand, and after `snapg doctor` syncs this system's `/boot`, it checks `/boot` against the root that will actually boot (the `subvol=` of this filesystem's Limine entry, preferring the one the fstab also names), not only against the root the sync wrote for: kernel and modules (with the `/boot` kernel version read from the `vmlinuz` itself), `limine.conf` hashes, and that root's own fstab. Anything that would fail the next boot blocks the reboot with the reason and the fix, and snapg exits with status 1; a referenced file that is missing from another entry only warns. Whenever the check blocks, the screen says the restore is applied and pending, and not to reboot yet. A backup left behind by a sync that passed verification does not block. It holds the Limine mutex and applies only with `/boot` on FAT32, which it checks before locking or mounting anything. It covers the June incident, where a doctor run from a rescue snapshot synced `/boot` to the rescue kernel while `@` had another.
- **Feature**: While the `/boot` sync rewrites files (copy, `mkinitcpio`, hashes, verify), Ctrl-C, kill and a closed terminal are deferred instead of killing snapg halfway: a notice says the Ctrl-C takes effect once `/boot` is ready, and the signal is delivered at the next safe point, after snapg has reported the result and armed the cleanup, before any question or reboot. Every command snapg starts inside that window (`mkinitcpio`, `b2sum`, `findmnt`, `btrfs`) runs in its own process group with stdin from `/dev/null`, so the terminal's Ctrl-C cannot reach it. Cancelling a pending restore keeps one window over the sync and the subvolume swap, so the signal never lands between them, and the swap's own signal shield keeps it instead of dropping it. A logind block inhibitor holds shutdown, reboot, suspend, lid and power key for the same window.

### Pacman checkpoints
- **Refine**: The hook lines start at column 0, under pacman's own hook line: `SnapGroup Antes de paru -Syu · …`, `SnapGroup 4 arquivos do limine.conf, hashes ok`. They sat 6 columns in, which only matched pacman's counter while it had one digit (`(1/3) `), so after a transaction with 10 or more hooks (`(18/18) `) they ran 2 columns short. A result no longer carries the green `✓`: only warnings (`!`) and errors (`✗`) get a mark, and the boot line drops "boot conferido", which repeated the hook's own description.

## [0.14.0-beta] - 2026-11-18
> Commits: `eeb7c7b`, `43a3fc8`, `0748100`, `937608f`, `3ab9301`, `3de03d8`, `f353940`, `0e5c348`

### Setup
- **Feature**: `snapg setup` gathers every setting in one screen: who takes the pacman checkpoints (the same switch as `snapg pacman on/off`), `KEEP_GROUPS`, `KEEP_PACMAN`, `TRASH_PRUNE_DAYS` and `RESTORE_FILTER`. ←/→ walks common values, Enter types another, and each change is written at once; the help for the item under the cursor and where it is stored sit below the list, and leaving prints what changed. `/etc/snapgroup.conf` keeps its comments: only the key's line is replaced, or the key is appended.

### Pacman checkpoints
- **Feature**: After a transaction that touched the kernel, initramfs, microcode or Limine, `zz-snapgroup-boot.hook` runs last and checks every hash in `limine.conf` against the files in `/boot`, the same check `snapg doctor` makes, and every file it points to. A mismatch or a missing file, either of which makes Limine refuse the entry at the next boot, prints the file and points to `snapg doctor` before the reboot. Its triggers are those of every hook that rewrites `/boot` (mkinitcpio install/remove, Limine deploy and kernel cleanup). It only reads, never aborts, waits for the Limine mutex (and says the boot went unchecked when that times out), stays silent without Limine, and runs whether `snapg pacman` is on or off.
- **Refine**: The hook output sits under pacman's own hook line: `SnapGroup ✓ Antes de paru -Syu · / /home /root · #id` and, below it, the retention line, in 2 lines instead of 6. The next transaction of the same run reads `SnapGroup ✓ já salvo em #id`, and warnings and errors (snap-pac still on, a pending restore, another snapg holding the lock, the pending-check abort) use the same place with a yellow `!`.
- **Fix**: The `/boot` sync after a restore takes the Limine mutex at `/run/lock/boot-partition.lock`, where limine-snapper-sync 1.32 keeps it. snapg locked `/tmp/limine-global.lock`, which nothing opens anymore, so it did not serialize with mkinitcpio, limine-entry-tool or the snapshot watcher.
- **Fix**: A `cachy-update` (or `arch-update`) run is one checkpoint, `Antes de cachy-update`. It runs `pacman -Syu` and then `paru -Syu`, and the first transaction had no helper above it, so each run left two checkpoints. The hook now takes the outermost helper in the process chain, so the paru that cachy-update starts joins its session instead of opening one.

### Restore
- **Feature**: The restore picker shows, below the list, what the checkpoint under the cursor changed, one line per origin (`Repositório 43`, `AUR 2`): boot packages with their versions first, packages sharing a version change as `name +N`, and `+N` for what does not fit. The summary comes from `pacman.log`, read once per restore, and its space stays fixed while the cursor moves.
- **Feature**: The `d` list in the restore preview splits "Repositório" from "Compilados" (unsigned packages, which is what makepkg builds), each with its own column widths, so a long AUR version no longer widens the rest. Packages sharing a version change take one line with the other names wrapped below, and only the part of the version that changes stands out. A section that continues on the next page repeats its title and column header, a group splits across pages only when it is taller than one, and lines are cut at the terminal width so they never wrap.

## [0.13.0-beta] - 2026-11-13
> Commits: `cdb8d5f`, `51704ec`, `f8691af`, `a353df4`, `7b2d0bf`, `729983d`, `12fc477`, `9cafc3e`, `d77e9f4`, `f15bb4d`, `a79d2d9`, `ce9054d`, `d0fc659`, `46b4f36`

### Pacman checkpoints
- **Feature**: `snapg pacman on` makes snapg take one grouped checkpoint (every Snapper config under one id) before pacman transactions, in place of snap-pac's per-config pre/post pairs, which Snapper prunes per config and snapg cannot restore together. `off` switches back and `snapg pacman` shows which one is active. Both packages stay installed: the switch masks the other side's hooks with `/dev/null` overrides in `/etc/pacman.d/hooks`. Installing changes nothing until `on`, upgrading keeps the choice, and removing snapgroup hands the checkpoints back to snap-pac.
- **Feature**: A paru, yay or `makepkg -si` run (paru does a `-Syu` plus one `-U` per AUR package) is a single checkpoint; a plain `pacman` transaction gets one each. Names say what comes after the snapshot: `Antes de paru -Syu`, `Antes de pacman -U openai-codex-bin`, `Antes de makepkg -si (snapgroup)`.
- **Feature**: `KEEP_PACMAN` (default 20, not unlimited, since the hook runs unattended) is a retention queue of its own, separate from `KEEP_GROUPS`: a burst of transactions no longer pushes manual automatic checkpoints out. The excess goes to the trash like any cleanup; renaming pins a checkpoint. Pacman checkpoints never drop the Regret.
- **Feature**: The hook output opens with the SnapGroup brand and version, in color when pacman itself shows color. The hook never aborts a transaction: it backs off when a snap-pac hook is still active, skips with a warning during a pending restore, and waits up to 10 s for another snapg before giving up with the reason.

### Log / Restore
- **Feature**: `snapg log` shows what each pacman checkpoint's transactions did, read from `pacman.log` (it lives in `@log` and survives restores): versions before and after, boot packages first, `.pacnew`/`.pacsave` files and interrupted or aborted transactions, in "Repositório" and "Compilados (AUR)" blocks.
- **Feature**: The restore shows a preview between the picker and the member selection, comparing the package database inside the root snapshot with the live one. It lists how many packages change, the boot packages grouped by version change, a warning when snapgroup itself would go back or away, and `d` for the full list. It works for any checkpoint with the root, older ones included, and stays exact after other restores.
- **Feature**: The list, restore, rename, delete and trash screens show an Origem column (`pacman ↑14` / `manual`) when pacman checkpoints exist. It drops out before the name would fall under 10 characters, so 80 columns keep the old layout.
- **Feature**: The restore picker filters by origin with Tab (Todos · Manuais · Pacman) while keeping one list by date; `RESTORE_FILTER` in `/etc/snapgroup.conf` sets the filter it opens with.

## [0.12.0-beta] - 2026-11-13
> Commits: `d543f5f`, `6a15c67`, `786aff2`, `4226311`, `82f5ff9`, `3e2df3a`, `43b200b`, `e04cd20`, `9b75447`, `cb83cf1`, `52a8176`, `20e9fa3`, `c9a0558`, `2b61ede`, `ff05b99`

### Retention
- **Feature**: `KEEP_GROUPS` counts and trashes only automatic checkpoints (saved with the default name). Checkpoints with a typed name, renamed ones and kept Regrets are pinned and never leave on their own.

### Delete / Trash
- **Feature**: `snapg delete` lists and deletes orphan backup subvolumes (`<base>_backup_<label>`, mostly left by `limine-snapper-restore`), grouped per restore, alongside checkpoints in one screen.
- **Feature**: The delete screen shows the exact space the selection frees, read from btrfs metadata and split by kind (backups now, automatic and pinned checkpoints at purge), with `o`/`a`/`f`/`t` selection shortcuts.
- **Feature**: Every permanent deletion ends with one "Espaço" report measured with statvfs after btrfs commits: expired-trash purge, the Regret dropped by `save`, orphans, `--purge`, `-y` and trash "Apagar de vez". The wait is capped at 20 s and skipped without a terminal.
- **Feature**: Trash lists reuse the delete screen: live space estimate for "Apagar de vez" (hidden Regret copies included), `a`/`f`/`v`/`t` shortcuts and the Purga column. Moving checkpoints to the trash notes what they free when purged.
- **Fix**: The freed space is compared with the data part of the prediction (metadata stays reserved by btrfs) and read only after the transaction commits.

### TUI
- **Refine**: Results close each action with a section title (Salvo, Apagado, Lixeira, Espaço, Retenção, Restaurado, …) aligned with the spinner; warnings and errors keep `!`/`✗` on stderr with stderr's color detection.
- **Fix**: The "NÃO REINICIE" warning, the manual-reboot instruction and the archived subvolume names stay prominent, and restore results print after the FAT32 boot-sync panel so it no longer wipes them.

## [0.11.0-beta] - 2026-11-12
> Commits: `11b6699`, `d10bff5`, `c7a7794`, `25f0430`, `61fc2ae`, `eab7e29`, `1afb9d1`, `1126ca5`, `fc51d69`, `4e6ecfe`, `e148f73`, `c69c03e`, `0d26dd2`, `82f95eb`, `cf02b09`

### Restore
- **Fix**: Nested subvolumes (e.g. `.snapshots`, `var/lib/machines`) now follow the active subvolume across the rollback swap and its reversals. An occupied destination is moved aside to `<name>.snapg-displaced` instead of blocking the restore, and backups are deleted together with empty nested children recreated inside them; a nested subvolume holding data is never deleted.
- **Fix**: `SIGINT`/`SIGTERM`/`SIGHUP`/`SIGQUIT` are ignored while subvolumes are being swapped, and an interrupted `snapg` unmounts the btrfs top-level instead of leaving it mounted.
- **Fix**: `save` creates the new checkpoint before dropping the Regret, rolls back half-created groups and never reuses a group id.
- **Security**: snapg mountpoints under `/run/snapgroup` are private (`0700`) and mounted `nosuid,nodev`; `PATH` is pinned to system directories.

### Boot / Recovery
- **Fix**: Limine scanning only considers `protocol: linux` entries; `limine.conf` is found outside the partition root; microcode and fallback modules are preserved, and fallback initramfs images are regenerated without `autodetect`.
- **Fix**: Root restores are refused on UKI setups, detected by the PE `.linux` section instead of by file name; `vmlinuz` and the boot backup are written atomically.

### Packaging
- **Feature**: A pacman hook (`00-snapgroup-pending.hook`) blocks kernel and initramfs transactions while a root restore awaits reboot.
- **Fix**: Dependencies now declare what snapg actually runs (`systemd`, `sudo`; `mkinitcpio` optional; `fzf` dropped).

### TUI
- **Fix**: The app header stays on screen through the restore execution phase, and picker column headers stay visible when the list paginates.

## [0.10.1-beta] - 2026-08-16
> Commits: `33a4f8f`

### Boot / Recovery
- **Refactor**: Replace recursive boot directory traversal with deterministic, configuration-driven discovery across Limine, BLS/machine-id (`/boot/<machine-id>/<kernel_name>/`), UKI and Flat Arch layouts, eliminating recursive I/O in the EFI partition.
- **Fix**: Isolate foreign OS boot entries (such as Windows `protocol: efi`) from kernel discovery and prevent hash injection into chainloader entries in `limine.conf`.

## [0.10.0-beta] - 2026-08-14
> Commits: `247912c`

### Boot / Recovery
- **Feature**: Full support for directory-based BLS layouts (`/boot/<machine-id>/<kernel_name>/vmlinuz`), Limine bootloader configs and UKI images (`.efi`), eliminating the FAT32 rollback desync failure on CachyOS and modern Limine setups.
- **Fix**: Kernel discovery is now robust against un-hyphenated kernel artifacts and dynamically parses active boot entries from `/boot/limine.conf` while skipping snapshot history sub-entries.

## [0.9.0-beta] - 2026-07-10
> Commits: `0ecc053`, `f85eff0`, `c4b42ad`

### TUI
- **Feature**: Checkpoint pickers now share kernel-aware rows across restore, rename, delete and trash. Delete and permanent trash purge also share the same paginated review, keeping irreversible actions consistent and showing the kernel before confirmation.
- **Refine**: Tabular checkpoint pickers now render aligned column headers instead of repeating field labels in every row. The trash picker keeps only the decision-relevant name, kernel, date and purge deadline; member count and ID remain available in the irreversible review. On narrow terminals, the name column yields space first so kernel, date and action metadata remain visible.

## [0.8.0-beta] - 2026-06-17
> Commits: `b29a1ab`

### Restore / TUI
- **Feature**: Selecting the Regret in `snapg restore` now asks whether to restore it or keep it as a normal checkpoint. Keeping it creates grouped Snapper snapshots from the `_snapg_regret` subvolumes, preserves the Regret, and records the Regret origin date in userdata so the UI shows the point being saved instead of the time the copy was made. While that Regret remains active, `list` and `restore` show `Regret guardado` and hide the duplicate checkpoint entry.
- **Refine**: Keeping a Regret reuses an equivalent checkpoint from the trash instead of creating another copy, and the trash groups/purges equivalent saved-Regret entries by origin date to avoid repeated identical rows and redundant disk usage.
- **Refine**: Automatic checkpoint names are now human-readable (`Checkpoint YYYY-MM-DD HH:MM` and `Regret YYYY-MM-DD HH:MM`) instead of epoch-based command echoes.
- **Refine**: The post-save confirmation line is no longer indented, matching the flush-left alignment of the other command results.

## [0.7.0-beta] - 2026-06-14
> Commits: `84138b2`, `c787fea`, `a0cc337`, `65d37e8`, `85bea69`

### Commands
- **Feature**: Group-aware automatic cleanup. With `KEEP_GROUPS=N` in `/etc/snapgroup.conf`, `snapg save` moves groups beyond the N newest to the trash; the default `0` keeps the previous unlimited behavior. Cleanup is group-aware on purpose — Snapper's own per-config retention would prune one subvolume's snapshot and leave its group half-broken.
- **Feature**: Recoverable trash pipeline. `snapg delete` now moves checkpoints to a trash (one review screen, no redundant "delete all" confirmation) instead of deleting outright; `snapg delete --purge` still deletes permanently. Trashed groups are hidden from `list`, `restore` and `rename`.
- **Feature**: New `snapg trash` to manage the trash — list trashed groups with a "purge in ~Nd" countdown, restore them to the live pool, or delete them permanently (the only confirmed action on that screen).
- **Feature**: Expired groups are purged automatically after `TRASH_PRUNE_DAYS` (default 15), piggybacking on `save`/`delete` without a new timer or daemon. The Regret is never touched — it is a renamed subvolume, not a Snapper snapshot.

### Config / Packaging
- **Feature**: New `/etc/snapgroup.conf` (`KEEP_GROUPS`, `TRASH_PRUNE_DAYS`), a shell-like file installed as a pacman backup so edits survive upgrades. Invalid or negative values fall back to the default; values above ten years are clamped, keeping the purge cutoff free of integer overflow.

## [0.6.0-beta] - 2026-06-12
> Commits: `fd686fa`, `9c2fbe2`, `14df553`, `960ab73`, `355ab4d`, `b0bfe17`, `32055ae`, `7b75ed2`, `e93d5ac`, `47b0dad`, `f59641c`, `e8160cc`, `16017c4`, `f0e6eb1`, `412dee8`, `084eb9b`, `6aafcda`

### Boot / Recovery
- **Fix**: Validate the BLAKE2B hashes recorded in `limine.conf` as part of the "boot ready" check. A vmlinuz byte-match alone could declare a `/boot` bootable that Limine would refuse at the bootloader stage after an interrupted sync.
- **Fix**: Always regenerate the initramfs on FAT32 restores. A DKMS driver update without a kernel change (e.g. nvidia) altered the initramfs while vmlinuz and hashes still matched, so the sync gate skipped regeneration and booted an initramfs incompatible with the restored root.
- **Fix**: Never offer a direct reboot for a pending restore on FAT32 `/boot`; the gate always resyncs first, covering interrupted syncs and `pacman`/DKMS drift while pending.
- **Fix**: Serialize `/boot` writes with the limine ecosystem's global mutex (`flock` on `/tmp/limine-global.lock`, 30s deadline), closing the race against pacman/mkinitcpio hooks.
- **Fix**: Doctor recovery no longer overwrites the legitimate Regret: the replaced state becomes a discard and the previous Regret is preserved.
- **Fix**: The rescue scan reads snapshot groups directly from the Btrfs top-level and only offers complete groups, instead of trusting a Snapper view that is blind during a rescue boot.

### Restore / Pending
- **Feature**: Pending restores are resolved through a gate shared by `restore`, `delete`, `save` and `rename`: finish (reboot, syncing `/boot` when needed) or cancel (return to the system still in use). Pending state is derived from the live mount, and the prompts preview destination subvol, expected kernel and what happens to `/boot`.
- **Fix**: Cancelling an interrupted Regret undo no longer deletes the Regret: the undo uses a dedicated `_snapg_undo_*` marker and cancel swaps everything back without deleting.
- **Fix**: Cancel syncs `/boot` before swapping subvols and gate reboots arm the boot cleanup, so an interruption can no longer leave a desynced `/boot` (or an orphaned subvol) invisible to the gate.

### Commands
- **Feature**: New `snapg rename` to edit a checkpoint's description across all members, interactively or via `snapg rename <id> [name...]`, with rollback on partial failure.
- **Feature**: `snapg save` without a name opens a small wizard showing members and kernel, with the auto-generated name as an accept-on-Enter placeholder. Non-TTY callers keep the silent auto-name.

### TUI
- **Refine**: Prompts run in the alternate screen and results append inline, app-wide — the terminal reads as a command/result transcript (doctor reports included). Esc hints now match where Esc actually goes, and the save confirmation uses the same mountpoint badges as `list`.

## [0.5.0-beta] - 2026-06-04
> Commits: `bb8208e`, `9461dfa`, `75ae17a`, `cb25b05`, `2939975`, `5a66b57`, `175fb1d`, `862d98a`, `5f65c69`, `9dec3ee`

### Boot / Recovery
- **Feature**: Add an assisted rescue flow in `snapg doctor` for interrupted `/boot` syncs and rescue boots, including target-root detection, backup discovery, kernel-aware choices, and a scoped root-only restore path.
- **Feature**: Stream restore execution output in-place so long `/boot` backup and `mkinitcpio` operations show live progress instead of leaving the TUI apparently frozen.
- **Fix**: Detect leftover `/boot` backups and unmounted FAT32 boot partitions instead of reporting a false all-clear after interrupted recovery work.
- **Fix**: Gate doctor sync with the same short-circuit/lock rules as restore so recovery actions do not rewrite `/boot` unnecessarily or race another mutating `snapg` command.

### Restore / TUI
- **Feature**: Refresh the restore, doctor, and delete screens with a consistent branded layout, bounded checkpoint summaries, clearer confirmation prompts, and paginated delete confirmation for large checkpoint sets.
- **Refine**: Warn about FAT32 `/boot` only when the selected restore changes kernel artifacts, keeping same-kernel restores quiet and fast.

## [0.4.0-beta] - 2026-06-01
> Commits: `c7d2d73`, `97b7072`, `d883c41`

### Restore / TUI
- **Feature**: Rework `snapg restore` into a staged flow: choose a checkpoint or Regret, select the members to restore, review a summary, then continue, go back, or abort. Checkpoint and Regret restores now support partial member selection while keeping rollback/asides scoped to the selected members.
- **Feature**: Unify the interactive UI across `list`/`save`/`delete`/`restore`/`doctor`: arrow-key navigation everywhere with Esc to step back, a consistent tree layout (branch connectors, dot separators, arrows), colored status glyphs, screen-clearing between steps, and minute-precision timestamps.

## [0.3.0-beta] - 2026-05-31
> Commits: `5301695`, `ddb79e9`, `09fd379`

### Boot / Recovery
- **Feature**: Add `snapg doctor` as an assisted boot diagnosis flow. It checks whether `/boot` matches the target root, reports when no action is needed, and can apply the existing FAT32 boot sync after confirmation.
- **Fix**: Harden `/boot` scanning so symlinks are ignored and only real files/directories are considered as boot artifacts.
- **Fix**: Treat non-zero `systemctl reboot -i` exits as restore errors instead of reporting success after a rejected reboot request.
- **Fix**: Make `boot-clean` use the global non-blocking lock and skip cleanly on contention, leaving the systemd unit armed for the next boot instead of mutating subvolumes concurrently with another `snapg` command.

## [0.2.1-beta] - 2026-05-29
> Commits: `ef0c2ad`, `76c9cee`, `00ba8b8`

### Restore / Rollback
- **Fix**: Preflight a single-filesystem invariant — `save` and `restore` abort if any Snapper config lives on a different BTRFS, before mounting or deleting anything (the tool mounts only `/`'s top-level and operates by relative subvolume path).
- **Fix**: Preserve the previous "Regret" instead of deleting it up front — it is moved aside before the rollback, restored if the failure leaves the live system in a known-clean state, preserved (with per-config path) on an ambiguous state, and discarded only on success. Closes the window where a prep-phase failure destroyed the regret with nothing in return.
- **Fix**: Global exclusive lock (`flock` on `/run/snapgroup.lock`) around `save`/`restore`/`delete` — prevents two instances from colliding on the fixed subvolume names and the `/run/snapgroup/{uuid}` mount.

## [0.2.0-beta] - 2026-05-28
> Commits: `22e5451`, `e1bd095`, `8ee0bcd`, `2c579bc`, `96c065c`, `992e04e`, `4af27c3`, `6155353`, `6ab7e34`

### Restore / Rollback
- **Feature**: Restore-highlander — grouped restore of subvolumes (root + home + ...) to a single coherent point, selectable via a TUI. `undo`/`redo` act on the whole group.
- **Feature**: "Regret" (pre-restore state) is preserved and restorable; a new `save` discards it (Highlander semantics — only one exists at a time).
- **Fix**: Fix a TUI line-wrapping bug and remove the multi-select that caused inconsistent selections.

### Boot (FAT32 / Limine)
- **Feature**: Sync the kernel and initramfs in `/boot` (FAT32) with the restored snapshot on rollback — copy the snapshot's `vmlinuz`, regenerate the initramfs from the restored root, and re-inject the BLAKE2B hashes into `limine.conf`.
- **Fix**: Block the reboot when `/boot` sync fails or ends up desynced (`verify_synced` gate) instead of warning and rebooting into a system that won't boot (Emergency Mode); exit non-zero in that case.
- **Fix**: Atomic initramfs write (temp + `rename`) — an interrupted `mkinitcpio` no longer leaves a partial initramfs on the active path.
- **Refine**: Skip the sync when `/boot` already matches the snapshot (same-kernel restore) — instant, and removes the interruption window.

## [0.1.0-beta] - 2026-04-30
> Commits: `0efaf56`, `58ee52f`

### Architecture & Core
- **Refine**: Condense multi-line `println!` and `eprintln!` macros into single lines to improve horizontal scannability and procedural reading style.
- **Refine**: Restore idiomatic `else` blocks in CLI output functions, enforcing the principle that readability overrides procedural dogma.
- **Fix**: Arm boot-cleanup service correctly in the restored rootfs using `systemctl --root` during the `redo` execution.
