---
title: Storage pools
description: Check where a node keeps its files, put a pool on another drive and retire it safely.
---

Every node stores images and disks in a built-in `default` pool under its state directory. Add a pool to put new disks on a separate drive. Each pool belongs to one node, even if other nodes use the same pool name.

## Find the right node

Run these commands on the [local user instance](/docs/installation/#run-as-your-own-user). From the [fleet laptop](/docs/fleet/#choose-a-connection), replace `roost` with `roost --context home --via attic` throughout to work on `attic`. Make configuration changes, and run `roost local` commands, on the host itself.

```sh
roost -o json node list
roost storage list
roost -o json storage show default
```

Match `status.node` on the pool to `status.id` in the node list.

If `status.problem` reports an error, zero counts can mean the drive is unavailable. Check the mount and permissions before continuing. Free space describes the whole filesystem and can't tell you whether a pool is empty.

## Put a pool on a separate drive

Choose an unused name such as `fast`. The path is fixed at creation. To try this on the current drive, run `roost storage set fast` and [skip to the volume](#put-a-volume-in-the-pool).

Mount the drive on the node and choose a directory where Roost may create pools. For a user instance, use an existing, private directory you own and can write to, such as `/srv/vms`.

Edit `~/.local/state/roost/default/node.toml` on the host, creating it if needed. Add this top-level setting before any section headers. If the list already exists, add the path to it.

```toml
storageRoots = ["/srv/vms"]
```

Run `roost local start` again to load the change. For a [NixOS system service](/docs/nixos/), add the directory to `services.roost.node.storageRoots` in the system configuration and switch to it. Only root may own or write to the storage root and its ancestors. The `roost` service account needs permission to traverse every directory along that path.

Create the pool in a fresh subdirectory of the storage root.

```sh
roost storage set fast --path /srv/vms/fast
```

## Put a volume in the pool

Check the pool's path and available space. Pick an unused volume name in the `default` project.

```sh
roost storage show fast
roost volume list --project default
```

Create a blank volume and check its `STORAGE` column.

```sh
roost volume set trial-disk --storage fast --size 1G
roost volume list --project default
```

You can also select `--storage fast` when importing or pulling an [image](/docs/images/). Identical image contents can share one file in the pool where they first arrived.

**Purging a user instance removes its state directory**, including pools created there. Files on separately configured paths survive, but the instance's records are lost. Back up anything you need before [purging](/docs/local/#shut-down-a-user-instance).

## Retire a pool

You can't remove `default`. For a custom pool, check the node, path and dependencies.

```sh
roost -o json storage show fast
roost storage delete fast --dry-run
```

Expect a refusal naming `trial-disk`. A pool can also hold VM disks, retained volumes and images from several projects. Review each dependency before deleting anything.

- For a VM or volume, [check its disks and attachments](/docs/storage/). Keeping a disk in the pool still blocks removal.
- For an image, [check its users and other names](/docs/images/#retire-an-image). A digest without a name can remain after replacement. The daemon checks hourly for unused contents once they've been idle for 24 hours. Leave the files in place and retry later.

Verify that `trial-disk` is in `fast` and `status.attachedTo` is `null`.

```sh
roost -o json volume show trial-disk
roost volume delete trial-disk --dry-run
```

If you've finished with it, **delete the volume and its contents**, then check the pool again.

```sh
roost volume delete trial-disk
roost storage delete fast --dry-run
```

Once the preview succeeds, remove the pool and confirm it's gone from this node. The host checks for remaining files during removal. Keep the drive mounted until the command succeeds.

```sh
roost storage delete fast
roost storage list
```

If nothing else uses the storage root, you can remove its entry from the configuration and reload it.
