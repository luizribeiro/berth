---
title: Working with VMs
description: Plan a VM, find its host, adjust its resources, and decide which disks to keep when you remove it.
---

Use the [local user instance](/docs/start/#start-a-node), the [`default` project](/docs/projects/) and the `debian-13` image from [Your first virtual machine](/docs/start/). Leave `web` running. We'll make a separate VM called `builds` and keep its system disk for later.

## Preview placement

**Placement** is the choice of node to run a VM. Even on a single node, it's useful to check whether a build machine will fit. A **dry run** shows the plan without creating anything.

A **virtual network card** connects a guest to a network. By default a persistent VM can reach the internet and your local network. Give this build machine no network card so we can inspect a copy offline later.

```sh
berth vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G \
  --network none --dry-run
```

To choose a specific node, use `--on` with a name from `berth node list`. A successful preview doesn't reserve capacity.

## Start a VM

Use the same SSH public key as for `web`.

```sh
berth vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G \
  --network none \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
berth vm list --project default
berth vm show builds
```

Check the node and phase in `vm show`. A running VM can still be booting. The [guest agent](/docs/guest-agent/) uses a separate channel to the host, so you can run `berth vm exec builds -- uname -a` or open a shell with `berth vm ssh builds` even offline. Allow a couple of minutes for first boot. Type `exit` to return to the host.

## Read the result

Each thing Roost manages is an **object**. To see the fields behind the table, ask for JSON.

```sh
berth -o json vm show builds
```

- `kind` tells you which type of object you're looking at.
- `metadata` identifies it. The ID stays with this VM. Deleting it and creating another `builds` gives the new VM a different ID. A **label** is a tag you choose, such as `team=tools`.
- `spec` is the configuration, including defaults for fields you left out. `vm show` marks where [defaults](/docs/settings/) came from.
- `status` shows what's happening. Compare `desiredPower` with `phase` to see whether the VM has reached the requested state. Check `agent` separately to see if the guest can accept commands.

A **generation** counts revisions to the configuration. `observedGeneration` tells you which revision the node has seen. Check `pendingRestart` for changes that need a restart. An **incarnation** identifies a single run of this VM. If it stopped, `lastStop` records why.

## Watch the boot process

The serial console shows boot messages even before the guest agent starts.

```sh
berth vm console builds
```

Press **Ctrl+]** and then **.** to disconnect. The VM keeps running.

To read the last 1 MiB of console output after a boot or crash, use `berth vm log builds`. Add `--previous` for the run before that. Rebooting the node or deleting the VM clears both logs.

## Share a busy CPU

**CPU weight** controls how competing VMs divide processor time. The usual weight is 100. Give a background build a quarter of that weight while the host is busy.

```sh
berth vm set builds --cpu-weight 25
```

