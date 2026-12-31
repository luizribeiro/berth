---
title: Working with VMs
description: Plan a VM, find its host, adjust its resources, and decide which disks to keep when you remove it.
---

On Linux, reuse the [image from your first VM](/docs/start/#download-an-image) to create a build machine called `builds`. You'll adjust its resources, try a clone and keep the system disk when you delete the VM.

## Preview placement

Check whether the host has room for a build machine with two vCPUs, 2 GiB of memory and a 20 GiB disk. Keep it offline with `--network none` so you can safely inspect a copy later.

```sh
roost vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G \
  --network none --dry-run
```

The preview shows where the VM would run. It doesn't reserve capacity.

## Start a VM

Use the same SSH public key as for `my-first-vm`. A build machine should still be there next month, so make it `--persistent`. Without that, Roost [stops and later deletes](/docs/lifetimes/) a VM that nobody uses.

```sh
roost vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G \
  --persistent --network none \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
roost vm list
roost vm show builds
```

Check the node and phase in `vm show`. A running VM can still be booting. The [guest agent](/docs/guest-agent/) uses a separate channel to the host, so you can run `roost vm exec builds -- uname -a` or open a shell with `roost vm ssh builds` even offline. Allow a couple of minutes for first boot. Type `exit` to return to the host.

## Read the result

To see the full configuration and check whether a change has taken effect, ask for JSON.

```sh
roost -o json vm show builds
```

- `metadata` includes the VM's ID and any labels you've added. Reusing a name after deletion gives you a new ID.
- `spec` shows the configuration, including [defaults](/docs/settings/). The regular `vm show` output tells you where those came from.
- `status` shows whether the VM has reached `desiredPower`. Check `phase` for the current state and `agent` to see if the guest can accept commands.

Compare `metadata.generation` with `status.observedGeneration` after a change. If the running VM is still on an earlier revision, check `pendingRestart` for settings that need a restart. If the VM stopped, `lastStop` records why.

## Watch the boot process

The serial console shows boot messages even before the guest agent starts.

```sh
roost vm console builds
```

Press **Ctrl+]** and then **.** to disconnect. The VM keeps running.

To read the last 1 MiB of console output after a boot or crash, use `roost vm log builds`. Add `--previous` for the run before that. Rebooting the node or deleting the VM clears both logs.

## Share a busy CPU

On a Linux host that supports CPU weights, give `builds` a quarter of the usual weight of 100 so it yields time to other VMs when the host is busy.

```sh
roost vm set builds --cpu-weight 25
```

