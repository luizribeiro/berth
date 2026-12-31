---
title: Temporary sandboxes
description: Create a short-lived Linux VM for a build or experiment with automatic cleanup.
---

Run a build or try a package in a fresh VM. When the timer expires, Roost deletes the sandbox and its new disks. Use trusted images and workloads, and keep mutually untrusted tenants on separate hosts.

A sandbox is an ordinary VM with a hard end. For one that goes only after nobody has used it for a while, or to compare both, see [How long VMs live](/docs/lifetimes/).

## Try a ten-minute VM

On Linux, start with the `debian-13` image from [Your first virtual machine](/docs/start/). Give the sandbox a name so you can use ordinary VM commands with it.

```sh
roost sandbox run debian-13 --name scratch --delete-after 10m \
  --cpus 2 --memory 2G --disk 10G
roost vm exec scratch -- cat /etc/os-release
roost vm show scratch
```

Time runs from creation. Closing your terminal or finishing the command inside the VM doesn't end the sandbox. If you omit `--delete-after`, the usual lifetime is an hour.

## Save the result

Redirect output on the host to keep it after the sandbox expires.

```sh
roost vm exec scratch -- uname -a > scratch-kernel.txt
```

After saving your work, you can end the sandbox early with `roost vm delete scratch`. If you'd rather keep it, `roost vm set scratch --persistent` removes the timer.

On Linux KVM a sandbox reaches the internet by default. To work offline, pass `--network none` at creation. The [guest agent](/docs/guest-agent/) still works, though Debian may spend two minutes waiting for a network card during boot.

## Keep a disk for later

For a machine that should stop after a job and keep its files, create a regular VM with a stop timer.

```sh
roost vm create nightly --image debian-13 --stop-after 8h --reach internet
```

Once the stop timer has expired, clear it before starting the VM again.

```sh
roost vm set nightly --persistent
roost vm start nightly
```

The VM now runs without an expiry and is protected from deletion. When you're done, [delete the VM and its disk](/docs/start/#optional-cleanup) using `nightly` in place of `my-first-vm`.
