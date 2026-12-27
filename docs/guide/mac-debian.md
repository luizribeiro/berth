---
title: Boot Debian on a Mac
description: Pull or import a Debian 13 ARM64 cloud image with the optional image worker and check what survives a cold restart.
---

Boot Debian twice and watch the second boot read a file left by the first. The VM stays offline. You'll see the result in its boot log without needing a guest login.

This uses the **opt-in Wasmi image worker**. The standard Mac package can [boot a volume you already have or run a temporary shell](/docs/macos/). It can't pull, import or convert images.

## Check your Mac

Use a private login on Apple silicon with Command Line Tools and [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes). Run `uname -r`. The worker requires a Darwin release starting with `27.` and was tested on macOS 27.0.1. Use only trusted guests. The worker limits the image decoder, while the helper and VM processes run as you.

In a fresh terminal at the root of the [matching checkout](/releases/), run `nix flake show .`. Look for `roost-node-wasmi-images` under `aarch64-darwin`. This experimental package is only available in builds that include the worker. Open a shell with it and the CLI.

```sh
nix shell .#roost .#roost-node-wasmi-images
```

Use an unused instance named `mac-debian`. Stay in this shell for the rest of the guide. The digest below identifies the exact ARM64 download used for both backends.

```sh
unset ROOST_CONTEXT ROOST_BUNDLE ROOST_NODE_CONFIG ROOST_RELAY_ONLY
unset BERTH_CONTEXT BERTH_BUNDLE BERTH_NODE_CONFIG BERTH_RELAY_ONLY BERTH_INSTANCE
export ROOST_INSTANCE=mac-debian
url=https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-arm64-20261217-2695.qcow2
sha=8027754de5a5838fbc511e142a4f9727e9477e77e61c531e52e29d6276c34ea9
```

## Choose one way to get Debian

Image handling runs on the node, before a VM exists. These are the two tested combinations. Start with VZ unless you already use QEMU/HVF.

### Pull over HTTPS with VZ

As the local owner, start the node with Apple's Virtualization framework (VZ). Roost finds the packaged runtime automatically.

```sh
backend=vz
roostd user up
roost --timeout 180s image pull debian-13 "$url" --format qcow2 --arch aarch64 --sha256 "$sha"
```

A fleet user limited to public download addresses can't pull on macOS because the node can't verify the local routes. Ask the owner to pull the image or use an authorized local import.

[Continue to the disk check](#check-the-disk).

### Import a local file with QEMU/HVF

Use a signed `qemu-system-aarch64` with the `com.apple.security.hypervisor` entitlement and matching ARM64 EFI firmware. Each firmware file must be 64 MiB. If you already have a [QEMU bundle](/docs/macos/#choose-a-backend-for-other-guests), check that its `vmm-proxy` comes from the same node package as `roostd`. Export the absolute bundle path as `ROOST_BUNDLE`. Otherwise, replace the QEMU installation path below and check the firmware filenames.

```sh
qemu=/absolute/path/to/qemu
bin=$(cd "$(dirname "$(command -v roostd)")" && pwd -P)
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

Keep this bundle and its files in place for future starts. Put the file from `$url` at `$HOME/Downloads/debian-arm64.qcow2`. The CLI checks its digest before uploading it.

```sh
backend=qemu
roostd user up --backend qemu
roost --timeout 180s image import debian-13 "$HOME/Downloads/debian-arm64.qcow2" \
  --format qcow2 --arch aarch64 --sha256 "$sha"
```

## Check the disk

```sh
roost -o json image show debian-13
roost node capabilities
roost storage capabilities
```

Look for `spec.arch` of `aarch64` and `status.state` of `ready`. For this image, `status.size` is the 339,214,336-byte download and `status.virtualSize` is the 3,221,225,472-byte disk (3 GiB). The backend needs `disk.materialize` and the pool needs `storage.import-qcow2` and `storage.materialize`. If any are missing, [check the image worker](/docs/troubleshooting/#a-node-wont-accept-or-expand-an-image).

The `arm64-linux-v1` profile tells Roost to make an independent raw disk and boot it with EFI. Keep space for the download, the expanded disk and the VM's writable copy. Sparse files can use less physical space.

## Leave a message for the second boot

Debian runs this small cloud-init script on each boot. It saves the first boot ID on disk and prints both IDs on the serial console.

```sh
config=$(mktemp)
cat > "$config" <<'YAML'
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
```

Create a VM named `web` on your chosen backend. Manual startup lets you inspect the VM before it boots.

```sh
roost --timeout 180s vm create web --image debian-13 \
  --profile arm64-linux-v1 --backend "$backend" --memory 1G \
  --network none --agent off --run-strategy manual --user-data "$config"
roost vm show web
roost vm start web
```

`vm start` can return well before Debian finishes booting. In the VZ test, the message appeared after about two minutes on each boot. Allow up to five minutes before troubleshooting. Repeat this command until you see the `Roost EFI` line.

```sh
roost vm log web | grep 'Roost EFI'
```

The first time, `first` and `now` match. Stop the VM completely, then boot it again.

```sh
roost vm stop web
roost vm start web
```

Wait for the new log line and compare the two boots.

```sh
roost vm log web --previous | grep 'Roost EFI'
roost vm log web | grep 'Roost EFI'
```

The `first` ID should be unchanged and `now` should be different. Both tested backends kept the same root filesystem UUID and disk serial across the two boots.

## Can I SSH in?

This example has no network or agent. Adding `--ssh-key` when creating a different VM can authorize a key, but SSH still needs a route to a running SSH server. Use either `--user-data` or `--ssh-key` in a create command.

On VZ, offline `roost vm ssh` worked with a separately installed ARM64 [guest agent](/docs/guest-agent/) and an authorized key. The Mac package doesn't install the agent for you. HVF has no agent channel or port forwarding. A serial console still needs a guest configured for console login.

## Keep or delete the VM

To keep the disk, stop `web` and leave it in the same instance. To **delete the VM and its disk**, check the instance and name first. Skip the stop command if the VM is already stopped.

```sh
roost vm stop web
roost vm set web --protected off
roost vm delete web
roost image delete debian-13 --dry-run
```

If the preview succeeds and you're done with the image, remove it and stop the service.

```sh
roost image delete debian-13
roostd user down
```

The local QCOW2 file, if you imported one, stays in your Downloads folder. You can discard the temporary cloud-init file named by `$config`.
