---
title: Disks and volumes
description: Attach storage, check when a running VM releases a disk and boot a new VM from a retained volume.
---

Create a separate volume for files you want to keep when you replace a VM. Here's what happens to each disk when you delete the VM.

| How the VM gets its disk | On VM deletion |
| --- | --- |
| A new disk from an image or a blank disk created with the VM | Deleted unless you [keep it as a volume](/docs/virtual-machines/#stop-or-delete-a-vm) with `--keep-volumes`. |
| An existing volume attached by name | The volume stays and becomes available for another VM. |

Only one VM can use a volume at a time. Stopping the VM keeps the volume attached.

## Use a local image

On Linux, use the [local instance](/docs/installation/#run-as-your-own-user) and [Debian image](/docs/start/#download-an-image) from the first guide. You can also [import your own image](/docs/images/#use-a-local-image) and substitute its name for `debian-13`. The guest commands assume Debian with the [guest agent](/docs/guest-agent/).

The default boot disk is `root`. With installation media on a disk named `cd`, use [`--boot cd,root`](/docs/reference/cli/vm/create/) to try it before `root`.

## Set aside a disk for data

We'll use a blank 20 GiB volume called `data`. You can [grow a volume](#give-a-volume-more-room) later, but you can't shrink it.

```sh
roost volume list
```

If the name is free, create the volume.

```sh
roost volume set data --size 20G
```

Create a VM with three disks. In `archive=volume:data`, `archive` names the disk in this VM and `data` selects the volume. The VM owns the new `root` and `scratch` disks.

```sh
roost vm create files --image debian-13 --disk 10G \
  --disk archive=volume:data --disk scratch=1G
roost vm show files
roost -o json volume show data
roost vm exec files -- lsblk -o NAME,SIZE,SERIAL,MOUNTPOINTS
```

Match `status.attachedTo` to the ID of `files`. Inside Debian, compare sizes and serial numbers with `vm show` before formatting or mounting anything. Leave both blank disks untouched for this exercise.

To add a new disk to an existing VM, use `roost vm set files --disk extra=5G --dry-run` to preview a blank disk. Leave it unapplied for this exercise.

## Remove a disk while the VM runs

Removing a disk from the configuration preserves its data. A disk the VM owned becomes a volume. If you mounted the disk, stop writes and unmount it in the guest first. The `--remove-disk` option has the same effect as setting `scratch` to `null` in a [configuration patch](/docs/virtual-machines/#change-settings).

```sh
roost volume list
roost vm set files --remove-disk scratch
roost vm show files
roost volume list
```

Look for a pending restart. Compare the lists by ID to find the new volume. If `files-scratch` was taken, substitute the new `disk-` name for `files-scratch` throughout this guide, including cleanup.

The running guest can still write to the new volume. Its `VM` column should still show the ID of `files`. When it's safe to interrupt the guest, restart it and check again.

```sh
roost vm restart files
roost -o json volume show files-scratch
```

Wait for `status.attachedTo` to be `null` before reusing or deleting the volume.

## Reuse a data volume

Delete the practice VM when you're finished with its root disk. The separately created `data` volume survives, as does `files-scratch`.

```sh
roost vm set files --protected off
roost vm delete files
roost -o json volume show data
```

Once `status.attachedTo` is `null`, you can use `--disk archive=volume:data` again to attach it to another VM on this host. For a shared setup, [choose the host](/docs/placement/) that holds the volume and stay in the same project.

## Boot a retained system disk

If you kept [`builds-root`](/docs/virtual-machines/#stop-or-delete-a-vm), check that it's free and on the same node as `data`. Use the name you recorded after deleting `builds`. Skip this section if you didn't keep the disk.

```sh
roost -o json volume show builds-root
```

Use the existing system as `root` and attach `data` alongside it. Leave out `--agent on`, user details and SSH keys. They can cause [cloud-init to reconfigure the existing guest](/docs/guest-agent/#booting-an-existing-volume).

```sh
roost vm create restored --disk root=volume:builds-root \
  --disk archive=volume:data --network none
roost vm show restored
roost volume list
```

Both volumes should now show the ID of `restored`. When finished, remove just the VM and confirm that both volumes are free again.

```sh
roost vm set restored --protected off
roost vm delete restored
roost volume list
```

## Give a volume more room

Try expanding an empty volume first. Check that the name `growth-test` is free before continuing.

```sh
roost volume list
```

Create a 1 GiB volume, preview doubling its size, then apply the change and delete the practice volume.

```sh
roost volume set growth-test --size 1G
roost volume set growth-test --size 2G --dry-run
roost volume show growth-test
roost volume set growth-test --size 2G
roost volume show growth-test
roost volume delete growth-test
```

The preview leaves the size at 1 GiB. The second change doubles it. **You can't shrink it again.**

For a VM-owned disk, preview the new total size with `roost vm set my-first-vm --disk root=12G --dry-run`. On macOS, stop the VM before applying the change. On Linux, check for `disk.grow` on the VM's backend in `roost node capabilities` before attempting live growth. You may also need to expand the partition and filesystem inside the guest.

## Delete a volume

**Deleting a volume destroys its contents.** Check its ID and attachment first. Preview deletion of the unused practice disk.

```sh
roost volume delete files-scratch --dry-run
```

If the preview succeeds and you no longer need the data, delete the volume and check the list.

```sh
roost volume delete files-scratch
roost volume list
```

Repeat these checks for `data` and `builds-root` if you're finished with them. A retained system disk can keep its [base image](/docs/images/#retire-an-image) in use.

## Put a pool on a separate drive

On a single host you can [add a storage pool on a second drive](/docs/storage-pools/#put-a-pool-on-a-separate-drive). Select it with `--storage` when you create the volume.
