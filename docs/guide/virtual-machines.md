---
title: Working with VMs
description: Plan a VM, find its host, adjust its resources, and decide which disks to keep when you remove it.
---

Leave `web` running. Use the [same local instance](/docs/start/#start-a-node) and [Debian image](/docs/start/#get-a-debian-image) to create a second VM, `builds`. You'll adjust its resources, try a clone and keep the system disk when you delete the VM.

## Preview placement

Check whether the host has room for a build machine with two vCPUs, 2 GiB of memory and a 20 GiB disk. Keep it offline with `--network none` so you can safely inspect a copy later.

```sh
berth vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G \
  --network none --dry-run
```

The preview shows where the VM would run. It doesn't reserve capacity.

## Start a VM

Use the same SSH public key as for `web`.

```sh
berth vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G \
  --network none \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
berth vm list
berth vm show builds
```

Check the node and phase in `vm show`. A running VM can still be booting. The [guest agent](/docs/guest-agent/) uses a separate channel to the host, so you can run `berth vm exec builds -- uname -a` or open a shell with `berth vm ssh builds` even offline. Allow a couple of minutes for first boot. Type `exit` to return to the host.

## Read the result

To see the full configuration and check whether a change has taken effect, ask for JSON.

```sh
berth -o json vm show builds
```

- `metadata` includes the VM's ID and any labels you've added. Reusing a name after deletion gives you a new ID.
- `spec` shows the configuration, including [defaults](/docs/settings/). The regular `vm show` output tells you where those came from.
- `status` shows whether the VM has reached `desiredPower`. Check `phase` for the current state and `agent` to see if the guest can accept commands.

Compare `metadata.generation` with `status.observedGeneration` after a change. If the running VM is still on an earlier revision, check `pendingRestart` for settings that need a restart. If the VM stopped, `lastStop` records why.

## Watch the boot process

The serial console shows boot messages even before the guest agent starts.

```sh
berth vm console builds
```

Press **Ctrl+]** and then **.** to disconnect. The VM keeps running.

To read the last 1 MiB of console output after a boot or crash, use `berth vm log builds`. Add `--previous` for the run before that. Rebooting the node or deleting the VM clears both logs.

## Share a busy CPU

Give `builds` a quarter of the usual CPU weight of 100 so it yields time to other VMs when the host is busy.

```sh
berth vm set builds --cpu-weight 25
```

This takes effect while the VM runs. When other VMs are idle, the build can use spare CPU time. See [How a node shares CPU time](/docs/architecture/#how-a-node-shares-cpu-time).

## Change settings

Preview an increase to 4 GiB of memory and add a `team=tools` label. To apply both changes, repeat [`vm set`](/docs/reference/cli/vm/set/) without `--dry-run`.

```sh
berth vm set builds --label team=tools --memory 4G --dry-run
```

For several changes at once, pass `vm set --file` a JSON patch with just the fields to change. Use `null` to remove an optional field. [`vm create --file`](/docs/reference/cli/vm/create/) takes a whole `spec`. Explicit options take precedence. Both commands accept `-` for standard input. To manage several VMs together, use a [manifest](/docs/declarative/).

To change a VM's name, run `berth vm rename builds worker` after checking that `worker` is free. Compare its ID in `berth vm show worker`. The VM keeps its identity, permissions and keys. A guest using cloud-init can pick up the new hostname on its next boot. Rename it back with `berth vm rename worker builds` before continuing.

## Decide when it runs

`berth vm restart builds` shuts down the guest and starts it with the latest settings. By default the guest has 90 seconds to shut down before it loses power. Change this for future stops with `vm set builds --stop-timeout 5m` or for one stop with `vm stop builds --grace 5m`.

Use `vm stop --force` or `vm reset` only if you're prepared to lose unsaved work. The first cuts power. The second immediately resets the virtual hardware.

Set `--run-strategy` on `vm create` or `vm set` to choose when the VM runs. An explicit `vm stop` keeps it off even with `always`.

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

To freeze a guest in memory, check `berth node capabilities` for `lifecycle.pause` on the backend running `builds`. While paused, the VM keeps its disks and reserved capacity. SSH and guest commands have to wait until you resume it.

```sh
berth -o json vm show builds
berth vm pause builds
berth vm show builds
berth vm resume builds
berth -o json vm show builds
```

The same `status.incarnation` before and after means you're back in the same run. Resume before asking for a graceful stop. If the guest paused on its own, check `vm show` for a disk fault or guest sleep first. If the host can't confirm the current run, wait for control to return. After a runtime upgrade, stop and start the VM to pick up the new version.

## Clone a stopped VM

To test a change on a copy of `builds`, allow space on the host for a second copy of every disk, including attached volumes. Apply any pending changes with `berth vm restart builds` before stopping it. On a shared host you'll need [access to VM credentials](/docs/access/) (`vm.credentials`).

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

To keep the root disk for another VM, use `--keep-volumes` when deleting `builds`. [Remove any local snapshots](/docs/snapshots/#retire-a-snapshot) first. **Deletion discards the VM's settings.**

```sh
berth volume list
berth vm set builds --protected off
berth vm delete builds --keep-volumes
berth volume list
```

Compare the lists by ID. Look for `builds-root` or, if that name was taken, `disk-` followed by the volume ID. Record the name for [booting a new VM from this disk](/docs/storage/#boot-a-retained-system-disk).

Without `--keep-volumes`, deletion removes the disks created with the VM. Volumes you attached separately survive either way. `--force` cuts power during deletion and still respects deletion protection.