This takes effect while the VM runs. When other VMs are idle, the build can use spare CPU time. See [How a node shares CPU time](/docs/architecture/#how-a-node-shares-cpu-time).

## Change settings

Use [`vm set`](/docs/reference/cli/vm/set/) for an existing VM. Preview a change with `--dry-run`, then repeat without that flag to apply it.

```sh
berth vm set builds --label team=tools --memory 4G --dry-run
```

For larger changes, `vm set --file` reads a JSON **patch** containing only the fields to change. Use `null` to remove an optional field. During creation, [`vm create --file`](/docs/reference/cli/vm/create/) takes a whole `spec` and explicit options win. Both commands accept `-` for standard input. To manage several objects together, use a [manifest](/docs/declarative/).

To change a VM's name, run `berth vm rename builds worker` after checking that `worker` is free. Compare its ID in `berth vm show worker`. The VM keeps its identity, permissions and keys. A guest using cloud-init can pick up the new hostname on its next boot. Rename it back with `berth vm rename worker builds` before continuing.

## Decide when it runs

`berth vm restart builds` shuts down the guest and starts it with the latest settings. By default the guest has 90 seconds to shut down before it loses power. Change this for future stops with `vm set builds --stop-timeout 5m` or for one stop with `vm stop builds --grace 5m`.

Use `vm stop --force` or `vm reset` only if you're prepared to lose unsaved work. The first cuts power. The second immediately resets the virtual hardware.

A **run strategy** controls when a new VM starts and what happens when its guest stops on its own. Set it with `--run-strategy` on `vm create` or `vm set`. An explicit `vm stop` keeps the VM off even with `always`.

| Strategy | At creation | After the guest stops |
| --- | --- | --- |
| `rerun-on-failure` (default) | Starts | Restart after failure. Stay off after a clean shutdown. |
| `always` | Starts | Restart even after a clean shutdown. |
| `manual` | Stopped | Wait for `vm start`. |
| `halted` | Stopped | Refuse `vm start` until you change the strategy. |

On a [user instance](/docs/installation/#run-as-your-own-user), run `berthd user up` after reboot. The daemon uses the run strategy to recover VMs that were running.

**Host autostart requires the system service.** On a [NixOS host](/docs/nixos/), `autostart.enabled` in the VM spec lets the host start a VM without waiting for the daemon. `autostart.order` sets the order, lowest first. Autostart is off by default and incompatible with `halted`.

To put a time limit on a new VM, choose `--stop-after 8h` to retain its files or `--delete-after 1h` to delete it with its new disks. Time runs from creation. See [sandboxes](/docs/sandboxes/) for examples.

## Pause without shutting down

Check `berth node capabilities` for `lifecycle.pause` on the backend that runs `builds`. If available, try pausing that VM. A **pause** holds the running guest in memory. The VM keeps its disks and reserved capacity. SSH and guest commands can't answer until it resumes.

```sh
berth -o json vm show builds
berth vm pause builds
berth vm show builds
berth vm resume builds
berth -o json vm show builds
```

Compare `status.incarnation` before and after. You're back in the same run. Resume a user pause before asking for a graceful stop. If the guest paused on its own, inspect the reason first. A disk fault or guest sleep needs a different remedy. If the node can't confirm the current run, wait for control to return and check `vm show`. After upgrading from an older runtime, schedule a stop and start so the VM picks up the new runtime.

## Clone a stopped VM

This step is optional. A **clone** gets its own copies of the disks, including any attached volumes. It needs space on the same node. Apply any pending changes with `berth vm restart builds` before stopping it. On a shared node, cloning also requires [access to VM credentials](/docs/access/) (`vm.credentials`).

Record the guest's identity first. Stop the VM, make the copy and compare their VM IDs and disk serial numbers.

```sh
berth vm exec builds -- hostname
berth vm exec builds -- cat /etc/machine-id
berth vm stop builds
berth vm clone builds copy
berth vm show builds
berth vm show copy
```

Both VMs should be stopped, with different IDs and serial numbers. The copy has new hardware identifiers, but the files on disk can still identify the original machine. If the source has cloud-init settings, as `builds` does, first boot runs cloud-init again. Review any custom setup scripts before starting the clone.

```sh
berth vm start copy
berth vm exec copy -- hostname
berth vm exec copy -- cat /etc/machine-id
berth vm show copy
```

Expect the hostname `copy` here. A custom hostname or machine ID can survive the copy. For a networked clone, Roost assigns fresh host ports to any [port forwards](/docs/networking/). Check the `forward` lines in `vm show` before connecting.

Before sharing the clone, replace any duplicated machine IDs and SSH host keys, review authorized login keys and rotate copied passwords and tokens. Debian usually regenerates SSH host keys with cloud-init. [Some guests keep them](/docs/reference/cli/vm/clone/).

When done testing, delete the copy and its disks.

```sh
berth vm set copy --protected off
berth vm delete copy
```

## Stop or delete a VM

For a break, use `berth vm stop builds` and later `berth vm start builds`. Stopping keeps the VM's configuration and disks and still reserves capacity.

Remove any [local snapshots](/docs/snapshots/#retire-a-snapshot) before deletion. To remove `builds` but keep its root disk as a **volume** you can attach to another VM, turn off deletion protection and request retention. **Deletion discards the VM's settings.**

```sh
berth volume list --project default
berth vm set builds --protected off
berth vm delete builds --keep-volumes
berth volume list --project default
```

Compare the two lists by ID. The new volume is usually `builds-root`. If the name was taken, look for `disk-` followed by the volume ID. Use the new volume's actual name wherever you see `builds-root` in [Disks and volumes](/docs/storage/#boot-a-retained-system-disk). Without `--keep-volumes`, deletion removes the disks created with the VM. Volumes you attached separately survive either way. `--force` cuts power during deletion and still respects deletion protection.
