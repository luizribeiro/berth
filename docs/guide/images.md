---
title: Images
description: Verify a downloaded or uploaded image, choose an exact version and check which disks still need it.
---

On Linux you can boot several VMs from the same Debian download. Each writes to its own disk. Before you replace or delete the image, check which disks still depend on it.

Stock Linux nodes use a guarded native image worker. Stock macOS nodes refuse image pull, import and conversion, including for raw files. They can [boot an installed disk or a kernel directly](/docs/backends/#get-to-a-shell).

The experimental Nix package `roost-node-wasmi-images` enables image intake on Apple Silicon and provides an alternative worker on x86-64 and ARM64 Linux. Follow the [Apple Silicon Debian walkthrough](/docs/mac-debian/) for the tested macOS setup. To try the worker on Linux, open a shell from the same checkout with `nix shell .#roost .#roost-node-wasmi-images` and start a fresh user instance. Keep the daemon and its worker in the same package.

Use trusted images and guests. A matching digest identifies the input from the publisher. The disk contents still require your trust.

## Check the Debian image

Use the [local user instance](/docs/start/#start-a-node) where you created `web`. If you skipped the download, [pull Debian by URL and digest](/docs/start/#get-a-debian-image) first. The node downloads the file over HTTPS and requires a matching SHA-256 digest. The download uses the node's network connection.

```sh
roost image list
roost -o json image show debian-13
```

Look for `ready` on your node. The list shortens the digest. Compare the full `spec.sha256` with the publisher's value. If verification failed, check the exact release and URL before retrying with the trusted digest.

## Use a local image

Choose a trusted UEFI Linux cloud image for the host architecture. Use `--arch x86_64` or `--arch aarch64` to record the guest architecture explicitly. Add `--network none` to `vm create` for an offline guest.

Run `roost storage capabilities` on the node that will receive the image. Look for `storage.import-raw` or `storage.import-qcow2` in the receiving pool. Check `storage.materialize` as well if you plan to create an independent raw disk from the image. Add `--storage POOL` to pull or import into a named pool.

Replace `./debian.qcow2` with the path on the computer running the CLI. Choose an unused name. If you have a published digest, add `--sha256` and that value to check the file before upload.

```sh
roost image import local-debian ./debian.qcow2
roost -o json image show local-debian
```

The CLI infers qcow2 from `.qcow2` and raw from `.raw` or `.iso`. For other file extensions, supply the actual format with `--format qcow2` or `--format raw`.

## Choose a version

When you create a VM with `--image debian-13`, Roost records the digest behind that name. To pin a version yourself, use `--image sha256:DIGEST`, replacing `DIGEST` with all 64 characters from `spec.sha256`.

For a trial upgrade, import or pull the new release under a separate name and check that it boots. To update a name you manage, repeat the import or pull with that name and the new file or URL and digest. Check that the new version is ready. Future VMs using the name get the new contents. Existing disks keep their old base.

## Convert and export an image

Export `debian-13` as a standalone raw file to share the original image. To include changes you've made inside `web`, use an [encrypted backup](/docs/backups/).

Check `roost storage capabilities` for `storage.convert` and choose a fresh image name and output path. Check the node's image size limit and leave room for staging and output at the expanded size, plus the export on the computer running the CLI.

Expansion to raw requires clean, standalone qcow2 v3 with standard L2 entries and uncompressed or DEFLATE data. Zstandard expansion is unavailable. A qcow2 image can pass inspection and still fail expansion. The [image troubleshooting steps](/docs/troubleshooting/#a-node-wont-accept-or-expand-an-image) cover common failures.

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
