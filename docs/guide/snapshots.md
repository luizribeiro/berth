---
title: Local snapshots
description: Save the state of a stopped VM, test a rollback and remove the saved copy.
---

Before an upgrade, stop [your Debian VM](/docs/start/#boot-and-log-in) and take a snapshot. You'll make a change, roll it back and check that the original `hello` file survived. For protection against drive failure, keep a [backup on another drive](/docs/backups/).

## Save a known good boot

Use `web` in the local `default` instance. For another VM, check that it's persistent, was created by hand on the host, has booted at least once and owns all its disks. Turn off host autostart and apply any pending changes first.

```sh
berth storage capabilities
berth vm show web
berth vm snapshot list web
```

Check for `storage.snapshot` on every pool the VM uses. Choose an unused name. You can keep up to 32 snapshots per VM. If you have a disk quota, each snapshot counts at the full virtual size of the disks, even when files share space.

Ask the guest to shut down. Check the stop reason before continuing. A forced stop can leave work unwritten.

```sh
berth vm stop web
berth vm show web
```

Once you've confirmed a clean stop, save the disks and EFI variables.

```sh
berth vm snapshot create web before-upgrade
berth vm snapshot list web
```

Look for `ready` in **STATE** and `stopped` in **GUEST**. An incomplete copy can't be restored. Remove it and try again once the storage problem is fixed.

## Prove you can go back

Start `web` and check that the [guest agent](/docs/guest-agent/) can read `Hello from Debian`. Then create a second file, `after-snapshot`, and stop the VM again.

```sh
berth vm start web
berth vm exec web -- cat /home/me/hello
berth vm exec web -- touch /home/me/after-snapshot
berth vm exec web -- ls /home/me
berth vm stop web
```

**Restoring replaces the current disks and firmware variables.** Save any work you need first. The VM keeps its ID, permissions and current configuration. Changes to disk layout, backing images or virtual hardware can prevent restoration.

```sh
berth vm snapshot restore web before-upgrade --yes
berth vm start web
berth vm exec web -- ls /home/me
```

Expect `hello` to remain and `after-snapshot` to be gone. You can restore the same snapshot again.

## Retire a snapshot

Stop the VM and delete the saved copy when you're finished. This leaves the current disks intact. Remove all snapshots before moving or deleting the VM.

```sh
berth vm stop web
berth vm snapshot delete web before-upgrade --yes
berth vm snapshot list web
berth vm start web
```

If deletion stops partway through, check the list and retry it. Older daemons may still be unable to read snapshot operation history after cleanup.
