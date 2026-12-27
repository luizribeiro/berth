---
title: A dedicated appliance
description: Try a complete Roost node in QEMU or prepare a dedicated host to join an existing fleet.
---

An appliance turns a machine into a dedicated VM host. You manage the node from another computer through Roost's API, the interface used by the CLI. A physical machine can [join your existing fleet](#join-an-existing-fleet) or [start a new one](#start-a-new-fleet-from-a-seed). Review [fleet setup](/docs/fleet/) and [key custody](/docs/recovery/) before either path. The appliance has no interactive login, SSH server or package manager.

## Try it in QEMU

QEMU provides the virtual hardware for this trial. On a Linux machine with KVM and Nix flakes, run the appliance in a VM.

```sh
nix run github:luizribeiro/berth#appliance-vm
```

The program prints login instructions. It keeps its disk and keys under `$XDG_STATE_HOME/berth/appliance-vm` between runs.

To try a complete fleet, use `nix run github:luizribeiro/berth#fleet-demo`. It starts a home node to manage membership, a relay to carry traffic and three appliances. This demo needs 9 GB of memory and a systemd user session. It removes its data when it ends.

## Prepare a physical node

Use an x86_64 machine with UEFI, wired Ethernet, DHCP and a dedicated disk of at least 8 GB. The first boot expands to use the disk. The data partition is unencrypted, so keep physical control of the machine.

```sh
nix build github:luizribeiro/berth#appliance-image
ls result
```

**Imaging overwrites the existing system and data on the target disk.** Verify the device and back up anything you need. Then use a disk imaging tool to write the raw image to the entire target disk.

## Join an existing fleet

A **seed** is the configuration the appliance reads on first boot. This example adds a new host named `loft`. Its default outbound-only connection needs a [fleet relay](/docs/architecture/#set-up-a-relay). For direct connections, use a stable LAN address and UDP port.

On the device with the fleet authority key, run `berth --context home fleet invite node --authority-key /media/primary/authority.pem`, substituting the correct context and key path. On a separate FAT USB drive labeled `BERTH-SEED`, save a file named `berth.seed` at the root. Replace the placeholder with the one-time invite.

```toml
joinToken = "PASTE_THE_INVITE_HERE"

[node]
name = "loft"
```

This configuration makes outbound connections. For direct inbound access, add `listen.iroh` under `[node]` with a stable address and UDP port. See [Your first fleet](/docs/fleet/#give-each-node-an-address).

Boot the machine with the USB drive attached. Watch the console for its addresses, fleet and any errors reading the seed. Verify membership with `berth node list` from the administrator's device. Remove the drive once provisioning finishes. Treat it as sensitive even if the appliance deleted the file.

## Start a new fleet from a seed

For a first node, omit `joinToken`. Give the node a reachable `listen.iroh` address. Under `[node.fleet.admins.alice]`, set `authority` and `devices.laptop` to the administrator's **public** authority and device keys. Keep the private keys off the appliance. Follow the login instructions on its console.

## Update or roll back

An **update authority** is a key the appliance trusts to approve a system update. The appliance remembers the update authorities from when it first joined. Rotating a fleet authority doesn't replace those trusted keys on an installed appliance.

A system update reboots the node and its VMs. Schedule the interruption and update one host at a time. On an administrator's computer, use a fleet authority key trusted by that appliance.

```sh
nix build github:luizribeiro/berth#appliance-update --out-link update
berth node update loft update --authority-key authority.pem
```

The node tries the new system and falls back if it fails its startup checks. To return to the previous system manually, run `berth node rollback loft`. Rollback keeps the data in `/var`, including VM disks. It won't undo writes a guest has made.

Inspect `berth node list -o json` before and after the update. The `os` fields report the installed version, whether the system is read-only and whether the integrity checker (dm-verity) detected damaged blocks.
