---
title: Run Linux on Apple silicon
description: Set up a macOS user service, boot an ARM64 Linux kernel and connect to its console.
---

An Apple silicon Mac can host ARM64 Linux guests. If you just want to control a Linux server from your Mac, [install the CLI](/docs/installation/#manage-an-existing-fleet) and skip the host setup.

This guide boots a small Linux system directly with Apple's Virtualization framework (**VZ**). You'll need two files from a trusted ARM64 Linux build. The **kernel** starts Linux. The **initramfs** supplies its initial filesystem and the programs that run at boot.

## Check your Mac

Use macOS 13 or later with Command Line Tools and [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes). Open a terminal in your login session. From the root of the [matching source checkout](/docs/installation/#check-your-version), run

```sh
nix shell .#berth-dist .#berth-node-dist
```

In that shell, check the processor, hardware virtualization support and the signed VZ helper.

```sh
uname -m
sysctl kern.hv_support
berth-vz probe
```

Look for `arm64`, hardware support of `1` and a successful probe with CPU and memory limits. Keep the helper and the other programs from the node package together.

## Prepare the guest

Use an uncompressed ARM64 Linux `Image` with virtio block and console drivers. Choose an initramfs that can boot entirely in memory and provides a shell on `hvc0`, the virtual console. A distribution installer that needs an external root disk won't work for this exercise. An x86_64 Debian cloud image needs a [Linux host](/docs/start/).

Put your files at `$HOME/guests/arm64/Image` and `$HOME/guests/arm64/initrd` or substitute their absolute paths below. Use a fresh instance called `mac-lab`. The short private runtime path keeps the local socket within the macOS path limit.

```sh
umask 077
unset BERTH_CONTEXT BERTH_RELAY_ONLY BERTH_NODE_CONFIG
export BERTH_INSTANCE=mac-lab
export XDG_STATE_HOME="$HOME/.local/state"
export XDG_RUNTIME_DIR="$HOME/.run"
mkdir -p "$XDG_RUNTIME_DIR" "$HOME/.config/berth/mac-lab"
export BERTH_BUNDLE="$HOME/.config/berth/mac-lab/bundle.toml"
bin=$(cd "$(dirname "$(command -v berthd)")" && pwd -P)
```

A **runtime bundle** tells the node where to find the virtual machine software and boot files. Use a new file. The following command replaces any existing file at that path. Keep the files it names available and unchanged while your VMs use them.

```sh
cat > "$BERTH_BUNDLE" <<EOF
vz = "$bin/berth-vz"
vmm-proxy = "$bin/berth-vmm-proxy"
kernel = "$HOME/guests/arm64/Image"
initrd = "$HOME/guests/arm64/initrd"
EOF
```

## Start a user node

The macOS service manager, **launchd**, runs the node and each VM as separate jobs in your login session. Keep using the same shell.

```sh
berthd user up --backend vz
berthd user status
berth node capabilities
```

Check the VZ column for `aarch64` and `boot.direct-kernel`. If the backend is blocked, read the reason below the table and check `$XDG_STATE_HOME/berth/mac-lab/node.log`.

## Boot Linux and open the console

Create `lab` with a blank 1 GiB disk, no network card and manual startup. The VM boots from the kernel and initramfs in the bundle. Files you write to the in-memory filesystem disappear when you stop it.

```sh
berth vm create lab --file - <<'JSON'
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
berth vm start lab
berth vm console lab
```

In the guest, run `uname -m` and look for `aarch64`. Press **Ctrl+]** and then **.** to return to the Mac. If the guest has already stopped, read its boot messages with `berth vm log lab`.

## Choose a backend for other guests

A **backend** supplies the virtual hardware. Apple silicon also supports QEMU with Apple's Hypervisor framework (**HVF**). The bundle above enables VZ only. To enable both, stop your guests and run `berthd user down` before changing the backend order. Keep your original bundle. Copy it to a fresh path and set `BERTH_BUNDLE` to the new file.

Supply a signed `qemu-system-aarch64` with HVF support and its matching ARM64 firmware. Set `qemu`, `ovmf-code` and `ovmf-vars` in the new bundle to their absolute paths. Each firmware file must be 64 MiB. Start the node with `berthd user up --backend vz,qemu`. Check `berth node capabilities` for the features available on your Mac.

| Feature | VZ | QEMU with HVF |
| --- | --- | --- |
| Boot | Direct Linux kernel or EFI firmware | EFI firmware |
| Network | Offline or one NAT interface with `--reach all` | Offline |
| Guest commands | Requires a working ARM64 [guest agent](/docs/guest-agent/) and virtual socket support | Use the serial console |
| Storage | Independent raw disks | Independent raw disks |

NAT lets the guest share the Mac's network connection. With `--reach all` it can also reach the host and local network. Use that setting only for trusted guests. Port forwards and restricted network policies are unavailable here. The Mac node also lacks the image inspector needed for image downloads and imports.

If nix-darwin manages your host, the `darwinModules.berth` module can run the daemon and apply [declared resources](/docs/declarative/) for the primary user. Keep that instance separate from any you start with `berthd user up`.

## Clean up

Stop the guest. To **delete the VM and its disk**, check its name and turn off deletion protection.

```sh
berth vm stop lab
berth vm set lab --protected off
berth vm delete lab
berthd user down
```

This leaves your kernel, initramfs and bundle in place. Exit the shell to clear the instance and runtime settings. The remaining single-host exercises use the [Debian VM on Linux](/docs/start/).
