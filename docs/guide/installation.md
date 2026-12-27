---
title: Installation
description: Choose between a user session on Linux, a NixOS system service, a dedicated appliance, and a client-only installation.
---

The daemon (`berthd`) manages virtual machines on a host called a **node**. The command-line interface (`berth`) can run on that node or on a separate computer. Choose how to run the node below.

If you've just [started your first VM](/docs/start/), you're already running a user instance. You can skip ahead to [Projects](/docs/projects/).

| What you have | Where to start |
| --- | --- |
| A Linux workstation with KVM, Linux's virtualization facility | [User session](#run-as-your-own-user) |
| A NixOS server | [System service](/docs/nixos/) |
| A spare x86_64 machine dedicated to running VMs | [Appliance](/docs/appliance/) |
| A laptop that will control another machine | [CLI only](#manage-an-existing-fleet) |

A **system service** starts with the host. On NixOS it gives each VM a separate account. A **user instance** runs under your own account and depends on your login session. Use the system service if you need the host to start a VM automatically at boot.

## Run as your own user

On x86_64 Linux with systemd, install [Nix](https://nixos.org/download/) and [enable flakes](https://wiki.nixos.org/wiki/Flakes). Your user account needs read and write access to `/dev/kvm`. This path works on distributions that meet those requirements, including Debian and Fedora.

```sh
nix shell github:luizribeiro/berth#berth-dist github:luizribeiro/berth#berth-node-dist
```

Inside the new shell, clear any saved connection selected through `BERTH_CONTEXT` and use your local instance named `default`.

```sh
unset BERTH_CONTEXT
export BERTH_INSTANCE=default
berthd user up
berth vm list
```

The first build compiles Roost from source. Nix makes the programs available for the lifetime of the shell. Your VM data lives outside it, under `~/.local/state/berth/default` by default.

In a user session, VMs run as you. Normally they stop when your last session ends. The systemd option called **lingering** keeps your user services alive after logout. After a reboot, run `berthd user up` again. The daemon can resume previously running VMs according to their [power settings](/docs/virtual-machines/). Set `BERTH_INSTANCE` in each shell where you'll manage this instance.

Continue with [the Debian image download](/docs/start/#get-a-debian-image).

## Manage an existing fleet

A **fleet** is a set of nodes you control together. A **fleet user** is the account you use to manage them. A **device** identifies a computer acting for that user. A **device invite** is a single-use secret that authorizes a new device.

Ask a fleet administrator for an invite. On the computer you'll use to manage the fleet, open a shell with just the CLI. The Nix package supports x86_64 and ARM64 Linux and Apple silicon Macs.

```sh
nix shell github:luizribeiro/berth#berth-dist
```

### Log in with the CLI

A device invite lets this computer manage a fleet of hosts as a particular user. Get one privately from [a fleet administrator](/docs/fleet/#log-in-on-a-laptop). Run `berth login -` and paste the invite at the prompt. Login saves a **context**, the connection details and identity for that fleet. On a fresh device it defaults to `home`. Run `berth --context home node list` to check your access. See [Fleets](/docs/fleet/) for adding machines and devices.

## Check the local service

The remaining steps apply only on a host running its own daemon.

Run `berthd user status` to check the default instance. The CLI connects through a **Unix socket**, a local communication channel at `$XDG_RUNTIME_DIR/berth/default/api.sock`. The system service has its own socket at `/run/berth/api.sock`. See [daemon commands](/docs/daemon/) for other instances and foreground use.

## Shut down a user instance

This step is optional. Leave the instance running for the next guides.

`berthd user down` leaves running VMs alone. To stop the VMs too, run this in the shell where you selected the instance.

```sh
berthd user down --stop-vms
unset BERTH_INSTANCE
```

Adding `--purge` removes the instance's state and disks. Disks stored in separately configured directories on the host remain. Check [storage pools](/docs/storage-pools/) before deciding what to keep.
