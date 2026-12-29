---
title: Installation
description: Choose a Linux or macOS host, a NixOS service, a dedicated appliance or a client-only installation.
---

To run VMs locally, install both `roostd` and the `roost` CLI. To manage a remote host, you only need the CLI.

[Compare hosts](/docs/backends/) for networking and guest access.

| What you have | Where to start |
| --- | --- |
| x86_64 Linux with KVM or an Apple silicon Mac with Darwin 27 | [Run Debian under your own account](/docs/start/) |
| A standalone NixOS host or fleet node | [System service](/docs/nixos/) |
| A spare x86_64 machine dedicated to running VMs | [Appliance](/docs/appliance/) |
| An Apple silicon Mac with a bootable ARM64 volume or kernel | [macOS user service](/docs/macos/) |
| A laptop that will control another machine | [CLI only](#manage-an-existing-fleet) |

For automatic startup at boot, use the NixOS system service. It runs each VM under a separate account. Use trusted images and guests on every host. Keep people who don't trust each other's workloads on separate hosts.

## Check your version

These guides cover Roost 0.1.0-rc.2. Compare `roost --version` and `roostd --version` on the host. Keep the CLI, daemon and runtime helpers on the same release. Run the Nix commands in these guides from the root of the [matching source checkout](/releases/).

## Run as your own user

On Linux and macOS, [open a shell and start your node](/docs/start/#open-a-shell). Nix makes the programs available for the lifetime of the shell. Your VM data lives outside it, under `~/.local/state/roost/default` by default. Set `ROOST_INSTANCE` in each shell where you'll manage this instance. After reboot, run `roostd user up` again.

On Linux your account needs read and write access to `/dev/kvm` and a working systemd user session. VMs normally stop when your last session ends. Enable systemd lingering to keep user services alive after logout. Roost can resume VMs according to their [power settings](/docs/virtual-machines/#decide-when-it-runs).

On macOS the service runs under launchd. [Check the Mac requirements](/docs/macos/#check-your-mac) if you're bringing your own boot disk or kernel.

## Manage an existing fleet

On the computer you'll use to manage the fleet, install [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes) and open a shell with just the CLI. The package supports x86_64 and ARM64 Linux and Apple silicon Macs.

```sh
nix shell .#roost
```

### Log in with the CLI

Ask [a fleet administrator](/docs/fleet/#log-in-on-a-laptop) to send you a single-use device invite privately. Run `roost login -` and paste the invite at the prompt. On a fresh device, login saves the connection as `home`. Run `roost --context home node list` to check your access. See [Fleets](/docs/fleets/) to add hosts and devices.

## Check the local service

On the host, run `roostd user status` to check the default user instance. On Linux its socket is at `$XDG_RUNTIME_DIR/roost/default/api.sock`. On [macOS](/docs/macos/#use-an-existing-efi-volume) the service and CLI discover a private runtime directory automatically. The system service uses `/run/roost/api.sock`. See [daemon commands](/docs/daemon/) for other instances and foreground use.

## Shut down a user instance

Leave the service running for the next guides. When you're done, `roostd user down` stops the service and leaves running VMs alone. To stop the VMs too, run these commands in the shell where you selected the instance.

```sh
roostd user down --stop-vms
unset ROOST_INSTANCE
```

On Linux, **adding `--purge` deletes the instance's state and disks**. This option is unavailable on macOS. Disks stored in separately configured directories on the host remain. Check [storage pools](/docs/storage-pools/) before deciding what to keep.
