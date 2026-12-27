---
title: A dedicated appliance
description: Try a complete Roost node in QEMU or prepare a dedicated host to join an existing fleet.
---

An appliance turns a machine into a dedicated VM host. You manage the node through the API from another computer. The appliance has no interactive login, SSH server or package manager.

## Try it in QEMU

On a Linux machine with KVM and Nix flakes, run the appliance in a VM.

```sh
nix run github:luizribeiro/berth#appliance-vm
```

The program prints login instructions. It keeps its disk and keys under `$XDG_STATE_HOME/berth/appliance-vm` between runs.

To try a complete fleet, use `nix run github:luizribeiro/berth#fleet-demo`. It starts a home node, a relay and three appliances. This demo needs 9 GB of memory and a systemd user session. It removes its data when it ends.

## Prepare a physical node

Use an x86_64 machine with UEFI, wired Ethernet, DHCP and a dedicated disk of at least 8 GB. The first boot expands to use the disk.

```sh
nix build github:luizribeiro/berth#appliance-image
ls result
```

Write the resulting raw image to the entire target disk with a disk imaging tool. **This overwrites the existing system and data on that disk.** Verify the device and back up anything you need before writing.

## Join an existing fleet

On an administrator's machine, run `berth fleet invite node`. On a separate FAT USB drive labeled `BERTH-SEED`, save a file named `berth.seed` at the root. Replace the placeholder with the one-time invite.

```toml
joinToken = "PASTE_THE_INVITE_HERE"

[node]
name = "cellar"
```

This configuration makes outbound connections. For direct inbound access, add `listen.iroh` under `[node]` with a stable address and UDP port. See [Your first fleet](/docs/fleet/#give-each-node-an-address).

Boot the machine with the USB drive attached. Watch the console for its addresses, fleet and any errors reading the seed. Verify membership with `berth node list` from the administrator's device. Remove the drive once provisioning finishes. Treat it as sensitive even if the appliance deleted the file.

## Update or roll back

A system update reboots the node and its VMs. Schedule the interruption and update one host at a time. On an administrator's computer, use a fleet authority key trusted by that appliance.

```sh
nix build github:luizribeiro/berth#appliance-update --out-link update
berth node update cellar update --authority-key authority.pem
```

The node tries the new system and falls back if it fails its startup checks. To return to the previous system manually, run `berth node rollback cellar`. This leaves the data in `/var`, including VM disks, unchanged.

The appliance remembers the update authorities from when it first joined. Rotating a fleet authority doesn't replace those trusted keys on an installed appliance. The data partition is unencrypted, so keep physical control of the machine.
