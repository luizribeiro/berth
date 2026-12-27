---
title: Troubleshooting
description: Find the right daemon, inspect a VM's boot process, and trace network and storage failures.
---

Start with the symptom. Check which node you're talking to before starting another VM or changing a setting.

## My user node won't start

```sh
uname -m
ls -l /dev/kvm
id
systemctl --user show-environment > /dev/null
```

For a Mac host, see the [macOS setup checks](/docs/macos/#check-your-mac). The Linux walkthrough requires x86_64 Linux, access to KVM and a working systemd session. If `/dev/kvm` is missing, check whether virtualization is enabled on the host. Inside another VM, the outer host must expose [nested virtualization](/docs/grants/) so a guest can run VMs of its own. If the device exists, check whether your current account can read and write it.

Once these checks pass, [open a shell with the node tools](/docs/start/#open-a-shell). Check the default instance, try starting it and read the service log.

```sh
berthd user status
berthd user up
journalctl --user -u berthd-default.service -b
```

## My VM list is empty

The system daemon, a user instance and a saved fleet context can all point to different sets of VMs. Ask for a particular instance explicitly.

```sh
berth --instance default vm list
berth context list
```

If that instance has your VM, set `export BERTH_INSTANCE=default` and unset `BERTH_CONTEXT` in that shell. For a fleet, name the context explicitly, for example `berth --context home vm list`.

If the right fleet still looks empty, check `berth whoami` and your [permissions](/docs/access/). Check `berth node list` for unreachable hosts. Test [the relay path](/docs/architecture/#how-machines-find-each-other) if direct connections fail.

## A VM runs but SSH doesn't work

Use the name of your running VM in place of `web`.

```sh
berth vm show web
berth vm console web
```

Look for a line starting with `berth:` during boot. Leave the console with **Ctrl+]** followed by **.**. Check the [agent status](/docs/guest-agent/#check-whether-its-ready). A working agent can reach the guest's SSH server, but you still need a public key authorized for the user you're logging in as.

## A guest cannot reach a service

First check whether the VM has a network card and which [outbound policy](/docs/networking/#limit-outbound-access) it uses. The network service records rejected destinations in the journal.

For the default user instance, run this on the host.

```sh
journalctl --user -u 'berth-default-net@*' -b
```

For a NixOS system service, run `journalctl -u 'berth-net@*' -b`. If you only need to connect **to** the guest, try `berth vm connect web 8080` before changing what it can reach.

## A node won't accept another VM

```sh
berth node list
berth storage list
berth vm create probe --image debian-13 --cpus 2 --memory 2G --disk 10G --dry-run
```

Use an image name from `berth image list`. Check that the [entry node can supply the image](/docs/fleet/#choose-where-a-vm-runs) or the selected host already has it. Any existing volumes must be on that host. Read [the plan](/docs/placement/#read-a-plan) for each node's rejection reason. The preview reports placement without creating a guest. Check the available space in the requested pool, the node's resource limits and whether an existing forward already uses the host port.

## A command timed out

Start with `berth op list`. Use the [operation ID](/docs/operations/) to inspect progress or a lock. Check `berth vm list` and `berth vm show` with the VM's name. The operation may have succeeded even if the client didn't hear back. If a create command printed a VM ID for retry, repeat the same command with `--id` and that ID so the client can find the original VM.
