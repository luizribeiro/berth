---
title: Installation
description: Choose between a user session on Linux, a NixOS system service, a dedicated appliance, and a client-only installation.
---

Choose where you'll run VMs. Roost currently uses `berth` for the CLI, `berthd` for the daemon, and `berth` in its Nix package names.

| What you have | Where to start |
| --- | --- |
| A Linux workstation with KVM | [User session](#run-as-your-own-user) |
| A NixOS server | [System service](/docs/nixos/) |
| A spare x86_64 machine with a dedicated disk | [Appliance](/docs/appliance/) |
| A laptop that will control another machine | [CLI only](#manage-an-existing-fleet) |

## Run as your own user

On x86_64 Linux with systemd, install [Nix](https://nixos.org/download/) and [enable flakes](https://wiki.nixos.org/wiki/Flakes). Your user account needs read and write access to `/dev/kvm`. This path works on distributions that meet those requirements, including Debian and Fedora.

```sh
nix shell github:luizribeiro/berth#berth-dist github:luizribeiro/berth#berth-node-dist
```

Inside the new shell, start the daemon and select it.

```sh
unset BERTH_CONTEXT
export BERTH_INSTANCE=default
berthd user up
berth vm list
```

The first build compiles Roost from source. Nix makes the programs available for the lifetime of the shell. Your VM data lives outside it, under `~/.local/state/berth/default` by default.

In a user session, VMs run as you. They stop when your last session ends unless systemd lingering is enabled for your account. After a reboot, run `berthd user up` again. VMs that were running before the reboot start again. Set `BERTH_INSTANCE` in each shell where you'll manage this instance.

Continue with [the Debian image download](/docs/start/#get-a-debian-image).

## Manage an existing fleet

You only need the CLI on this computer. Ask a fleet administrator for a device invite, then open a shell.

```sh
nix shell github:luizribeiro/berth#berth-dist
```

### Log in with the CLI

Run `berth login -` and paste the invite at the prompt. Then run `berth node list` to check your access. See [Fleets](/docs/fleet/) for adding machines and devices.

## Shut down a user instance

`berthd user down` leaves running VMs alone. To stop the VMs too, run this in the shell where you selected the instance.

```sh
berthd user down --stop-vms
unset BERTH_INSTANCE
```

Adding `--purge` removes the instance's state and disks. Disks in pools with their own external paths remain. Check [storage](/docs/storage/) before deciding what to keep.
