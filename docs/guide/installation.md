---
title: Installation
description: Choose a Linux or macOS host, a NixOS service, a dedicated appliance or a client-only installation.
---

To run VMs locally, install both `berthd` and the `berth` CLI. To manage a remote host, you only need the CLI.

Choosing between Linux and a Mac? [Compare the three backends](/docs/backends/) before installing.

If you've followed [Your first virtual machine](/docs/start/), you're ready to [work with VMs](/docs/virtual-machines/).

| What you have | Where to start |
| --- | --- |
| A Linux workstation with KVM | [User session](#run-as-your-own-user) |
| A standalone NixOS host or fleet node | [System service](/docs/nixos/) |
| A spare x86_64 machine dedicated to running VMs | [Appliance](/docs/appliance/) |
| An Apple silicon Mac to host ARM64 Linux guests | [macOS user service](/docs/macos/) |
| A laptop that will control another machine | [CLI only](#manage-an-existing-fleet) |

For automatic startup at boot, use the NixOS system service. It runs each VM under a separate account.

## Check your version

These guides cover Roost 0.1.0-rc.2. Compare `berth --version` and `berthd --version` on the host. Keep the CLI, daemon and runtime helpers on the same release. The GitHub commands below follow the default branch. For a specific release, run `nix shell .#berth-dist .#berth-node-dist` in the matching source checkout.

## Run as your own user

On x86_64 Linux with systemd, install [Nix](https://nixos.org/download/) and [enable flakes](https://wiki.nixos.org/wiki/Flakes). Your user account needs read and write access to `/dev/kvm`. This path works on distributions that meet those requirements, including Debian and Fedora.

```sh
nix shell github:luizribeiro/berth#berth-dist github:luizribeiro/berth#berth-node-dist
```

[Check the tool versions](#check-your-version) in the new shell. Then clear any saved connection selected through `BERTH_CONTEXT` and use your local instance named `default`.

```sh
unset BERTH_CONTEXT
export BERTH_INSTANCE=default
berthd user up
berth vm list
```

The first build compiles Roost from source. Nix makes the programs available for the lifetime of the shell. Your VM data lives outside it, under `~/.local/state/berth/default` by default.

VMs run as you and normally stop when your last session ends. Enable systemd lingering to keep user services alive after logout. After reboot, run `berthd user up` again. Roost can resume VMs according to their [power settings](/docs/virtual-machines/#decide-when-it-runs). Set `BERTH_INSTANCE` in each shell where you'll manage this instance.

Check that the OpenSSH client is installed with `ssh -V`, then [download Debian](/docs/start/#get-a-debian-image).

## Manage an existing fleet

On the computer you'll use to manage the fleet, open a shell with just the CLI. The Nix package supports x86_64 and ARM64 Linux and Apple silicon Macs.

```sh
nix shell github:luizribeiro/berth#berth-dist
```

### Log in with the CLI

Ask [a fleet administrator](/docs/fleet/#log-in-on-a-laptop) to send you a single-use device invite privately. Run `berth login -` and paste the invite at the prompt. On a fresh device, login saves the connection as `home`. Run `berth --context home node list` to check your access. See [Fleets](/docs/fleets/) to add hosts and devices.

## Check the local service

On the host, run `berthd user status` to check the default user instance. On Linux its socket is at `$XDG_RUNTIME_DIR/berth/default/api.sock`. On [macOS](/docs/macos/#use-an-existing-efi-volume) the service and CLI discover a private runtime directory automatically. The system service uses `/run/berth/api.sock`. See [daemon commands](/docs/daemon/) for other instances and foreground use.

## Shut down a user instance

Leave the service running for the next guides. When you're done, `berthd user down` stops the service and leaves running VMs alone. To stop the VMs too, run these commands in the shell where you selected the instance.

```sh
berthd user down --stop-vms
unset BERTH_INSTANCE
```

On Linux, **adding `--purge` deletes the instance's state and disks**. This option is unavailable on macOS. Disks stored in separately configured directories on the host remain. Check [storage pools](/docs/storage-pools/) before deciding what to keep.
