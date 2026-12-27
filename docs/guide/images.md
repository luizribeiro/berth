---
title: Images
description: Verify a downloaded or uploaded image, choose an exact version and check which disks still need it.
---

On Linux you can boot several VMs from the same Debian download. Each writes to its own disk. Before you replace or delete the image, check which disks still depend on it.

On a Mac, [boot an installed disk or a kernel directly](/docs/backends/#get-to-a-shell). The Mac host can't import or pull images, including raw files.

## Check the Debian image

Use the [local user instance](/docs/start/#start-a-node) where you created `web`. If you skipped the download, [pull Debian by URL and digest](/docs/start/#get-a-debian-image) first. The node downloads the file and checks its SHA-256 digest against the one you supplied.

```sh
roost image list
roost -o json image show debian-13
```

Look for `ready` on your node. The list shortens the digest. Compare the full `spec.sha256` with the publisher's value. If verification failed, check the exact release and URL before retrying with the trusted digest.

## Use a local image

To bring your own image, choose a trusted x86_64 Linux cloud image that boots with UEFI. By default a persistent VM can reach the internet and your local network. To boot offline, add `--network none` to `vm create`.

Replace `./debian.qcow2` with the path on the computer running the CLI. Choose an unused name. If you have a published digest, add `--sha256` and that value to check the file before upload.

```sh
roost image import local-debian ./debian.qcow2
roost -o json image show local-debian
```

The CLI recognizes `.qcow2`, `.raw` and `.iso`. For other file extensions, supply the actual format with `--format qcow2` or `--format raw`.

## Choose a version

When you create a VM with `--image debian-13`, Roost records the digest behind that name. To pin a version yourself, use `--image sha256:DIGEST`, replacing `DIGEST` with all 64 characters from `spec.sha256`.

For a trial upgrade, import or pull the new release under a separate name and check that it boots. To update a name you manage, repeat the import or pull with that name and the new file or URL and digest. Check that the new version is ready. Future VMs using the name get the new contents. Existing disks keep their old base.

## Convert and export an image

Export `debian-13` as a standalone raw file to share the original image. To include changes you've made inside `web`, use an [encrypted backup](/docs/backups/).

Check `roost storage capabilities` for `storage.convert` and choose a fresh image name and output path. Allow space for two full copies of the converted image on the host and one on the computer running the CLI.

```sh
roost image convert debian-13 --format raw --as debian-raw
roost image show debian-raw
roost image export debian-raw debian.raw
sha256sum debian.raw
```

Compare the file's digest with the one printed at export. Conversion also works in the other direction with `--format qcow2`. Neither operation overwrites an existing destination.

When finished, `roost image delete debian-raw` removes the new name from the node. Your exported file and the original `debian-13` image remain.

## Retire an image

Keep `debian-13` for later guides. Use it to practice checking dependencies without deleting anything.

```sh
roost -o json image show debian-13
roost vm list
roost volume list
roost image delete debian-13 --dry-run
```

Match the IDs in `status.usedBy` to the VM list. You only see VMs you can read. Expect the preview to fail while `web` depends on this image.

A qcow2 overlay stores only changes and reads unchanged blocks from the image. Even after deleting the VM, [retained volumes](/docs/storage/) can block removal of the image's last name. The preview reports what still depends on it.

Stopping a VM or detaching a volume leaves that dependency in place. If you imported `local-debian` just for practice, preview its removal separately.

```sh
roost image delete local-debian --dry-run
```

Once the preview succeeds and you're finished with that name, remove it and check the result.

```sh
roost image delete local-debian
roost image list
```

Several names can share one file. Space may stay in use while another name or disk needs the contents.

On a [shared fleet](/docs/fleet/), check the host and [storage pool](/docs/storage-pools/) before removing an image. Its name is local to that host and other [projects](/docs/projects/) can use it too.
