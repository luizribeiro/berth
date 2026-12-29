---
title: Troubleshooting
description: Find the right daemon, inspect a VM's boot process, and trace network and storage failures.
---

These checks use the [default Linux user instance](/docs/installation/#run-as-your-own-user). For a Mac, start with [the macOS setup checks](/docs/macos/#check-your-mac).

## My user node won't start

```sh
uname -m
ls -l /dev/kvm
id
systemctl --user show-environment > /dev/null
```

Look for `x86_64`, a readable and writable `/dev/kvm` and a working systemd session. If `/dev/kvm` is missing, check whether virtualization is enabled on the host. Inside another VM, the outer host must expose [nested virtualization](/docs/grants/) so a guest can run VMs of its own.

Once these checks pass, [open a shell with the node tools](/docs/start/#open-a-shell). Check the default instance, try starting it and read the service log.

```sh
roost local status --instance default
roost local start --instance default
journalctl --user -u roostd-default.service -b
```

## My VM list is empty

Check your own node explicitly. The system daemon and your user instance have separate VM lists.

```sh
roost context list
roost --context local vm list
```

If that list has your VM, run `unset ROOST_CONTEXT ROOST_INSTANCE` and `roost context use local` in that shell. For the system service, use `system` in place of `local`. For a fleet, select the [saved connection](/docs/connections/) explicitly with `roost --context home vm list`.

If the right fleet still looks empty, check `roost whoami` and your [permissions](/docs/access/). Check `roost node list` for unreachable hosts. Test [the relay path](/docs/architecture/#how-machines-find-each-other) if direct connections fail.

## A VM runs but SSH doesn't work

Use the name of your running VM in place of `web`.

```sh
roost vm show web
roost vm console web
```

Look for a line starting with `roost:` during boot. Leave the console with **Ctrl+]** followed by **.**. Check the [agent status](/docs/guest-agent/#check-whether-its-ready). A working agent can reach the guest's SSH server, but you still need a public key authorized for the user you're logging in as.

## Another version of Roost started my VM

The daemon talks only to a proxy of its own protocol version, and a running VM keeps the proxy it started with. If the `control` condition in `roost vm show web` says that another version of Roost started the VM, the guest may still run well, but console, exec, pause and graceful stop don't work. Shut the guest down from inside, for example over SSH on a forwarded port, then start it again.

```sh
roost vm start web
```

If you can't reach the guest, `roost vm stop web --force` cuts its power. Unsaved work is lost.

## A guest cannot reach a service

First check whether the VM has a network card and which [outbound policy](/docs/networking/#limit-outbound-access) it uses. The network service records rejected destinations in the journal.

For the default user instance, run this on the host.

```sh
journalctl --user -u 'roost-default-net@*' -b
```

For a NixOS system service, run `journalctl -u 'roost-net@*' -b`. If you only need to connect **to** the guest, try `roost vm connect web 8080` before changing what it can reach.

## A node won't accept or expand an image

Check the capabilities and image state on the node handling the operation.

```sh
roost storage capabilities
roost -o json image show debian-13
```

In a fleet, select the receiving node with `roost --context home --via attic storage capabilities`, substituting your context and node names. Check the receiving pool for `storage.import-raw` or `storage.import-qcow2`, `storage.convert` for named conversions, and `storage.materialize` for independent raw disks.

- If the node reports `image isolation is unavailable on this node`, check the daemon log for an image isolation startup failure. On Linux, check that the daemon can use seccomp and `close_range`. On a Mac, check that it has Apple silicon and that `uname -r` starts with `27.`. Other kernel releases, including newer ones, fail the check. The `roost-image-worker` executable must be a regular file beside the real `roostd`. A symlink to `roostd` is fine, but don't link or move the worker. The check runs at startup, so restart the node after a fix. Blank volumes and existing disks work without the worker. On a Mac, you can also [boot an installed system](/docs/macos/#boot-an-installed-system) or a kernel directly.
- If a delegated public-only pull fails on macOS, use an authorized local import or an image already ready on that node. The public-only check depends on Linux route data.
- If conversion or materialization fails, check the [qcow2 requirements](/docs/images/#convert-and-export-an-image), image size limit and space in the pool. On a Mac, `Image exceeds this node's sandbox budget` means the worker reached its resource limits, which can happen with a valid image. A failed expansion leaves the source intact and discards staged output. Try a verified raw image or convert on another capable node.

## A node won't accept another VM

```sh
roost node list
roost storage list
roost vm create probe --image debian-13 --cpus 2 --memory 2G --disk 10G --dry-run
```

Substitute an image from `roost image list`. The preview reports why a host rejected the VM without creating it. Check disk space, CPU and memory limits, and whether a forwarded port is already in use.

In a fleet, [read the plan for each host](/docs/placement/#read-a-plan). The [entry node must be able to supply the image](/docs/fleet/#choose-where-a-vm-runs) unless the selected host already has it. Any existing volumes must be on that host.

## A command timed out

Start with `roost op list`. Use the [operation ID](/docs/operations/) to inspect progress or a lock. Check `roost vm list` and `roost vm show` with the VM's name. The operation may have succeeded even if the client didn't hear back. If a create command printed a VM ID for retry, repeat the same command with `--id` and that ID so the client can find the original VM.
