---
title: Disks and volumes
description: Attach storage, check when a running VM releases a disk and boot a new VM from a retained volume.
---

A VM owns the disks you create with it, including its boot disk. For data you want to reuse across VMs, create a named volume separately and attach it.

| Disk | When you stop the VM | When you delete it |
| --- | --- | --- |
| VM-owned disk | Kept | Deleted by default |
| Named volume | Stays attached to that VM only | Free to attach to another VM |

To [keep the VM's own disks as volumes](/docs/virtual-machines/#stop-or-delete-a-vm), add `--keep-volumes` to `roost vm delete`.

## Attach a reusable build cache

Suppose you replace a build VM regularly but want to keep its cache. On Linux, use the [image from your first VM](/docs/start/#download-an-image) or [import your own](/docs/images/#use-a-local-image). The guest commands below assume Debian with the [guest agent](/docs/guest-agent/).

Check `roost volume list` first. Choose an unused name because `volume set` can also resize an existing volume. Create a blank 20 GiB volume to hold the cache.

```sh
roost volume set build-cache --size 20G
```

Attach it to a new VM named `compiler`. In `cache=volume:build-cache`, `cache` is the disk name in this VM and `build-cache` is the volume on the host. Give the VM its own 10 GiB boot disk (`root`) and 1 GiB temporary disk (`scratch`).

```sh
roost vm create compiler --image debian-13 --disk 10G \
  --disk cache=volume:build-cache --disk scratch=1G
```

Check that `status.attachedTo` matches the VM's ID, then compare the disk sizes and serial numbers with what the guest sees.

```sh
roost vm show compiler
roost -o json volume show build-cache
roost vm exec compiler -- lsblk -o NAME,SIZE,SERIAL,MOUNTPOINTS
```

Attaching a disk leaves formatting and mounting to the guest. You can leave both blank disks untouched to try detaching and reusing them.

## Add a disk to an existing VM

To preview adding a blank disk to `compiler`, run `roost vm set compiler --disk extra=5G --dry-run`. To apply it, omit `--dry-run` and restart the VM so the guest sees the disk.

## Remove a disk while the VM runs

Removing a disk from the configuration preserves its data. A disk the VM owned becomes a volume. If you mounted the disk, stop writes and unmount it in the guest first. The `--remove-disk` option has the same effect as setting `scratch` to `null` in a [configuration patch](/docs/virtual-machines/#change-settings).

```sh
roost volume list
roost vm set compiler --remove-disk scratch
roost vm show compiler
roost volume list
```

Look for a pending restart. Compare the lists by ID to find the new volume. If `compiler-scratch` was taken, substitute the new `disk-` name for `compiler-scratch` throughout this guide, including cleanup.

The running guest can still write to the disk. The `VM` column in `roost volume list` should still show the ID of `compiler`. When it's safe to interrupt the guest, restart it and check again.

```sh
roost vm restart compiler
roost -o json volume show compiler-scratch
```

Wait for `status.attachedTo` to be `null` before reusing or deleting the volume.

## Reuse the cache on another VM

When you're finished with `compiler`, turn off deletion protection and delete it. **This deletes every disk the VM still owns**, including `root` and any `extra` disk you added. The separately created `build-cache` and the detached `compiler-scratch` both survive.

```sh
roost vm set compiler --protected off
roost vm delete compiler
roost -o json volume show build-cache
```

Once `status.attachedTo` is `null`, you can use `--disk cache=volume:build-cache` again to attach it to another VM on this host. For a shared setup, [choose the host](/docs/placement/) that holds the volume and stay in the same project.

## Boot a retained system disk

If you kept [`builds-root`](/docs/virtual-machines/#stop-or-delete-a-vm), check that it's free and on the same node as `build-cache`. Use the name you recorded after deleting `builds`. Skip this section if you didn't keep the disk.

```sh
roost -o json volume show builds-root
```

Roost boots from `root` by default. Use the existing system as `root` and attach `build-cache` alongside it. Leave out `--agent on`, user details and SSH keys. They can cause [cloud-init to reconfigure the existing guest](/docs/guest-agent/#booting-an-existing-volume).

```sh
roost vm create restored --disk root=volume:builds-root \
  --disk cache=volume:build-cache --network none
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

To give the cache another 10 GiB, check that it's detached and preview the **new total size**.

```sh
roost -o json volume show build-cache
roost volume set build-cache --size 30G --dry-run
```

If the ID matches your volume, `status.attachedTo` is `null` and the preview looks right, run `roost volume set build-cache --size 30G`. **You can't shrink it again.**

For a VM-owned disk, preview the new total size with `roost vm set my-first-vm --disk root=12G --dry-run`. On macOS, stop the VM before applying the change. On Linux, check for `disk.grow` on the VM's backend in `roost node capabilities` before attempting live growth. You may also need to expand the partition and filesystem inside the guest.

## Delete a volume

**Deleting a volume destroys its contents.** Check its ID and attachment first. Preview deletion of the unused practice disk.

```sh
roost volume delete compiler-scratch --dry-run
```

If the preview succeeds and you no longer need the data, delete the volume and check the list.

```sh
roost volume delete compiler-scratch
roost volume list
```

Repeat these checks for `build-cache` and `builds-root` if you're finished with them. A retained system disk can keep its [base image](/docs/images/#retire-an-image) in use.

## Put a pool on a separate drive

On a single host you can [add a storage pool on a second drive](/docs/storage-pools/#put-a-pool-on-a-separate-drive). Select it with `--storage` when you create the volume.
