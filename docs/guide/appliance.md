---
title: A dedicated appliance
description: Try Roost in QEMU or prepare a dedicated host to join a fleet or start one with your own keys.
---

Manage a dedicated host from another computer with the [Roost CLI](/docs/installation/#manage-an-existing-fleet). The appliance has no interactive login, SSH server or package manager.

Use x86_64 Linux with [Nix](https://nixos.org/download/) and [flakes enabled](https://wiki.nixos.org/wiki/Flakes) for demos, disk images and update builds.

## Try it in QEMU

Your account needs access to `/dev/kvm`.

```sh
nix run github:luizribeiro/berth#appliance-vm
```

In another terminal, follow the printed instructions to put the CLI on your path and log in. The demo keeps its disk and keys under `$XDG_STATE_HOME/berth/appliance-vm` between runs. Press Ctrl-C in the first terminal to shut it down.

For a home node, relay and three appliances, run `nix run github:luizribeiro/berth#fleet-demo`. This demo needs 9 GB of memory and a systemd user session. It removes its data when it ends.

## Prepare a physical node

Use an x86_64 machine with hardware virtualization, UEFI, wired Ethernet, DHCP and a dedicated disk of at least 8 GB. The first boot expands to use the disk. The data partition is unencrypted, so keep physical control of the machine.

On the x86_64 Linux build computer, build the image and locate the raw disk file.

```sh
nix build github:luizribeiro/berth#appliance-image
ls result
```

**Imaging overwrites the existing system and data on the target disk.** Verify the device and back up anything you need. Use a disk imaging tool to write the raw image to the whole disk. Wait to boot until you've prepared a seed.

## Choose one seed

On first boot, the appliance reads `berth.seed` from the root of a separate FAT USB drive labeled `BERTH-SEED`. Save one of these configurations there.

- [Join an existing fleet](#join-an-existing-fleet) with a single-use node invite from its administrator.
- [Start a new fleet](#start-a-new-fleet-from-a-seed) with two public keys generated on the administrator's computer.

Both examples use `loft`. Reserve a stable DHCP address, substitute it for `192.0.2.12` and allow UDP port 7845 from the administrator's computer and other nodes. An outbound-only setup without `listen.iroh` needs a [working relay](/docs/connections/#set-up-a-relay).

## Join an existing fleet

Use the administrator's laptop with the [`home` context](/docs/fleet/#choose-a-connection) and the fleet's private authority key. Verify that `loft` is unused. Issue the invite shortly before booting, substituting your key path.

```sh
berth --context home node list
berth --context home fleet invite node --authority-key /media/primary/authority.pem
```

Return the authority key to offline storage. Paste the invite into this seed. Keep it private until redeemed. It expires after an hour by default.

```toml
joinToken = "PASTE_THE_INVITE_HERE"

[node]
name = "loft"
listen.iroh = "192.0.2.12:7845"
```

Continue to [first boot](#first-boot).

## Start a new fleet from a seed

On a trusted administrator laptop with the CLI and OpenSSL 3, generate an authority key for membership and recovery and a device key for the first administrator, `alice`.

Use a fresh private directory on the laptop for the device key. Mount separate protected storage for the authority key and substitute an unused path below. Both locations must support owner-only file permissions (mode `600`). **These commands overwrite existing files.** Keep both private keys off the seed drive and appliance.

```sh
umask 077
openssl genpkey -algorithm EC -pkeyopt group:P-256 -out /media/primary/authority.pem
openssl genpkey -algorithm EC -pkeyopt group:P-256 -out device.pem
```

Export the public keys from these two files. Roost expects the compressed P-256 point, the final 33 bytes of this DER output, encoded as URL-safe Base64.

```sh
roost_public_key() {
  openssl ec -in "$1" -pubout -outform DER -conv_form compressed |
    tail -c 33 | openssl base64 -A | tr '/+' '_-'
  printf '\n'
}
roost_public_key /media/primary/authority.pem
roost_public_key device.pem
```

Check for two 44-character values. Paste the first as `authority` and the second as `devices.laptop`. Use only the keys you just exported. Their owners can control the fleet. Return the authority key to offline storage.

```toml
[node]
name = "loft"
listen.iroh = "192.0.2.12:7845"

[node.fleet.admins.alice]
authority = "AUTHORITY_PUBLIC_KEY"
devices.laptop = "DEVICE_PUBLIC_KEY"
```

## First boot

Boot from the imaged disk with the seed drive attached. Check the console for the node name, address, fleet ID and any seed errors. Remove the drive after provisioning. Treat it as sensitive even if the appliance erased the file. Once enrolled, the appliance ignores later seeds.

If you joined an existing fleet, run `berth --context home node list` on your laptop and confirm `loft` is online.

For a new fleet, work in the directory with `device.pem`. Replace `ADDRESS` with the complete [fleet address](/docs/connections/#log-in-with-a-registered-key) after `--at` on the console. Login makes `loft-fleet` the current context.

```sh
berth login --at ADDRESS --user alice --device-key device.pem --name loft-fleet
berth --context loft-fleet fleet status
berth --context loft-fleet node list
```

Compare the fleet ID with the console, the authority with your public key and the home node with `loft`. [Prepare a backup authority](/docs/recovery/#prepare-a-second-authority) using your new context.

## Update or roll back

The appliance trusts the authorities from its initial enrollment to approve updates. Rotating fleet authorities leaves installed appliances' trusted keys unchanged.

A system update reboots the node and its VMs. Schedule the interruption and update one host at a time. On an x86_64 Linux administrator computer with Nix and the CLI, use a fleet authority key trusted by that appliance. Substitute `loft-fleet` for `home` if you started a new fleet.

```sh
berth --context home --via loft node show loft -o json
nix build github:luizribeiro/berth#appliance-update --out-link update
berth --context home node update loft update --authority-key /media/primary/authority.pem
```

Wait for `loft` to come back online. Ask the appliance directly with `--via loft` because only that node can report its operating system status.

```sh
berth --context home --via loft node show loft -o json
```

Compare `status.os` before and after. Check the image version, `rootReadOnly` and the integrity check `verity`, which should report `ok`.

The node falls back if the new system fails startup checks. To return manually to the previous system, run `berth --context home node rollback loft` and check the system again after reboot. Rollback keeps the data in `/var`, including VM disks. It won't undo writes a guest has made.
