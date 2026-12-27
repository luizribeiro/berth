---
title: Local snapshots
description: Save the state of a stopped VM, test a rollback and remove the saved copy.
---

A **snapshot** saves a stopped VM's disks and EFI variables, the settings its firmware uses to boot. It's useful for trying a change you might undo. It lives on the same storage as the VM. If the drive fails, you need a [backup on another drive](/docs/backups/).

## Save a known good boot

Continue with the [Debian VM](/docs/start/#boot-and-log-in) called `web` in your local `default` instance. The example checks the `hello` file you wrote there. Start with a persistent VM you created by hand. It must own all its disks, have booted at least once and have no pending changes. Leave host autostart off. A guest created by another VM can't take part.

```sh
berth storage capabilities
berth vm show web
berth vm snapshot list web
```

Check for `storage.snapshot` on every pool the VM uses. Choose an unused name. Each snapshot counts the full virtual size of the disks against the project's disk quota, even when files share space. A VM can have up to 32 snapshots.

Ask the guest to shut down. Check the stop reason before continuing. A forced stop can leave work unwritten.

```sh
berth vm stop web
berth vm show web
berth vm snapshot create web before-upgrade
berth vm snapshot list web
```

Look for `ready` in **STATE** and `stopped` in **GUEST**. An incomplete copy can't be restored. Remove it and try again once the storage problem is fixed.

## Prove you can go back

Start the guest and put a marker on its root disk. The first command inside the guest uses the [guest agent](/docs/guest-agent/) and should print `Hello from Debian`.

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
