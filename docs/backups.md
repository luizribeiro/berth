# Backups

A backup is a copy of a VM with all of its disks, in a directory of the VM's node, such as an
external disk or a share of a NAS that is mounted there. It is encrypted, and only you can open
it. Restore the disks on a compatible node, or recover individual disks without
Berth. Backups do not include RAM or running applications. For a VM that
is paused in memory, see [power and sleep](vm-lifecycle.md).

What does not exist yet:

- **Automatic backups.** berth makes none by itself. A backup is as old as the last time
  that somebody typed `berth vm backup`, so note down when you did.
- **Backups of a VM that runs.** On Linux, with `--stop` berth shuts it down for as long as it reads the
  disks, and starts it again.
- **A copy somewhere else.** The directory is on the node, or mounted there. If the backups
  should survive a fire, carry a disk away.

## Before the first one

**Say where they go.** In the file of the node, because whoever may use berth should not be able
to make it write anywhere:

```toml
# ~/.local/state/berth/default/node.toml, or /etc/berth/node.toml for a berthd of the system
backupRoots.usb.path = "/mnt/usb/berth"
```

On NixOS that is `services.berth.node.backupRoots.usb.path`. Restart berthd after a change. The
directory has to exist and to belong to the user that berthd runs as. berth does not make it: where
a disk is not mounted, the backups would land under its mount point and nobody would notice. With
the module, once the disk is mounted:

```sh
install -d -o berth -g berth -m 700 /mnt/usb/berth
```

A berthd of the system without the module also needs the directory in a drop-in of its unit:
`ReadWritePaths=/mnt/usb/berth`.

| Setting | Default | |
| --- | --- | --- |
| `path` | | |
| `minAgeDays` | 14 | For so long nobody can delete a backup through berth, not even an administrator. |
| `perVm` | 3 | How much room the backups of one VM get, as a multiple of the size of its disks. |
| `sizeGib` | none | How much room all backups get together. |

A directory on the same disk as the VM is refused unless you say `--same-disk`, because one broken
disk would take both.

**Make the key.** Do it on your laptop, if it is logged in to the fleet, and not on a node:

```sh
berth backup init
```

This prints a sheet with the recovery key, or writes it to a file with `--file`. **Lose the key, and
all backups are lost.** berth does not keep it, no node ever gets it, and nobody can bring a
backup back without it. Whoever finds it can read all backups. So put it on paper or into a password
manager, best in two places, before you answer the question for its last characters. The sheet also
lists the keys of your nodes, which show later who made a backup. `berth backup sheet` prints it
again without the recovery key. Do that when a node has joined.

**Save a recovery helper.** On a trusted machine, use the same installed client that printed
the sheet. In a new private directory away from the backups, run

```sh
berth backup helper > restore.sh
sha256sum restore.sh
```

On stock macOS use `shasum -a 256 restore.sh` for the checksum.
Compare all 64 hexadecimal digits with the SHA-256 printed on the sheet. Keep the matching
script with your recovery materials and a trusted copy of the sheet somewhere independent,
such as on paper. This lets you recover disks even if you lose the client. When you update
the helper, keep the corresponding sheet too. For ARM backups use a trusted RC2 or later
client and its matching helper. Keep your previous recovery keys and sheets for older archives.

There is no backup without a key, and nothing that switches the encryption off.

A second person can have a key of his own, for the backups of one project or for all:

```sh
berth backup key new                                          # on his machine
berth backup key set ana --recipient age1pq1… --project shop  # by an administrator
```

In Nix that is `services.berth.backupKeys.ana.spec`, with `recipient` and `project`. The public half
is no secret, unlike what `berth backup init` prints.

Every key opens the backups that are made from then on. One that you delete still opens those that
there are.

## Make a Linux backup

```sh
berth vm backup db --stop
berth backup list
```

berth reads the disks, writes to the directory what is not there yet, starts the VM, and then
reads everything back and compares it. Only a backup that was right then is in the list. The next one of
the same VM stores only what has changed.

`berth backup list` says for each one until when it stays, and whether the guest had shut down: if
it did not in time, its disks are as after a power failure. `berth backup open ID` shows with
your key what the VM was. Delete one with `berth backup delete ID`.

## Back up a Mac-hosted Linux guest

Use the same RC2 build for the node, archive helpers and client. Check that
the node has the worker installed beside both the daemon and the selected
proxy. Use the ARM64 EFI configuration and independent VM-owned raw disks.
Use raw-capable storage for the default pool and all disk pools. Start with
a disk declared blank and provisioned by the guest. An applied
`arm64-linux-v1` VM can also qualify when its image reference now refers
to a complete, independent VM-owned disk with no backing file.
Disable autostart, apply pending changes, boot on the current runtime and
stop explicitly. Direct kernel boot and attached or overlay disks are
outside this path. Keep a recovery sheet in a separate safe place.

Create a separate private APFS backup directory owned by the daemon user
(mode 0700) outside the storage pools. Configure it as a backup root named
`usb`. This Mac can restore only backups made by this node in its current
fleet. Restore to a new VM with `--as`. The Mac refuses `--stop` during
backup and `--over` during restore.

**Check the physical media first.** Berth cannot determine whether the
APFS directories share a physical disk. macOS requires `--same-disk`
even on separate media. This flag accepts the risk of losing both copies
together. Use it only for disposable data or after independently checking
that the backup lives on a different physical device.

For a VM named `lab` on VZ, run each step separately. Inspect the stop
reason and the backup before continuing.

```sh
berth vm stop lab
berth vm show lab
berth vm backup lab --to usb --same-disk
berth backup list
berth vm restore lab --backup BACKUP_ID --as copy --backend vz --network none --agent off
berth vm show copy
```

