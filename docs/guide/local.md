---
title: Local services and upgrades
description: Check the local daemon, use a separate instance for a script or test, and prepare for an upgrade.
---

Roost runs a node (`roostd`) under your account. Its default instance stores VM data in `~/.local/state/roost/default`. The CLI remembers this node as the `local` [context](/docs/connections/).

On Linux, systemd normally stops user services and VMs when your last session ends. Enable lingering for your account if they need to keep running. On macOS, launchd manages the service. After a reboot, start the node with `roost local start`. The VM's [run strategy](/docs/virtual-machines/#decide-when-it-runs) determines whether it starts again.

For automatic startup at host boot, use the [NixOS system service](/docs/nixos/). It runs each VM under a separate account.

## Check the local service

On the host, run `roost local status` to check the default user instance. On Linux its socket is at `$XDG_RUNTIME_DIR/roost/default/api.sock`. On [macOS](/docs/macos/#use-an-existing-efi-volume) the service and CLI discover a private runtime directory automatically. The system service uses `/run/roost/api.sock`. See [daemon commands](/docs/daemon/) for other instances and foreground use.

## Shut down a user instance

`roost local stop` stops the service and leaves running VMs alone. To stop the VMs too, run this instead. Add `--instance NAME` for a named instance.

```sh
roost local stop --stop-vms
```

On Linux, **adding `--purge` deletes the instance's state and disks**. This option is unavailable on macOS. Disks stored in separately configured directories on the host remain. Check [storage pools](/docs/storage-pools/) before deciding what to keep.

## Select a local instance

If you already manage a fleet or use a system service, run `roost context list` to check where commands go. To switch to your own local node, clear any overrides, start the service and select it as the default.

```sh
unset ROOST_CONTEXT ROOST_INSTANCE ROOST_RELAY_ONLY
roost local start
roost context use local
```

For a separate set of VMs and images, choose an unused instance name. This also works in scripts where Roost can't prompt you to start a node.

```sh
unset ROOST_CONTEXT ROOST_RELAY_ONLY
export ROOST_INSTANCE=trial
roost local start
roost context show
```

The variable applies to this shell. In a new terminal, set it again before working with these VMs. Omit `--context local` in examples because an explicit context overrides the variable. Replace `roost/default/` in paths with `roost/trial/`.

## Check your version

These guides cover Roost 0.1.0-rc.2. Compare `roost --version` and `roostd --version` on the host. Keep the CLI, daemon and runtime helpers on the same release. Run the Nix commands in these guides from the root of the [matching source checkout](/releases/).

## Before you upgrade

**Plan for a fresh instance.** The node refuses to start if the database contains VM records outside schema 10 or operation records outside schema 9. Earlier builds routinely wrote schemas 9 and 8 respectively. Even a node with no VMs left can have old operations. There is no automatic migration.

Using the original build, finish any moves, copy the data you need outside Roost and run `roost vm stop NAME` for each VM. This also prevents host autostart. A running VM keeps its original proxy. If you switch to a different control protocol while the VM is running, Roost loses control of it and a host shutdown can cut power to the guest.

Review saved [contexts](/docs/connections/), scripts and `ROOST_CONTEXT` before issuing commands. The names `local` and `system` always point to this computer, even if a deleted fleet once used that name.

VMs and backups created with a VM profile may not load. Remove `--profile` from your scripts and `placement.profile` from your manifests.
