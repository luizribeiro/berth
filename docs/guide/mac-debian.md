---
title: Verify a Debian boot on Apple silicon
description: Have Debian report its boot ID on the serial console, check disk persistence and optionally import a local image for QEMU.
---

This optional exercise uses the `debian-13` image from [your first VM](/docs/start/#apple-silicon) and a second VM, `proof`. You'll verify from inside Debian that the disk survives a cold restart, even without SSH.

If you already have the ARM64 image file and want to try QEMU/HVF, [import it on a separate node](#import-a-local-file-with-qemuhvf) first.

## Check your Mac

Use a private login on Apple silicon with trusted guests. The image worker requires Darwin 27. Run `uname -r` and look for `27.` at the start. The worker refuses other kernels, including newer ones, until their limits are verified.

The standard node package includes the confined worker. Keep it beside `roostd` and [check the startup diagnostics](/docs/troubleshooting/#a-node-wont-accept-or-expand-an-image) if the node refuses a download. A fleet user limited to public download addresses can't pull on macOS because the node can't verify local routes. Ask the owner to pull the image or use an authorized local import.

## Check the disk

Use the shell where you downloaded or imported Debian.

```sh
roost -o json image show debian-13
roost node capabilities
roost storage capabilities
```

Look for `spec.arch` of `aarch64` and `status.state` of `ready`. For this image, `status.size` is the 339,214,336-byte download and `status.virtualSize` is the 3,221,225,472-byte disk (3 GiB). The backend needs `disk.materialize` and the pool needs `storage.import-qcow2` and `storage.materialize`. If any are missing, [check the image worker](/docs/troubleshooting/#a-node-wont-accept-or-expand-an-image).

The `arm64-linux-v1` profile tells Roost to make an independent raw disk and boot it with EFI. Keep space for the download, the expanded disk and the VM's writable copy. Sparse files can use less physical space.

## Leave a message for the second boot

Check that `proof` is unused. The dash in `--user-data -` reads the cloud-init configuration from the block below. On each EFI boot Debian writes the saved and current boot IDs to the serial console.

```sh
roost vm create proof --image debian-13 \
  --profile arm64-linux-v1 --user-data - <<'YAML'
#cloud-config
write_files:
  - path: /var/lib/cloud/scripts/per-boot/roost-proof
    permissions: '0755'
    content: |
      #!/bin/sh
      set -eu
      modprobe virtio_console 2>/dev/null || true
      test -d /sys/firmware/efi
      boot=$(cat /proc/sys/kernel/random/boot_id)
      file=/var/lib/roost-first-boot
      if [ ! -f "$file" ]; then
        echo "$boot" > "$file"
        sync
      fi
      echo "Roost EFI first=$(cat "$file") now=$boot" > /dev/hvc0
YAML
roost vm start proof
```

Allow up to five minutes for the first message. The log can be empty until then. Repeat this command until the IDs appear.

```sh
roost vm log proof | grep 'Roost EFI'
```

The first time, `first` and `now` match. Stop the VM completely and boot it again.

```sh
roost vm stop proof
roost vm start proof
```

Repeat the second command until the new message appears, then compare both boots.

```sh
roost vm log proof --previous | grep 'Roost EFI'
roost vm log proof | grep 'Roost EFI'
```

The `first` ID should be unchanged and `now` should be different. These commands **delete the test VM and its disk** while keeping `web` and the image. Skip the stop command if it's already stopped.

```sh
roost vm stop proof
roost vm set proof --protected off
roost vm delete proof
```

## Can I SSH in?

This example has no network or agent. Adding `--ssh-key` when creating a different VM can authorize a key, but SSH still needs a route to a running SSH server. Use either `--user-data` or `--ssh-key` in a create command.

On VZ, offline `roost vm ssh` worked with a separately installed ARM64 [guest agent](/docs/guest-agent/) and an authorized key. The Mac package doesn't install the agent for you. HVF has no agent channel or port forwarding. A serial console still needs a guest configured for console login.

## Import a local file with QEMU/HVF

Image handling runs on the node. Both VZ and QEMU/HVF can use the expanded disk. This example pairs a local import with QEMU on a new instance. The [first VM guide](/docs/start/) uses an HTTPS download with VZ.

[Open a fresh shell](/docs/start/#open-a-shell) and choose an unused instance so that your first VM can stay where it is.

```sh
unset ROOST_CONTEXT ROOST_BUNDLE ROOST_NODE_CONFIG ROOST_RELAY_ONLY
export ROOST_INSTANCE=mac-import
```

Use a signed `qemu-system-aarch64` with the `com.apple.security.hypervisor` entitlement and matching ARM64 EFI firmware. Each firmware file must be 64 MiB. If you already have a [QEMU bundle](/docs/macos/#choose-a-backend-for-other-guests), check that its `vmm-proxy` comes from the same node package as `roostd`. Export the absolute bundle path as `ROOST_BUNDLE`. Otherwise, replace the QEMU installation path below and check the firmware filenames.

```sh
qemu=/absolute/path/to/qemu
bin=$(dirname "$(realpath "$(command -v roostd)")")
runtime=$(mktemp -d "$HOME/roost-hvf.XXXXXXXX")
export ROOST_BUNDLE="$runtime/bundle.toml"
cat > "$ROOST_BUNDLE" <<EOF
vz = "$bin/roost-vz"
vmm-proxy = "$bin/roost-vmm-proxy"
qemu = "$qemu/bin/qemu-system-aarch64"
ovmf-code = "$qemu/share/qemu/edk2-aarch64-code.fd"
ovmf-vars = "$qemu/share/qemu/edk2-arm-vars.fd"
EOF
```

Keep the bundle and its files in place for future starts. Save the [Debian ARM64 image](https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-arm64-20261217-2695.qcow2) as `$HOME/Downloads/debian-arm64.qcow2`. The CLI checks the digest before uploading it.

```sh
roost local start --instance mac-import --backend qemu
roost --timeout 180s image import debian-13 "$HOME/Downloads/debian-arm64.qcow2" \
  --sha256 8027754de5a5838fbc511e142a4f9727e9477e77e61c531e52e29d6276c34ea9 \
  --arch aarch64
```

[Check the disk](#check-the-disk) and run the same boot exercise in this shell. After deleting `proof`, preview image deletion with `roost image delete debian-13 --dry-run`. To **remove the imported image** and stop this separate service, run

```sh
roost image delete debian-13
roost local stop --instance mac-import
```

The file in Downloads stays on your Mac.
