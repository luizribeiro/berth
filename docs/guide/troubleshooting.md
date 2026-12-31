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

Once these checks pass, check the default instance, try starting it and read the service log.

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

## A VM stopped or disappeared by itself

`stopped  idle` in `roost vm show NAME` means that nobody had used the VM for as long as its idle timeout says. Run `roost vm ssh NAME` or `roost vm start NAME` to bring it back, and `roost vm set NAME --persistent` to keep it from happening again.

If the VM is gone, look for its deletion in `roost audit`, or among the events of its node with `roost --via NODE events --since 0`. Only an ephemeral VM is deleted by itself, and that's what a new VM is unless somebody says `--persistent`. See [what can delete a VM](/docs/lifetimes/#what-can-delete-a-vm) and [how to keep detached work running](/docs/lifetimes/#keep-detached-work-running).

## A VM runs but SSH doesn't work

Use the name of your running VM in place of `my-first-vm`.

```sh
roost vm show my-first-vm
roost vm console my-first-vm
```

Look for a line starting with `roost:` during boot. Leave the console with **Ctrl+]** followed by **.**. Check the [agent status](/docs/guest-agent/#check-whether-its-ready). A working agent can reach the guest's SSH server, but you still need a public key authorized for the user you're logging in as.

## Another version of Roost started my VM

The daemon talks only to a proxy of its own protocol version, and a running VM keeps the proxy it started with. If the `control` condition in `roost vm show my-first-vm` says that another version of Roost started the VM, the guest may still run well, but console, exec, pause and graceful stop don't work. Shut the guest down from inside, for example over SSH on a forwarded port, then start it again.

```sh
roost vm start my-first-vm
```

If you can't reach the guest, `roost vm stop my-first-vm --force` cuts its power. Unsaved work is lost.

## A guest cannot reach a service

First check whether the VM has a network card and which [outbound policy](/docs/networking/#limit-outbound-access) it uses. The network service records rejected destinations in the journal.

For the default user instance, run this on the host.

```sh
journalctl --user -u 'roost-default-net@*' -b
```

For a NixOS system service, run `journalctl -u 'roost-net@*' -b`. If you only need to connect **to** the guest, try `roost vm connect my-first-vm 8080` before changing what it can reach.

## A node won't accept or expand an image

Run `roost image show NAME` for the failure reason and `roost storage capabilities` on the receiving node. Check the pool's `WHY NOT` column.

- **Image isolation unavailable.** Check the daemon log for a failed startup check. On Linux, the daemon needs seccomp and `close_range`. On Apple silicon, `uname -r` must start with `27.` and `roost-image-worker` must be a regular file beside the real `roostd`. Restart the node after fixing it. You can still use existing disks and blank volumes.
- **Public-only download refused on macOS.** The node can't verify local routes. Ask the owner to download the image or use an authorized local import.
- **Expansion to raw failed.** Check the size limit and free space for the expanded disk. Use clean, standalone qcow2 v3 with standard L2 entries and uncompressed or DEFLATE data. Zstandard won't expand. On a Mac, even a valid image can exceed the worker's sandbox budget. Try a verified raw image or convert it on another capable node.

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