This takes effect while the VM runs. When other VMs are idle, the build can use spare CPU time. See [How a node shares CPU time](/docs/architecture/#how-a-node-shares-cpu-time).

## Change settings

Preview an increase to 4 GiB of memory and add a `team=tools` label. To apply both changes, repeat [`vm set`](/docs/reference/cli/vm/set/) without `--dry-run`.

```sh
roost vm set builds --label team=tools --memory 4G --dry-run
```

For several changes at once, pass `vm set --file` a JSON patch with just the fields to change. Use `null` to remove an optional field. [`vm create --file`](/docs/reference/cli/vm/create/) takes a whole `spec`. Explicit options take precedence. Both commands accept `-` for standard input. To manage several VMs together, use a [manifest](/docs/declarative/).

To change a VM's name, run `roost vm rename builds worker` after checking that `worker` is free. Compare its ID in `roost vm show worker`. The VM keeps its identity, permissions and keys. A guest using cloud-init can pick up the new hostname on its next boot. Rename it back with `roost vm rename worker builds` before continuing.

## Decide when it runs

`roost vm restart builds` shuts down the guest and starts it with the latest settings. By default the guest has 90 seconds to shut down before it loses power. Change this for future stops with `vm set builds --stop-timeout 5m` or for one stop with `vm stop builds --grace 5m`.

Use `vm stop --force` or `vm reset` only if you're prepared to lose unsaved work. `vm stop --force` cuts power on all three backends. `vm reset` immediately resets the virtual hardware on QEMU/KVM and QEMU/HVF.

A new VM from an image normally starts immediately. QEMU on KVM or HVF can distinguish a guest shutdown from a failure and defaults to `rerun-on-failure`. Apple's VZ lacks that signal and refuses `rerun-on-failure`, so Roost starts the VM once and uses `manual` for later starts.

Set `--run-strategy` on `vm create` or `vm set` to choose a policy the backend supports. An explicit `vm stop` keeps the VM off even with `always`.

| Explicit strategy | At creation | After the guest stops |
| --- | --- | --- |
| `rerun-on-failure` | Starts | Restart after failure. Stay off after a clean shutdown. |
| `always` | Starts | Restart even after a clean shutdown. |
| `manual` | Stopped | Wait for `vm start`. |
| `halted` | Stopped | Refuse `vm start` until you change the strategy. |

On a [user instance](/docs/installation/#run-as-your-own-user), the node is off after a reboot until you run `roost local start` or accept the next command's offer to start it. The daemon uses the run strategy to recover VMs that were running.

**Host autostart requires the system service.** On a [NixOS host](/docs/nixos/), `autostart.enabled` in the VM spec lets the host start a VM without waiting for the daemon. `autostart.order` sets the order, lowest first. Autostart is off by default and incompatible with `halted`.

Roost stops a VM without `--persistent` once nobody uses it, and deletes it later. To put a fixed time limit on a new VM instead, choose `--stop-after 8h` to retain its files or `--delete-after 1h` to delete it with its new disks, after 90 days at the latest. Time runs from creation. See [a job in a VM of its own](/docs/lifetimes/#run-a-job-in-a-vm-of-its-own) for an example. [How long VMs live](/docs/lifetimes/) explains what counts as use and what can delete a VM.

## Pause without shutting down

To freeze a guest in memory, check `roost node capabilities` for `lifecycle.pause` on the backend running `builds`. While paused, the VM keeps its disks and reserved capacity. SSH and guest commands have to wait until you resume it.

```sh
roost -o json vm show builds
roost vm pause builds
roost vm show builds
roost vm resume builds
roost -o json vm show builds
```

The same `status.incarnation` before and after means you're back in the same run. Resume before asking for a graceful stop. If the guest paused on its own, check `vm show` for a disk fault or guest sleep first. If the host can't confirm the current run, wait for control to return.

A running VM keeps the proxy it started with until it stops. After an update, `vm show` may say that another version of Roost started the VM. The guest keeps running, but Roost can't pause it, open its console or shut it down gracefully. [Stop it and start it again](/docs/troubleshooting/#another-version-of-roost-started-my-vm).

## Clone a stopped VM

To test a change on a copy of `builds`, allow space on the host for a second copy of every disk, including attached volumes. Apply any pending changes with `roost vm restart builds` before stopping it. On a shared host you'll need [access to VM credentials](/docs/access/) (`vm.credentials`).

Record the guest's identity first. Stop the VM, make the copy and compare their VM IDs and disk serial numbers.

```sh
roost vm exec builds -- hostname
roost vm exec builds -- cat /etc/machine-id
roost vm stop builds
roost vm clone builds copy
roost vm show builds
roost vm show copy
```

Both VMs should be stopped, with different IDs and serial numbers. The copy has new hardware identifiers, but the files on disk can still identify the original machine. If the source has cloud-init settings, as `builds` does, first boot runs cloud-init again. Review any custom setup scripts before starting the clone.

```sh
roost vm start copy
roost vm exec copy -- hostname
roost vm exec copy -- cat /etc/machine-id
roost vm show copy
```

Expect the hostname `copy` here. A custom hostname or machine ID can survive the copy. For a networked clone, Roost assigns fresh host ports to any [port forwards](/docs/networking/). Check the `forward` lines in `vm show` before connecting.

Before sharing the clone, replace any duplicated machine IDs and SSH host keys, review authorized login keys and rotate copied passwords and tokens. Debian usually regenerates SSH host keys with cloud-init. [Some guests keep them](/docs/reference/cli/vm/clone/).

When done testing, delete the copy and its disks.

```sh
roost vm set copy --protected off
roost vm delete copy
```

## Stop or delete a VM

For a break, use `roost vm stop builds` and later `roost vm start builds`. Stopping shuts down the guest and keeps its configuration and disks. Only an [ephemeral VM](/docs/lifetimes/#when-a-stopped-vm-goes) is deleted after it has been stopped for a while. Roost still counts its vCPUs, RAM and disk space when [placing other VMs](/docs/placement/#read-a-plan). If Roost itself stopped a VM because nobody used it or its time was up, only the disk space counts.

To keep the root disk for another VM, use `--keep-volumes` when deleting `builds`. [Remove any local snapshots](/docs/snapshots/#retire-a-snapshot) first. **Deletion discards the VM's settings.**

```sh
roost volume list
roost vm set builds --protected off
roost vm delete builds --keep-volumes
roost volume list
```

Compare the lists by ID. Look for `builds-root` or, if that name was taken, `disk-` followed by the volume ID. Record the name for [booting a new VM from this disk](/docs/storage/#boot-a-retained-system-disk).

Without `--keep-volumes`, deletion removes the disks created with the VM. Volumes you attached separately survive either way. `--force` cuts power during deletion and still respects deletion protection.
