---
title: Disks and volumes
description: Attach storage, check when a running VM releases a disk and boot a new VM from a retained volume.
---

A **disk** is a named attachment in a VM. A **volume** stores data you can keep independently. The way you add a disk determines what survives when you delete the VM.

| How the VM gets its disk | On VM deletion |
| --- | --- |
| A new disk from an image or a blank disk created with the VM | Deleted unless you [keep it as a volume](/docs/virtual-machines/#stop-or-delete-a-vm) with `--keep-volumes`. |
| An existing volume attached by name | The volume stays and becomes available for another VM. |

A volume can belong to one VM at a time. Stopping the VM keeps the attachment. Before reusing a volume, check its project, node and attachment.

## Use a local image

Use the [local instance](/docs/start/#start-a-node), the `default` project and the [Debian image](/docs/start/#get-a-debian-image) from the first guide. You can also [import a local image](/docs/images/#use-a-local-image) and substitute its name for `debian-13`. The guest commands below assume Debian with the [guest agent](/docs/guest-agent/).

The default boot disk is `root`. With installation media on a disk named `cd`, use [`--boot cd,root`](/docs/reference/cli/vm/create/) to try it before `root`.

## Set aside a disk for data

We'll use a blank 20 GiB volume called `data` in the default storage pool. Choose its size now. Roost can't resize an existing volume.

```sh
berth volume list --project default
```

If the name is free, create the volume.

```sh
berth volume set data --size 20G
```

Create a VM with three disks. In `archive=volume:data`, `archive` names the disk in this VM and `data` selects the volume. The VM owns the new `root` and `scratch` disks.

```sh
berth vm create files --image debian-13 --disk 10G \
  --disk archive=volume:data --disk scratch=1G
berth vm show files
berth -o json volume show data
berth vm exec files -- lsblk -o NAME,SIZE,SERIAL,MOUNTPOINTS
```

Match `status.attachedTo` to the ID of `files`. Inside Debian, compare sizes and serial numbers with `vm show` before formatting or mounting anything. Leave both blank disks untouched for this exercise.

## Remove a disk while the VM runs

Removing a disk from the configuration preserves its data. A disk the VM owned becomes a volume. If you mounted the disk, stop writes and unmount it in the guest first. On the host, set the `scratch` entry to `null` in a [configuration patch](/docs/virtual-machines/#change-settings).

```sh
berth volume list --project default
echo '{"disks":{"scratch":null}}' | berth vm set files --file -
berth vm show files
berth volume list --project default
```

Look for a pending restart. Compare the lists by ID to find the new volume. If `files-scratch` was taken, substitute the new `disk-` name for `files-scratch` throughout this guide, including cleanup.

The running guest can still write to the new volume. Its `VM` column should still show the ID of `files`. When it's safe to interrupt the guest, restart it and check again.

```sh
berth vm restart files
berth -o json volume show files-scratch
```

Wait for `status.attachedTo` to be `null` before reusing or deleting the volume.

## Reuse a data volume

Delete the practice VM when you're finished with its root disk. The separately created `data` volume survives, as does `files-scratch`.

```sh
berth vm set files --protected off
berth vm delete files
berth -o json volume show data
```

Check that `status.attachedTo` is `null`. To attach it to a new VM, use `--disk archive=volume:data` again. Use the same project and node. In a fleet, match `status.node` to the node ID (`status.id`) in `berth -o json node list` and [select the host](/docs/placement/) with `--on`.

## Boot a retained system disk

If you kept [`builds-root`](/docs/virtual-machines/#stop-or-delete-a-vm), check that it's free and on the same node as `data`. Use the name you recorded after deleting `builds`. Skip this section if you didn't keep the disk.

```sh
berth -o json volume show builds-root
```

Use the existing system as `root` and attach `data` alongside it. Leave out `--agent on`, user details and SSH keys. They can cause [cloud-init to reconfigure the existing guest](/docs/guest-agent/#booting-an-existing-volume).

```sh
berth vm create restored --disk root=volume:builds-root \
  --disk archive=volume:data --network none
berth vm show restored
berth volume list --project default
```

Both volumes should now show the ID of `restored`. When finished, remove just the VM and confirm that both volumes are free again.

```sh
berth vm set restored --protected off
berth vm delete restored
berth volume list --project default
```

## Delete a volume

**Deleting a volume destroys its contents.** Check its ID, project and attachment first. Preview deletion of the unused practice disk.

```sh
berth volume delete files-scratch --dry-run
```

If the preview succeeds and you no longer need the data, delete the volume and check the list.

```sh
berth volume delete files-scratch
berth volume list --project default
```

Repeat these checks for `data` and `builds-root` if you're finished with them. A retained system disk can keep its [base image](/docs/images/#retire-an-image) in use.

## Put a pool on a separate drive

A [storage pool](/docs/storage-pools/) determines where the node keeps disk files. Choose the pool when you create a volume.
