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

### Before you upgrade

**Plan for a fresh instance.** The node refuses to start if the database contains VM records outside schema 10 or operation records outside schema 9. Earlier builds routinely wrote schemas 9 and 8 respectively. Even a node with no VMs left can have old operations. There is no automatic migration.

Using the original build, finish any moves, copy the data you need outside Roost and run `roost vm stop NAME` for each VM. This also prevents host autostart. A running VM keeps its original proxy. If you switch to a different control protocol while the VM is running, Roost loses control of it and a host shutdown can cut power to the guest.

Review saved [contexts](/docs/connections/), scripts and `ROOST_CONTEXT` before issuing commands. The names `local` and `system` always point to this computer, even if a deleted fleet once used that name.

VMs and backups created with a VM profile may not load. Remove `--profile` from your scripts and `placement.profile` from your manifests.

## Run as your own user

On Linux and macOS, [follow the first VM guide](/docs/start/#open-a-shell). `nix shell .` provides the client and the node for the lifetime of the shell. Your VM data lives outside it, under `~/.local/state/roost/default` by default. Roost remembers the node as the `local` [context](/docs/connections/), so new shells need no settings. After a reboot, the next command offers to start it, or run `roost local start`.

On Linux your account needs read and write access to `/dev/kvm` and a working systemd user session. VMs normally stop when your last session ends. Enable systemd lingering to keep user services alive after logout. Roost can resume VMs according to their [power settings](/docs/virtual-machines/#decide-when-it-runs).

On macOS the service runs under launchd. [Check the Mac requirements](/docs/macos/#check-your-mac) if you're bringing your own boot disk or kernel.

### If you already use Roost

With a saved fleet, a system service or `ROOST_CONTEXT` or `ROOST_INSTANCE` set, commands keep going there and nothing offers to start a node. Run `roost context list` to see where that is. To use a node of your own instead, start it and select it.

```sh
unset ROOST_CONTEXT ROOST_INSTANCE ROOST_RELAY_ONLY
roost local start
roost context use local
```

Before you follow the first VM guide, check `roost image list` and `roost vm list`. If an image named `debian-13` or a VM named `web` exists, choose an unused instance name such as `trial`. Run these commands in the shell you opened for the guide.

```sh
unset ROOST_CONTEXT ROOST_RELAY_ONLY
export ROOST_INSTANCE=trial
roost local start
roost context show
```

Stay in this shell through cleanup. In a new shell, repeat the commands above and check the instance name before deleting anything. In later guides, keep `ROOST_INSTANCE=trial`, omit `--context local` and replace `roost/default/` in paths with `roost/trial/`.

### In scripts and CI

Roost only asks questions at a terminal. Start the node first, then name it in each command or once for the whole job.

```sh
unset ROOST_CONTEXT ROOST_RELAY_ONLY
export ROOST_INSTANCE=default
roost local start
roost vm list
```

## Manage an existing fleet

On the computer you'll use to manage the fleet, install [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes) and open a shell with just the CLI. The package supports x86_64 and ARM64 Linux and Apple silicon Macs.

```sh
nix shell .#roost
```

### Log in with the CLI

Ask [a fleet administrator](/docs/fleet/#log-in-on-a-laptop) to send you a single-use device invite privately. Run `roost login -` and paste the invite at the prompt. On a fresh device, login saves the connection as `home` and selects it. Run `roost --context home node list` to check your access. See [Fleets](/docs/fleets/) to add hosts and devices.

## Check the local service

On the host, run `roost local status` to check the default user instance. On Linux its socket is at `$XDG_RUNTIME_DIR/roost/default/api.sock`. On [macOS](/docs/macos/#use-an-existing-efi-volume) the service and CLI discover a private runtime directory automatically. The system service uses `/run/roost/api.sock`. See [daemon commands](/docs/daemon/) for other instances and foreground use.

## Shut down a user instance

Leave the service running for the next guides. When you're done, `roost local stop` stops the service and leaves running VMs alone. To stop the VMs too, run this instead. Add `--instance NAME` for a named instance.

```sh
roost local stop --stop-vms
```

On Linux, **adding `--purge` deletes the instance's state and disks**. This option is unavailable on macOS. Disks stored in separately configured directories on the host remain. Check [storage pools](/docs/storage-pools/) before deciding what to keep.
