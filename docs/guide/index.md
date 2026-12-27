---
title: Virtual machines
description: Boot Linux on your own machine, connect to the guest, and keep or discard the results.
---

[Boot Debian on Linux](/docs/start/) or [run Linux on an Apple silicon Mac](/docs/macos/). On Linux you'll use the same VM, `web`, throughout these guides. On a Mac, start with the console or [boot Debian from a cloud image](/docs/mac-debian/) with the optional image worker.

[Compare Linux and Mac hosts](/docs/backends/) for image support, guest access and networking.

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
