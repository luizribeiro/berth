---
title: Storage pools
description: Check where a node keeps its files, put a pool on another drive and retire it safely.
---

A **storage pool** is a directory on one node for images and disk data. Every node has a built-in `default` pool in its state directory. You can add another pool for a separate drive. A [node pool](/docs/placement/) groups computers for placement. Joining one leaves the files on their original host.

## Find the right node

Use the [local user instance](/docs/start/#start-a-node) from the first guide. Check the node ID and the pools already on it.

```sh
berth -o json node list
berth storage list
berth -o json storage show default
```

Match `status.node` on the pool to `status.id` on the host in the node list. In a fleet, several nodes can have a pool with the same name. Use the global [`--via` option](/docs/placement/#choose-a-group-of-nodes) to send each storage command to the correct node.

When `status.problem` reports an error, **zero counts can mean the drive is unavailable**. Check the mount and permissions on the host and inspect the pool again before making changes. The space figures describe the filesystem. They can't tell you whether a pool is empty.

## Put a pool on a separate drive

Choose an unused pool name, here `fast`. A pool's path is fixed when you create it. To practice without another drive, run `berth storage set fast` to use the state directory and [skip to the volume](#put-a-volume-in-the-pool).

For a separate drive, mount it on the node first. A **storage root** is a directory where the node allows new pools. For a user instance, choose an existing directory you own and can write to, such as `/srv/vms`. Keep it private to your account.

Edit `~/.local/state/berth/default/node.toml` on the host, creating it if needed. Add this top-level setting before any section headers. If the list already exists, add the path to it.

```toml
storageRoots = ["/srv/vms"]
```

Run `berthd user up` again to load the change. For a [NixOS system service](/docs/nixos/), add the directory to `services.berth.node.storageRoots` in the system configuration and switch to it. Only root may own or write to the storage root and its ancestors. The `berth` service account needs permission to traverse every directory along that path.

Create the pool in a fresh subdirectory of the storage root.

```sh
berth storage set fast --path /srv/vms/fast
```

## Put a volume in the pool

Check the pool's path and available space. Pick an unused volume name in the `default` project.

```sh
berth storage show fast
berth volume list --project default
```

Create a blank volume and check its `STORAGE` column.

```sh
berth volume set trial-disk --storage fast --size 1G
berth volume list --project default
```

You can also select `--storage fast` when importing or pulling an [image](/docs/images/). Identical image contents can share one file in the pool where they first arrived.

**Purging a user instance removes its state directory**, including pools created there. Files on separately configured paths survive, but the instance's records are lost. Back up anything you need before [purging](/docs/installation/#shut-down-a-user-instance).

## Retire a pool

Roost keeps `default` because every node needs it. For a custom pool, check the node and path again, then ask what still uses it.

```sh
berth -o json storage show fast
berth storage delete fast --dry-run
```

Expect a refusal naming `trial-disk`. A pool can also hold VM disks, retained volumes and images from several projects. Review each dependency before deleting anything.

- For a VM or volume, [check its disks and attachments](/docs/storage/). Keeping a disk in the pool still blocks removal.
- For an image, [check its users and other names](/docs/images/#retire-an-image). A digest without a name can remain after replacement. The daemon checks hourly for unused contents once they've been idle for 24 hours. Leave the files in place and retry later.

For the blank practice volume, verify its pool and confirm `status.attachedTo` is `null`.

```sh
berth -o json volume show trial-disk
berth volume delete trial-disk --dry-run
```

If you've finished with it, **delete the volume and its contents**, then check the pool again.

```sh
berth volume delete trial-disk
berth storage delete fast --dry-run
```

Once the preview succeeds, remove the pool and confirm it's gone from this node. The host checks for remaining files during removal. Keep the drive mounted until the command succeeds.

```sh
berth storage delete fast
berth storage list
```

If nothing else uses the storage root, you can remove its entry from the configuration and reload it.
