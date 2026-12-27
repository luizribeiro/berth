---
title: Images
description: Verify a downloaded or uploaded image, choose an exact version and check which disks still need it.
---

An **image** supplies the starting contents of a disk. Each VM writes to its own disk. With a **qcow2 overlay**, the disk stores only changes and reads unchanged blocks from the image. That lets several VMs share one download. It also means a disk can still need the image after you delete its VM.

## Check the Debian image

Use the [local user instance](/docs/start/#start-a-node) where you created `web`. If you skipped the download, [pull Debian by URL and digest](/docs/start/#get-a-debian-image) first. The node downloads the file and checks its SHA-256 digest against the one you supplied.

```sh
berth image list
berth -o json image show debian-13
```

Look for `ready` on your node. The list shortens the digest. Compare the full `spec.sha256` with the publisher's value. If verification failed, check the exact release and URL before retrying with the trusted digest.

Image names belong to a node and can be shared across [projects](/docs/projects/). A [storage pool](/docs/storage-pools/) holds the files on that node. In a fleet, [check which node has the image](/docs/fleet/) before changing it.

## Use a local image

This step is optional. Choose a trusted x86_64 Linux cloud image that boots with UEFI, the VM's firmware. A persistent VM's virtual network card gives the guest access to the internet and your local network by default. To boot offline, add `--network none` to `vm create`.

Replace `./debian.qcow2` with the path on the computer running the CLI. Choose an unused name. If you have a published digest, add `--sha256` and that value to check the file before upload.

```sh
berth image import local-debian ./debian.qcow2
berth -o json image show local-debian
```

The CLI recognizes `.qcow2`, `.raw` and `.iso`. For other file extensions, supply the actual format with `--format qcow2` or `--format raw`.

## Choose a version

At creation Roost records the digest behind `--image debian-13`. To request exact contents yourself, use `--image sha256:DIGEST`, replacing `DIGEST` with all 64 characters from `spec.sha256`.

For a trial upgrade, import or pull the new release under a separate name and check that it boots. To update a name you manage, repeat the import or pull with that name and the new file or URL and digest. Check that the new version is ready. Future VMs using the name get the new contents. Existing disks keep their old base.

## Convert and export an image

An image holds the starting contents of a disk. To take the changes you've made inside `web` with you, use an [encrypted backup](/docs/backups/). To share the original Debian image as a standalone raw file, check `berth storage capabilities` for `storage.convert` and choose a fresh image name and output path. Allow space for two full copies of the converted image on the node and one on the computer running the CLI.

```sh
berth image convert debian-13 --format raw --as debian-raw
berth image show debian-raw
berth image export debian-raw debian.raw
sha256sum debian.raw
```

Compare the file's digest with the one printed at export. Conversion also works in the other direction with `--format qcow2`. Neither operation overwrites an existing destination.

When finished, `berth image delete debian-raw` removes the new name from the node. Your exported file and the original `debian-13` image remain.

## Retire an image

Keep `debian-13` for later guides. Use it to practice checking dependencies without deleting anything.

```sh
berth -o json image show debian-13
berth vm list
berth volume list
berth image delete debian-13 --dry-run
```

Match the IDs in `status.usedBy` to the VM list. You only see VMs you can read. Expect the preview to fail while `web` depends on this image.

Even if the VM list is empty, [retained volumes](/docs/storage/) can block removal of the last name for the content. The preview reports blockers. Repeat it after each change.

Leave the image in place while you need any dependent disks. Stopping a VM or detaching a volume preserves its data and its dependency. If you imported `local-debian` just for practice, preview its removal separately.

```sh
berth image delete local-debian --dry-run
```

Once the preview succeeds and you're finished with that name, remove it and check the result.

```sh
berth image delete local-debian
berth image list
```

Several names can share one file. Space may stay in use while another name or disk needs the contents.
