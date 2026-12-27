---
title: Temporary sandboxes
description: Create a short-lived Linux VM for a build or experiment with automatic cleanup.
---

Use a sandbox when the job matters more than the disk. Roost creates a VM, starts a timer, and deletes the VM and its new disks when time runs out.

## Try a ten-minute VM

Start with the `debian-13` image from [Your first virtual machine](/docs/start/). Give the sandbox a name so you can use ordinary VM commands with it.

```sh
berth sandbox run debian-13 --name scratch --delete-after 10m \
  --cpus 2 --memory 2G --disk 10G
berth vm exec scratch -- cat /etc/os-release
berth vm show scratch
```

Time runs from creation. Closing your terminal or finishing the command inside the VM doesn't end the sandbox. If you omit `--delete-after`, the usual lifetime is an hour. The [permissions given to a guest](/docs/grants/) can impose a shorter lifetime when it requests a sandbox.

## Save the result

Redirect output on the host to keep it after the sandbox expires.

```sh
berth vm exec scratch -- uname -a > scratch-kernel.txt
```

After saving your work, you can end the sandbox early with `berth vm delete scratch`.

A sandbox reaches the internet by default. To work offline, pass `--network none` at creation. The [guest agent](/docs/guest-agent/) still works, though Debian may spend two minutes waiting for a network card during boot.

## Keep a disk for later

For a machine that should stop after a job and keep its files, create a regular VM with a stop timer.

```sh
berth vm create nightly --image debian-13 --stop-after 8h --reach internet
```

Once the stop timer has expired, clear it before starting the VM again.

```sh
berth vm set nightly --keep
berth vm start nightly
```

The VM now runs without an expiry. When you're done, [delete the VM and its disk](/docs/start/#optional-cleanup) using `nightly` in place of `web`.
