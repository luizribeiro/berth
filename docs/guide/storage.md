---
title: Images and storage
description: Import an image, add a storage pool, and attach a volume that you can reuse across VMs.
---

An **image** is the starting point for a new disk. A **volume** holds changes a VM makes to its disk. A **storage pool** is the place on a node where Roost keeps these files.

## Use a local image

If you already have a Linux cloud image, upload the file from the computer where you run the CLI. Replace `./debian.qcow2` with the file's path.

```sh
berth image import local-debian ./debian.qcow2
berth image show local-debian
berth image list
```

For a remote image, [pull it by URL and digest](/docs/start/#get-a-debian-image) so the node downloads it directly. Roost keeps the image while a VM or volume depends on it.

## Set aside a disk for data

Create an empty volume in the default pool, then attach it as a second disk. The example uses a fresh VM called `files`.

```sh
berth volume set data --size 20G
berth vm create files --image local-debian --disk data=volume:data
berth volume show data
```

The new volume starts blank. Identify it by size inside the VM before creating a filesystem or mounting it. Choose the size when you create the volume. Resizing an existing volume isn't supported yet.

A disk created with a VM usually goes away with it. To keep a VM's new disks, [delete it with `--keep-volumes`](/docs/virtual-machines/#stop-or-delete-a-vm). Check `berth volume list` for the resulting volume names. Read about [booting an existing volume](/docs/guest-agent/#booting-an-existing-volume) before reusing a system disk.

## Put a pool on a separate drive

Mount the drive on the node first. Pick a directory on it that the daemon can use, such as `/srv/vms`. Add the parent directory to `~/.local/state/berth/default/node.toml` for a user instance.

```toml
storageRoots = ["/srv/vms"]
```

On NixOS, the storage root and its ancestors must belong to root and only root may write to them. Set `services.berth.node.storageRoots = [ "/srv/vms" ];` and switch the system configuration.

For a user instance, run `berthd user up` again.

Create a pool below that directory and put a new volume in it.

```sh
berth storage set fast --path /srv/vms/fast
berth storage list
berth volume set builds --storage fast --size 100G
berth volume list
```

A pool belongs to one node. Joining a fleet doesn't replicate its files. If a drive becomes unavailable, inspect `berth storage show fast` before attempting changes.
