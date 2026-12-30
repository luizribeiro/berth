---
title: Images
description: Choose a Linux cloud image, download or import it, and find out which disks still need it.
---

An image is the starting point for a VM's disk. Several VMs can share one download. Each writes to its own disk.

## Choose an image

For the [first VM](/docs/start/) workflow, use a trusted Linux cloud image that boots with UEFI. Check three things before downloading.

- **Architecture.** Match the publisher's build to `guest arch` in `roost node capabilities`. Choose amd64 for `x86_64` or arm64 for `aarch64`. The `--arch` flag records your choice.
- **Disk format.** Use raw or standalone, unencrypted qcow2 v3. Check `roost storage capabilities` for `storage.import-raw` or `storage.import-qcow2` on the destination pool. A Mac expands qcow2 to raw and needs `storage.materialize` too.
- **Guest setup.** Look for cloud-init with NoCloud and vendor data enabled so Roost can supply the login key and [guest agent](/docs/guest-agent/). For SSH, the image also needs an SSH server.

Roost's Linux tests cover SSH and guest commands on Debian and Alpine, and agent installation on Fedora. On Apple silicon the SSH example uses ARM64 Debian with Apple's Virtualization framework. For NixOS, you can [build an image with the agent included](/docs/nixos/#build-a-guest-image).

## Download an image

The node downloads the file over HTTPS. Use the publisher's URL and SHA-256 digest for the same release. See [a complete example](/docs/start/#download-an-image), or replace `URL` and `DIGEST` below. The download and local import examples both use an x86_64 image. Pick one method and check that `base` is free with `roost image list`.

```sh
roost image pull base URL --sha256 DIGEST --arch x86_64
```

## Use a local image

To upload a file from the computer running the CLI, choose an unused name and supply its path and architecture. Add `--sha256 DIGEST` to verify the file before upload.

```sh
roost image import base ./cloud.qcow2 --arch x86_64
```

Both commands infer qcow2 from `.qcow2` and raw from `.raw` or `.iso`. For a file like `cloud.img`, specify its actual format with `--format raw` or `--format qcow2`. Use `--storage POOL` to choose a storage pool.

## Check the result

Run `roost image show base` with your image name. After a timeout, check for `downloading` or `verifying` before retrying. If verification failed, recheck the URL and digest against the publisher's release.

A `ready` image has passed inspection. To check that it boots and accepts commands, [create a VM](/docs/start/#create-the-vm) with `--image base` and try `vm exec`.

If Roost refuses an image, check the pool's `WHY NOT` column in `roost storage capabilities`.

- **Isolation unavailable.** Check the daemon's startup log. On a Mac, `uname -r` must start with `27.` and the packaged image worker must be beside `roostd`.
- **Expansion failed.** Check free space for the full disk. Use a clean qcow2 v3 image with standard L2 entries and uncompressed or DEFLATE data, or try a verified raw image.

## Choose a version

Roost records the image digest at VM creation. To pin a specific version, use `--image sha256:DIGEST` with all 64 characters of `spec.sha256` from `roost -o json image show base`.

Test an update under a separate name first. To update `base`, repeat the pull or import with that name and the new contents. Once ready, new VMs get the update. Existing disks keep their original base.

## Convert and export an image

Exporting copies the original image. To include changes made inside a VM, use a [backup](/docs/backups/).

If `base` is already raw, run `roost image export base base.raw`. For qcow2, convert it to raw first. Check for `storage.convert` and `storage.export` on the pool and leave room for the expanded disk and the exported file.

```sh
roost image convert base --format raw --as base-raw
roost image export base-raw base.raw
```

Compare the digest printed at export with `sha256sum base.raw` on Linux or `shasum -a 256 base.raw` on macOS. For raw to qcow2, use `--format qcow2` and a fresh name. Neither command overwrites an existing destination.

## Retire an image

Preview removal before deleting a name. On a fleet, check the receiving host and pool first. Other projects can use the same image.

```sh
roost image delete base --dry-run
```

If a VM still references the image, match `status.usedBy` in `roost -o json image show base` to IDs in `roost vm list`. You can only see VMs you have permission to read.

Even after deleting the VM, a [retained volume](/docs/storage/) can still read unchanged blocks from the image. Detaching it leaves that dependency in place and can block deletion of the last name.

Once the preview succeeds and you're finished with the image, run `roost image delete base`. Space may stay in use while another name or disk needs the contents.
