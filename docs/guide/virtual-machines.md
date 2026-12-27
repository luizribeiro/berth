---
title: Working with VMs
description: Plan a VM, find its host, adjust its resources, and decide which disks to keep when you remove it.
---

A VM has a name within a project. The examples here use the default project and the `debian-13` image from [Your first virtual machine](/docs/start/).

## Preview placement

Ask Roost where a build machine would fit. A dry run leaves the fleet unchanged.

```sh
berth vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G --dry-run
```

For a specific node, add `--on attic`, replacing `attic` with a name from `berth node list`. A successful preview doesn't reserve capacity.

## Start a VM

```sh
berth vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
berth vm list
berth vm show builds
```

The VM can be running while the guest is still booting. For a shell, use `berth vm ssh builds`. For a single command, use `berth vm exec builds -- uname -a`. The [guest agent](/docs/guest-agent/) can do both without a forwarded port.

## Watch the boot process

```sh
berth vm console builds
```

Press **Ctrl+]** and then **.** to disconnect. The VM keeps running.

## Share a busy CPU

Most VMs have CPU weight 100. Give a background build a quarter of that weight while the host is busy.

```sh
berth vm set builds --cpu-weight 25
```

This takes effect while the VM runs. When other VMs are idle, the build can use spare CPU time. See [How a node shares CPU time](/docs/architecture/#how-a-node-shares-cpu-time).

## Stop or delete a VM

For a break, run `berth vm stop builds` and later `berth vm start builds`. The disk survives the stop.

To remove the VM and retain its disks as volumes, turn off deletion protection and request retention explicitly.

```sh
berth vm set builds --protected off
berth vm delete builds --keep-volumes
berth volume list
```

Omitting `--keep-volumes` deletes the disks created with the VM. See [Images and storage](/docs/storage/) for reusing volumes.
