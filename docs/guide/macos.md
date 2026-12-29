---
title: Boot an existing disk or kernel on Apple silicon
description: Boot an installed ARM64 system from a volume or use a temporary Linux shell on Apple silicon.
---

Choose what to boot on your Apple silicon Mac.

- **Debian from a download.** [Follow the first VM guide](/docs/start/). This requires Darwin 27. You'll keep a full Linux disk across restarts.
- **An existing EFI volume.** [Start VZ with the packaged defaults](#use-an-existing-efi-volume) and boot the installed guest.
- **A temporary shell.** [Boot a Linux kernel and initramfs](#prepare-the-guest) to work at the serial console.

To manage a remote server from your Mac, [install just the CLI](/docs/installation/#manage-an-existing-fleet).

The steps below boot disks and kernels you already have. Image pull, import and conversion have [stricter requirements](/docs/mac-debian/#check-your-mac). A node that doesn't meet them refuses those operations, but the steps here still work. Use a private login and trusted guests.

## Check your Mac

Use macOS 13 or later with Command Line Tools and [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes). Open a terminal in your login session. From the root of the [matching source checkout](/docs/installation/#check-your-version), run

```sh
nix shell .
```

In that shell, check the processor, hardware virtualization support and the signed VZ helper.

```sh
uname -m
sysctl kern.hv_support
roost-vz probe
```

Look for `arm64`, hardware support of `1` and a successful probe with CPU and memory limits. Keep the helper and the other programs from the node package together.

### Use an existing EFI volume

The Mac package includes a runtime bundle for Apple's Virtualization framework (VZ). It can install the Linux [guest agent](/docs/guest-agent/) on new cloud images. Roost normally preserves the system on an existing volume.

In a fresh shell, start the node that owns your volume and select it. For an instance named `default` using the standard paths, run

```sh
unset ROOST_CONTEXT ROOST_INSTANCE
roost local start
roost context use local
roost volume list
```

The daemon finds its bundle and sets up a private socket automatically. If you configured a custom `XDG_RUNTIME_DIR` or `ROOST_BUNDLE`, keep using those settings. With a bootable volume, [skip to EFI boot](#start-from-the-volume).

## Prepare the guest

Use an uncompressed ARM64 Linux `Image` with virtio block and console drivers. Choose an initramfs that can boot entirely in memory and provides a shell on `hvc0`, the virtual console. A distribution installer that needs an external root disk won't work for this exercise. An x86_64 Debian cloud image needs a [Linux host](/docs/start/).

If you have a static ARM64 Linux BusyBox binary, you can build the temporary root filesystem from the source checkout. Put the binary at `$HOME/guests/arm64/busybox` and use a fresh output path. The resulting console opens a root shell.

```sh
unset ROOST_GUEST_AGENT
scripts/macos/fixtures/initrd "$HOME/guests/arm64/busybox" "$HOME/guests/arm64/initrd"
```

Put your files at `$HOME/guests/arm64/Image` and `$HOME/guests/arm64/initrd` or substitute their absolute paths below. Use a fresh instance called `mac-lab`. Direct boot needs a custom bundle to locate the two files.

```sh
umask 077
unset ROOST_CONTEXT ROOST_RELAY_ONLY ROOST_NODE_CONFIG ROOST_INSTANCE XDG_RUNTIME_DIR
export ROOST_INSTANCE=mac-lab
mkdir -p "$HOME/.config/roost/mac-lab"
export ROOST_BUNDLE="$HOME/.config/roost/mac-lab/bundle.toml"
bin=$(dirname "$(realpath "$(command -v roostd)")")
```

Point Roost at the runtime helpers and boot files. **This command overwrites `$ROOST_BUNDLE`**, so check that the path is unused. Keep the files it names available and unchanged while your VMs use them.

```sh
cat > "$ROOST_BUNDLE" <<EOF
vz = "$bin/roost-vz"
vmm-proxy = "$bin/roost-vmm-proxy"
kernel = "$HOME/guests/arm64/Image"
initrd = "$HOME/guests/arm64/initrd"
EOF
```

## Start a user node

Start the service in the same shell. macOS runs it and each VM as separate launchd jobs in your login session.

```sh
roost local start --instance mac-lab --backend vz
roost local status --instance mac-lab
roost node capabilities
```

Check the VZ column for `aarch64` and `boot.direct-kernel`. If the backend is blocked, read the reason below the table and check `~/.local/state/roost/mac-lab/node.log` under the default state directory.

## Boot Linux and open the console

Create `lab` with a blank 1 GiB disk, no network card and manual startup. The VM boots from the kernel and initramfs in the bundle. Files you write to the in-memory filesystem disappear when you stop it.

```sh
roost vm create lab --file - <<'JSON'
{
  "arch": "aarch64",
  "firmware": {"kind": "linux"},
  "memory": {"mib": 1024},
  "disks": {"root": {"source": "blank", "size": 1}},
  "agent": {"install": "off"},
  "runStrategy": "manual",
  "nics": {}
}
JSON
roost vm start lab
roost vm console lab
```

In the guest, run `uname -m` and look for `aarch64`. Press **Ctrl+]** and then **.** to return to the Mac. If the guest has already stopped, read its boot messages with `roost vm log lab`.

## Choose a backend for other guests

The bundle above enables VZ only. To also run guests with QEMU and Apple's Hypervisor framework (HVF), stop your guests and run `roost local stop --instance mac-lab`. Copy the original bundle to a fresh path and set `ROOST_BUNDLE` to the new file.

Supply a signed `qemu-system-aarch64` with HVF support and its matching ARM64 firmware. Set `qemu`, `ovmf-code` and `ovmf-vars` in the new bundle to their absolute paths. Each firmware file must be 64 MiB. Start the node with `roost local start --instance mac-lab --backend vz,qemu`. Check `roost node capabilities` for the features available on your Mac.

Use `--backend qemu` at VM creation to require QEMU or `--prefer-backend qemu` to allow a fallback. Changing the service's backend order leaves existing VMs on their original backend.

[Compare the backends](/docs/backends/) before choosing a network. QEMU/HVF runs offline. VZ can use a single NAT interface with `--reach all`. **This gives the guest access to the Mac and the LAN.** Use it only for trusted guests. With an ARM64 agent running in a VZ guest, [connect to a guest service](/docs/networking/) even offline.

## Boot an installed system

Both backends can start Linux from a [volume](/docs/storage/) on the Mac. If you already have an ARM64 EFI volume called `bootdisk`, skip to the boot command below.

To prepare one, you'll need an ARM64 installer that runs entirely from an initramfs and can install to a blank virtio disk. The temporary shell above doesn't include an installer. Check `roost volume list` first. Choose an unused name and enough space for the installation.

```sh
roost volume set bootdisk --size 10G
```

Use the installer's kernel and initramfs for direct boot. To change boot files, stop your guests and run `roost local stop --instance mac-lab`. Copy the current bundle to an unused path and point `ROOST_BUNDLE` at the copy. Update only `kernel` and `initrd` there. Leave the original files intact. Restart the same instance with `roost local start --instance mac-lab --backend vz` or your previous backend order if you enabled both.

Attach the blank volume to a disposable VZ guest.

```sh
roost vm create installer --backend vz --file - <<'JSON'
{
  "arch": "aarch64",
  "firmware": {"kind": "linux"},
  "memory": {"mib": 2048},
  "disks": {"root": {"source": {"volume": "bootdisk"}}},
  "agent": {"install": "off"},
  "runStrategy": "manual",
  "nics": {}
}
JSON
roost vm start installer
roost vm console installer
```

**Install only to the new blank volume.** Include the fallback loader `EFI/BOOT/BOOTAA64.EFI`, virtio block drivers and a root filesystem mounted by UUID or label.

After installation, leave the console. Delete only the installer VM. The separately created volume survives deletion.

```sh
roost vm stop installer
roost vm set installer --protected off
roost vm delete installer
roost volume show bootdisk
```

Check that the volume is free. If you changed the bundle, stop the service, restore the previous `ROOST_BUNDLE` and restart the service with the backends you want.

### Start from the volume

Substitute the name of your installed volume for `bootdisk`. Check that `portable` is unused. To boot the installed system on VZ, run

```sh
roost vm create portable --backend vz --disk root=volume:bootdisk \
  --network none --agent off --run-strategy manual
roost vm start portable
roost vm console portable
```

VZ can't provide the default network or restart policy for a VM on an existing volume, so this command sets both. `--agent off` lets you switch the VM to HVF later. Use `--backend qemu` for HVF. For console access on both backends, configure the guest for `hvc0` and `ttyAMA0`. For backups or moves, [clone the stopped VM](/docs/virtual-machines/#clone-a-stopped-vm) to get a copy that owns its disks.

## Switch an installed guest between backends

A guest must [meet the requirements](/docs/portability/#change-the-backend) to switch. The options you used for `portable` work on both backends. Check the guest's EFI fallback loader before switching. The direct-kernel `lab` VM can't switch. The `web` VM from the first guide can't switch to HVF because HVF has no channel for its guest agent.

Stop `portable` on VZ before previewing a switch to QEMU on the same Mac. Start and stop it first if it has pending changes. The preview can't check the loader inside the guest.

```sh
roost vm stop portable
roost vm compatibility portable
roost vm switch-backend portable --to qemu --dry-run
```

**Switching replaces EFI variables, including custom boot entries.** Check the fallback loader and back up the guest first. If the preview succeeds and you're ready to reset EFI, run

```sh
roost vm switch-backend portable --to qemu --reset-efi
roost vm start portable
roost vm show portable
```

To return to VZ, stop the VM and repeat the preview and switch with `--to vz`. This resets EFI again. To change hosts, see [moving an ARM64 guest](/docs/portability/#move-a-portable-arm64-guest).

## Run with nix-darwin

The `darwinModules.roost` module generates the bundle and applies [declared resources](/docs/declarative/) as the primary user. Set `services.roost.stateHome` to a private directory owned by that user and leave `node.localAdmins` empty. The runtime directory is automatic. If you override `services.roost.runtimeDir`, use a short, separate path and set `XDG_RUNTIME_DIR` to match in the client shell. Use a different instance from any you start with `roost local start`.

## Clean up

To **delete the temporary `lab` VM and its disk**, check its name and turn off deletion protection. Skip the stop command if it's already stopped.

```sh
roost vm stop lab
roost vm set lab --protected off
roost vm delete lab
roost local stop --instance mac-lab
```

This leaves your kernel, initramfs and bundle in place. Exit the shell to clear the instance and runtime settings. With [Debian on VZ](/docs/start/#apple-silicon), you can try the [guest agent](/docs/guest-agent/) and [connect to guest services](/docs/networking/). Exercises that require a network card use Linux.
