---
title: Virtual machines
description: Boot Linux on your own machine, connect to the guest, and keep or discard the results.
---

[Boot your first Debian VM](/docs/start/) on x86_64 Linux or an Apple silicon Mac with Darwin 27. Both use the same local service and VM commands.

[Compare hosts](/docs/backends/) for networking and guest access. On a Mac you can also [boot an existing disk or kernel](/docs/macos/).

Already have Roost installed? [Check your setup](/docs/installation/) and use `roost vm list` to see your machines.

## Work with a VM

- [Resize, clone or delete a VM](/docs/virtual-machines/).
- [Find a busy VM with Roostop](/docs/roostop/).
- [Import your own image](/docs/images/) or [keep a data disk between VMs](/docs/storage/).
- [Run a command in the guest](/docs/guest-agent/) or [connect to a web server](/docs/networking/).
- [Run a build in a temporary sandbox](/docs/sandboxes/) or [save a repeatable setup in JSON](/docs/declarative/).

## Get back to a working machine

Take a [local snapshot](/docs/snapshots/) before a risky change. To recover even if the host fails, store an [encrypted backup](/docs/backups/) elsewhere.

If a command times out, [check its progress](/docs/operations/) before retrying. For boot, SSH or network problems, start with [Troubleshooting](/docs/troubleshooting/).

Ready to add another host or share access? Continue with [Fleets](/docs/fleets/).
