---
title: Local snapshots
description: Save the state of a stopped VM, test a rollback and remove the saved copy.
---

On Linux, stop [your first VM](/docs/start/#create-the-vm) and take a snapshot. You'll make a change, roll it back and check that the original `hello` file survived. For protection against drive failure, keep a [backup on another drive](/docs/backups/).

## Save a known good boot

Use `my-first-vm` in the local `default` instance. Only a [persistent VM](/docs/lifetimes/#save-a-vm-before-it-goes) can have snapshots, so the first command keeps it. For another VM, check that it was created by hand on the host, has booted at least once and owns all its disks. Turn off host autostart and apply any pending changes first.

```sh
roost vm set my-first-vm --persistent
roost storage capabilities
roost vm show my-first-vm
roost vm snapshot list my-first-vm
```

Check for `storage.snapshot` on every pool the VM uses. Choose an unused name. You can keep up to 32 snapshots per VM. If you have a disk quota, each snapshot counts at the full virtual size of the disks, even when files share space.

Ask the guest to shut down. Check the stop reason before continuing. A forced stop can leave work unwritten.

```sh
roost vm stop my-first-vm
roost vm show my-first-vm
```

Once you've confirmed a clean stop, save the disks and EFI variables.

```sh
roost vm snapshot create my-first-vm checkpoint
roost vm snapshot list my-first-vm
```

Look for `ready` in **STATE** and `stopped` in **GUEST**. An incomplete copy can't be restored. Remove it and try again once the storage problem is fixed.

## Prove you can go back

Start `my-first-vm` and check that the [guest agent](/docs/guest-agent/) can read `Hello from Debian`. Then create a second file, `after-snapshot`, and stop the VM again.

```sh
roost vm start my-first-vm
roost vm exec my-first-vm -- cat /home/me/hello
roost vm exec my-first-vm -- touch /home/me/after-snapshot
roost vm exec my-first-vm -- ls /home/me
roost vm stop my-first-vm
```

**Restoring replaces the current disks and firmware variables.** Save any work you need first. The VM keeps its ID, permissions and current configuration. Changes to disk layout, backing images or virtual hardware can prevent restoration.

```sh
roost vm snapshot restore my-first-vm checkpoint --yes
roost vm start my-first-vm
roost vm exec my-first-vm -- ls /home/me
```

Expect `hello` to remain and `after-snapshot` to be gone. You can restore the same snapshot again.

## Retire a snapshot

Stop the VM and delete the saved copy when you're finished. This leaves the current disks intact. Remove all snapshots before moving or deleting the VM.

```sh
roost vm stop my-first-vm
roost vm snapshot delete my-first-vm checkpoint --yes
roost vm snapshot list my-first-vm
roost vm start my-first-vm
```

If deletion stops partway through, check the list and retry it.
