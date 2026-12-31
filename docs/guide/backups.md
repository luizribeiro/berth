---
title: Encrypted backups
description: Save an encrypted copy on a separate drive, test a restore in isolation and recover a disk offline.
---

Back up [your first VM](/docs/start/#create-the-vm) to a separate drive, then restore a copy with networking disabled and check the `hello` file. These steps use `my-first-vm` on Linux. On Apple silicon, see [the Mac steps](#back-up-a-linux-guest-on-macos).

Each backup encrypts the VM configuration and disks. Memory and running processes are left out. Run a backup whenever you need a fresh copy. For a local rollback point, see [Snapshots](/docs/snapshots/).

## Choose a drive

Mount a separate drive on the node. Check that it's mounted **before** creating the directory, or your backup could land on the host disk. Replace `/mnt/usb` throughout with your mount point. Run as the user who runs `roostd`.

If you already have backups, reuse the directory in `backupRoots.usb.path`. Skip `mkdir` and substitute your existing path for `/mnt/usb/roost` throughout, including during [offline recovery](#recover-a-disk-without-a-fleet).

```sh
unset ROOST_INSTANCE
export ROOST_CONTEXT=local
mkdir -m 700 /mnt/usb/roost
```

Register the directory as `usb` at the top of `~/.local/state/roost/default/node.toml`, before any table headings. Create the file if needed. If you set `XDG_STATE_HOME`, use that directory in place of `~/.local/state`.

```toml
backupRoots.usb.path = "/mnt/usb/roost"
```

Restart the user service and check that you're looking at the right VM. The last command [keeps it](/docs/lifetimes/#save-a-vm-before-it-goes), because a copy from a backup lives as long as the original would, counted from the restore.

```sh
roost local stop
roost local start
roost vm show my-first-vm
roost vm set my-first-vm --persistent
```

If Roost reports that the VM and backups could share a disk, check the mount and storage pool. Reserve `--same-disk` for disposable tests. A single drive failure could take both copies.

## Save the recovery key and helper

Replace `/trusted` throughout with a new private directory on a protected device separate from the backup drive. Expect a warning about creating the recovery key on the host itself. For a shared fleet, use a trusted administrator's laptop connected to that fleet.

```sh
roost backup init --file /trusted/sheet.txt
```

Read the recovery key from the sheet and enter its last eight characters when prompted. Roost registers only the public half. **Anyone with the recovery key can read these backups. If you lose the only key, you can't restore them.** Keep a second copy somewhere safe. Changing keys affects future backups only.

Save the recovery script from the same client in case you lose access to Roost.

```sh
roost backup helper > /trusted/restore.sh
sha256sum /trusted/restore.sh
```

Compare all 64 digits with the SHA-256 on the independent copy of your sheet. Keep the matching pair.

## Create and inspect a backup

Choose a time when you can interrupt the guest. On Linux, `--stop` shuts down a running VM, then restarts it once Roost has read the disks. Roost reads back the backup to verify it. Later backups of the same VM can reuse unchanged data.

```sh
roost vm backup my-first-vm --to usb --stop
roost backup list my-first-vm
```

Check `TAKEN`, `PLACE` and `STATE`. If the guest failed to shut down in time, expect the same risks as after a power failure. Check the guest and take another backup after a clean shutdown.

Replace `BACKUP_ID` throughout with the ID you chose. Enter the key when prompted or add `--key /trusted/sheet.txt` to the open and restore commands.

```sh
roost backup open BACKUP_ID
```

Check the VM, date and disks. Compare `made by` and `its key` with the node ID and public key on your sheet. Stop if either differs. Opening a backup lets you inspect the configuration. Restoring checks the contents of the disk files.

## Test a restore

Choose an unused name. Leave the original running and give the copy no network access so it can't start sending mail or processing jobs from a queue.

```sh
roost vm restore my-first-vm --backup BACKUP_ID --as my-first-vm-copy --network none
roost vm show my-first-vm-copy
```

Check that the copy is stopped and has a new ID. It also gets new disk serial numbers. On first boot, cloud-init can change SSH host keys and account settings. Current fleet permissions apply. The recovery key stays on the client. The node receives a key for the existing series of backups of this VM.

Boot the copy and use the guest agent to check the file you wrote in the first exercise.

```sh
roost vm start my-first-vm-copy
roost vm exec my-first-vm-copy -- cat /home/me/hello
roost vm stop my-first-vm-copy
```

Look for `Hello from Debian`. When finished, [delete the practice VM](/docs/start/#optional-cleanup) using `my-first-vm-copy` as its name.

### Replace the original disks on Linux

Only if you intend to replace the disks, stop `my-first-vm` and check that the disk names match the backup exactly. If they differ, use `--as` for a separate VM.

```sh
roost vm stop my-first-vm
roost vm show my-first-vm
roost vm restore my-first-vm --backup BACKUP_ID --over
roost volume list
```

Confirm the VM name when prompted. Roost keeps the previous disks as volumes with names like `my-first-vm-root-before-…`. Check the result before running `roost vm start my-first-vm`.

### Restore on another node

When a host joins your fleet, save the output of `roost backup sheet` alongside your original sheet. It updates the list of node keys and omits the recovery key.

Mount the complete backup directory on a compatible node, configure it as a backup root and restart the daemon. Add `--on NODE` to the restore command with `--as`. If the fleet has changed, [inspect the directory offline](#recover-a-disk-without-a-fleet) and verify the original node against your sheet before considering `--force`. It can't override incompatible firmware.

### Give someone else a recovery key

On a [shared fleet](/docs/fleets/), ask the other person to run `roost backup key new` on their computer and send only the public recipient beginning with `age1pq1`. On the [administrator's laptop](/docs/fleet/#choose-a-connection), check `roost --context home backup key list` for a free name. To grant access to future backups of [Ana's project](/docs/access/#give-ana-a-project), substitute her recipient below.

```sh
roost --context home backup key set ana --recipient RECIPIENT --project lab
roost --context home backup key show ana
```

To rotate a key, register the replacement under a new name and verify that it opens a new backup. Then remove the old registration with `roost --context home backup key delete ana`. The old key can still decrypt earlier copies. Keep the recovery material for as long as you need those backups.

## Back up a Linux guest on macOS

Use a VM that boots from EFI, such as [`my-first-vm` from the first guide](/docs/start/). The [temporary Mac shell](/docs/macos/#boot-linux-and-open-the-console) boots directly from a Linux kernel, so its VM doesn't qualify.

- Turn off host autostart.
- Check `roost storage capabilities` for raw storage in the default pool and every pool the VM uses.
- Use independent raw disks owned by the VM. A blank disk provisioned by the guest qualifies, as does a complete raw copy of an image with no backing file. Attached volumes and overlays are ineligible.

The daemon and the VM's original proxy each need their own packaged archive helper. Keep both runtime packages available while the VM is running. The distribution includes `roost-archive` alongside `roostd` and `roost-vmm-proxy`.

Use a private APFS backup directory on a separate physical drive. Set the backup root in your Mac instance's `node.toml` and restart the node with its original backend selection. Check your helper with `shasum -a 256`. The Mac can't determine whether two directories share a disk. Verify the physical drive yourself before accepting that risk with `--same-disk`.

Boot the VM once with the current runtime to apply pending changes. Stop it explicitly and check the stop reason with `vm show` before running `vm backup`. Restore to a new VM with `--as` on the original node in the same fleet. Select `--backend vz` or `--backend qemu` to match the saved EFI layout. The Mac doesn't support `--stop` during backup or `--over` during restore.

## Recover a disk without a fleet

**Never run a script from the backup drive.** Use a trusted machine with age 1.3 or newer, zstd, OpenSSL, jq and GNU coreutils. Work in a new private directory outside the backups on a filesystem that supports hard links. Keep the backup directory names intact.

With the CLI, inspect the mounted drive directly.

```sh
roost backup open /mnt/usb/roost
roost backup open /mnt/usb/roost BACKUP_ID
```

Verify the node ID and public key against your sheet. If both match, choose the printed command for the disk you need. Replace `KEYFILE` with the quoted path to your sheet. The command uses the helper built into your client.

### If the client is gone

Run `sha256sum /trusted/restore.sh` again. Stop unless the entire digest matches your independent recovery sheet. Set `NODE_KEY` to the original node's public key from the sheet. Set `BACKUP` to the full path ending in `fleet-*/n_*/vm-*/*/<time>-<backup-id>`. To recover the disk named `root`, run

```sh
sh /trusted/restore.sh /trusted/sheet.txt "$NODE_KEY" "$BACKUP" root root.raw
```

Check the VM ID and UTC date printed by the helper before using the image. Keep the decrypted image private. The helper won't overwrite an existing file. After an interruption, check for decrypted data in a leftover `.roost-recovery.*` directory and remove it once the helper has stopped.

## Delete a backup

On the intended instance, run `roost backup list` and check the ID and `KEPT UNTIL` date. This is the earliest deletion date, 14 days after creation by default. Roost won't delete the backup automatically. Once you have another verified copy and no longer need this one, an administrator can permanently delete it with `roost backup delete BACKUP_ID`. Check the list again.