Use the actual backup ID. For QEMU/HVF select `--backend qemu`. An
explicit backend on a new VM must satisfy the original requirements and
match the saved EFI format. This lets you recover on the same node
after its preferred backend has changed. Do not reset EFI to get
past a restore refusal. Check the stopped copy's new identity and boot it
in isolation to verify the data. The original remains independent.

## Get a VM back on Linux

```sh
berth vm restore db --as db-old                     # the newest one, as another VM
berth vm restore db --as db-old --at 2027-01-31     # as it was at the end of that day
berth vm restore db --over                          # its disks go into the VM itself
```

The command asks for the recovery key, or reads it with `--key` from the file of the sheet. The key
stays on the machine where you type this. The node gets another one, which opens the backups that the
VM had until then, and it uses that for no further backup.

- `--as` makes a VM with a new ID, MAC addresses and disk serial numbers. It stays stopped because
  its system may resume work such as sending mail. `--network none` lets you inspect it alone. cloud-init
  runs in it as at the first boot, so on most distributions the ssh server has new keys, and the
  user that you named with `--user` has no password.
- `--backend` is available with `--as` to require a compatible hypervisor.
- `--over` requires a stopped VM with exactly the same disk names as the backup. If a disk has
  been added or removed, use `--as` to restore a separate VM. The current disks become project volumes named
  `db-root-before-…`, so nothing is lost if you have chosen the wrong day.

Nobody gets a right, a role or a place in a project by a restore. Who may do what with the VM is
decided by the fleet as it is today. Restoring takes the right `backup.restore`, and beside that
the rights to make such a VM, or to change the one that is there. An operator of a project has them, as
well as `backup.create` and `backup.read`; only an administrator has `backup.delete`.

The signed manifest exposes the firmware layout alongside the disk sizes. The firmware
entry is `uefi.vars` for x86 QEMU, `uefi.arm-virt-pflash` for ARM QEMU and `uefi.vz-efi` for
VZ. A restore requires a matching layout and size, including with `--force`. RC1 x86
backups still work. RC1 readers reject ARM archives. An early development backup
that used `uefi.vars` for ARM cannot establish its firmware layout. Use the trusted
offline helper to extract individual disks in that case.

When a VM has been renamed, use its VM ID to restore a backup made under the old name.
An explicit backup ID still has to match the requested VM. To replace the disks of a stopped
VM using a backup made on another node, name the original node with `--from-node`.

**On another node.** Mount the directory there, name it in the `backupRoots` of that node, and
restore with `--on NODE`. If the fleet itself is gone, make a new one with `berth fleet init`
and do the same. The backups are then of another fleet, and berth restores them only with `--force`:
anybody can write to a disk, and only you can compare the node that it shows with your sheet.

For recovery through a node, at least one configured backup root must contain the signed
manifest and its signature, the encrypted series key, the VM definition, every disk list and
every piece file those lists name. If a file's contents are damaged, the node can read that
piece from another local backup root only if it matches the digest in the signed list.
Two incomplete roots with different missing pieces cannot be combined to restore a VM.

## Recover a raw disk without a fleet

**Never run a script from the backup directory.** Anyone who could change the stored files
could have changed that script too. Use a trusted machine with [age](https://age-encryption.org)
1.3 or newer, zstd, OpenSSL, jq and GNU coreutils. Work in a new private directory
outside the backup drive, on a filesystem that supports hard links. Keep your key file
there or on another trusted device.

With the client installed, list the backups and then inspect one by its ID.

```sh
berth backup open /mnt/usb/berth
berth backup open /mnt/usb/berth ID
```

Check both the node ID and the public key against your trusted recovery sheet. Stop if
either differs. The second command prints a command for each disk. It pipes the helper
built into the client to `sh`. Replace `KEYFILE` with the quoted path to your sheet or key
file. The helper checks the signed backup ID, timestamp, VM and series against the
directory path. Keep the original directory names. Check that the VM ID and UTC date
printed by the helper match the backup you want before using the image.

The helper writes the raw disk image in a private temporary directory beside the output.
Only a complete image gets the requested name. An existing file is never replaced.
After a power loss or a forced kill, a hidden `.berth-recovery.*` directory may remain
with decrypted disk data. Remove that directory once the helper has stopped.

### If the client is gone

Use the helper you saved with your recovery materials. Check it again with
`sha256sum /trusted/restore.sh` and compare the entire result with the SHA-256 on your
independent sheet. Ignore checksums supplied by the backup drive. If you cannot verify
the helper, stop and obtain a trusted Berth client.

After a match, `sh /trusted/restore.sh` prints instructions. The backup directory for one VM
ends in a timestamp and backup ID, below `fleet-*/n_*/vm-*/*/`. Set `BACKUP` to that full
path and `NODE_KEY` to the public key on your sheet for the node that made the backup.
For example, to recover the disk named `root`, run

```sh
sh /trusted/restore.sh /trusted/sheet.txt "$NODE_KEY" "$BACKUP" root root.raw
```

## What protects a backup, and what does not

- Whoever gets the directory learns when backups were made, how large the disks are, and the ids of
  the machines. The names, the settings and the content are encrypted.
- Each backup is signed by the node that made it. A piece that was changed, swapped or lost is
  noticed when it is read, before the VM that is restored exists.
- The key of a VM's backups says whose it is, and `berth` compares that before a node gets it. So a
  node cannot pass the backup of another machine off as one of its own to have it opened.
- A node that somebody has taken over can write bad backups from then on, and delete the
  directory. It cannot read the old ones. The 14 days hold against a stolen laptop or a wrong
  command, and not against root on the node: only a disk that is not connected does.
- For a new backup, a node keeps the public half of a key, and what it needs to recognise pieces
  that it has stored already. Whoever has the node can tell whether a disk had a certain content that he
  knows.
