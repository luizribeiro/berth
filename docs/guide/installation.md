---
title: Installation
description: Choose a Linux or macOS host, a NixOS service, a dedicated appliance or a client-only installation.
---

To run VMs locally, install both `roostd` and the `roost` CLI. To manage a remote host, you only need the CLI.

Choosing between Linux and a Mac? [Compare the three backends](/docs/backends/) before installing.

If you've followed [Your first virtual machine](/docs/start/), you're ready to [work with VMs](/docs/virtual-machines/).

| What you have | Where to start |
| --- | --- |
| A Linux workstation with KVM | [User session](#run-as-your-own-user) |
| A standalone NixOS host or fleet node | [System service](/docs/nixos/) |
| A spare x86_64 machine dedicated to running VMs | [Appliance](/docs/appliance/) |
| An Apple silicon Mac with a bootable ARM64 volume or kernel | [macOS user service](/docs/macos/) |
| An Apple silicon Mac where you want to download Debian | [Opt-in image worker](/docs/mac-debian/) |
| A laptop that will control another machine | [CLI only](#manage-an-existing-fleet) |

For automatic startup at boot, use the NixOS system service. It runs each VM under a separate account. Use trusted images and guests on every host. Keep people who don't trust each other's workloads on separate hosts.

## Check your version

These guides cover Roost 0.1.0-rc.2. Compare `roost --version` and `roostd --version` on the host. Keep the CLI, daemon and runtime helpers on the same release. Run the Nix commands in these guides from the root of the [matching source checkout](/releases/).

### Upgrading from Berth

Install the CLI and node packages together. Use `roost` for the CLI and `roostd` for the daemon. The old commands still work. For shell settings, change the prefix from `BERTH_` to `ROOST_` on `CONTEXT`, `INSTANCE`, `RELAY_ONLY`, `BUNDLE` and `NODE_CONFIG`. Remove the old settings from your shell profile. Once both `ROOST_CONTEXT` and `ROOST_INSTANCE` are unset, the CLI can pick up an old `BERTH_CONTEXT` again. [Check the destination](/docs/connections/#switch-destinations) before changing a VM.

Roost still uses the same state directories, sockets and systemd units, including on new installations. Leave paths such as `~/.local/state/berth/default` in place.

For Nix, you can keep the name of your flake input. Use `nixosModules.roost` or `darwinModules.roost` with `services.roost`. For a guest, use `nixosModules.roost-guest` and `services.roost-guest`. Keep the same instance and storage settings.

Before taking your first [snapshot](/docs/snapshots/), make a separate [backup](/docs/backups/). The RC1 daemon cannot read snapshot history if you downgrade.

## Run as your own user

On x86_64 Linux with systemd, install [Nix](https://nixos.org/download/) and [enable flakes](https://wiki.nixos.org/wiki/Flakes). Your user account needs read and write access to `/dev/kvm`. This path works on distributions that meet those requirements, including Debian and Fedora.

```sh
nix shell .#roost-dist .#roost-node-dist
```

[Check the tool versions](#check-your-version) in the new shell. Then clear any saved connection selected through `ROOST_CONTEXT` and use your local instance named `default`.

```sh
unset ROOST_CONTEXT BERTH_CONTEXT BERTH_INSTANCE
export ROOST_INSTANCE=default
roostd user up
roost vm list
```

The first build compiles Roost from source. Nix makes the programs available for the lifetime of the shell. Your VM data lives outside it, under `~/.local/state/berth/default` by default.

VMs run as you and normally stop when your last session ends. Enable systemd lingering to keep user services alive after logout. After reboot, run `roostd user up` again. Roost can resume VMs according to their [power settings](/docs/virtual-machines/#decide-when-it-runs). Set `ROOST_INSTANCE` in each shell where you'll manage this instance.

Check that the OpenSSH client is installed with `ssh -V`, then [download Debian](/docs/start/#get-a-debian-image).

## Manage an existing fleet

On the computer you'll use to manage the fleet, open a shell with just the CLI. The Nix package supports x86_64 and ARM64 Linux and Apple silicon Macs.

```sh
nix shell .#roost-dist
```

### Log in with the CLI

Ask [a fleet administrator](/docs/fleet/#log-in-on-a-laptop) to send you a single-use device invite privately. Run `roost login -` and paste the invite at the prompt. On a fresh device, login saves the connection as `home`. Run `roost --context home node list` to check your access. See [Fleets](/docs/fleets/) to add hosts and devices.

## Check the local service

On the host, run `roostd user status` to check the default user instance. On Linux its socket is at `$XDG_RUNTIME_DIR/berth/default/api.sock`. On [macOS](/docs/macos/#use-an-existing-efi-volume) the service and CLI discover a private runtime directory automatically. The system service uses `/run/berth/api.sock`. See [daemon commands](/docs/daemon/) for other instances and foreground use.

## Shut down a user instance

Leave the service running for the next guides. When you're done, `roostd user down` stops the service and leaves running VMs alone. To stop the VMs too, run these commands in the shell where you selected the instance.

```sh
roostd user down --stop-vms
unset ROOST_INSTANCE BERTH_INSTANCE
```

On Linux, **adding `--purge` deletes the instance's state and disks**. This option is unavailable on macOS. Disks stored in separately configured directories on the host remain. Check [storage pools](/docs/storage-pools/) before deciding what to keep.
