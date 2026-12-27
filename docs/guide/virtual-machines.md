---
title: Working with VMs
description: Plan a VM, find its host, adjust its resources, and decide which disks to keep when you remove it.
---

A **project** groups VMs and disks. Two projects can each have a VM named `builds`. Within one project each name is unique. Use `--project` to choose a project by name. The examples here use the project `default` and the `debian-13` image from [Your first virtual machine](/docs/start/).

## Preview placement

**Placement** is the choice of node to run a VM. Even on a single node, it's useful to check whether a build machine will fit. A **dry run** shows the plan without creating anything.

```sh
berth vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G --dry-run
```

To choose a specific node, use `--on` with a name from `berth node list`. A successful preview doesn't reserve capacity.

## Start a VM

Use the same public key as for `web`. List your VMs to find the new one, then inspect it by name.

```sh
berth vm create builds --image debian-13 --cpus 2 --memory 2G --disk 20G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
berth vm list
berth vm show builds
```

The VM can be running while the guest is still booting. For a shell, use `berth vm ssh builds`. For a single command, use `berth vm exec builds -- uname -a`. The [guest agent](/docs/guest-agent/) can do both over a direct connection to the host.

## Read the result

Each thing Roost manages is an **object**. To see the fields behind the table, ask for JSON.

```sh
berth -o json vm show builds
```

- `kind` tells you which type of object you're looking at.
- `metadata` identifies it. The ID stays with this VM. Deleting it and creating another `builds` gives the new VM a different ID. A **label** is a tag you choose, such as `team=tools`.
- `spec` is the configuration you asked for, including memory and disks.
- `status` shows what's happening. Compare `desiredPower` with `phase` to see whether the VM has reached the requested state. Check `agent` separately to see if the guest can accept commands.

A **generation** counts revisions to the configuration. `observedGeneration` tells you which revision the node has seen. Check `pendingRestart` for changes that need a restart. An **incarnation** identifies a single run of this VM. If it stopped, `lastStop` records why.

## Watch the boot process

The serial console shows boot messages even before the guest agent starts.

```sh
berth vm console builds
```

Press **Ctrl+]** and then **.** to disconnect. The VM keeps running.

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

## Decide when it runs

`berth vm restart builds` shuts down the guest and starts it with the latest settings. By default the guest has 90 seconds to shut down before it loses power. Change this for future stops with `vm set builds --stop-timeout 5m` or for one stop with `vm stop builds --grace 5m`.

Use `vm stop --force` or `vm reset` only if you're prepared to lose unsaved work. The first cuts power. The second immediately resets the virtual hardware.

A **run strategy** controls what happens when a guest stops on its own. Choose one with `--run-strategy`.

| Strategy | What happens |
| --- | --- |
| `always` | Start again even after a clean guest shutdown. |
| `rerun-on-failure` | Start again after a failure. Leave a cleanly shut down guest off. |
| `manual` | Wait for a request to start or stop. |
| `halted` | Keep the VM stopped. |

**Autostart** controls boot with the host. In a VM spec, `autostart.enabled` lets the host start the VM without waiting for the daemon and `autostart.order` sets the order, lowest number first. If you leave it unset, the daemon uses the run strategy when recovering previously running VMs.

To put a time limit on a new VM, choose `--stop-after 8h` to retain its files or `--delete-after 1h` to delete it with its new disks. Time runs from creation. See [sandboxes](/docs/sandboxes/) for examples.

## Stop or delete a VM

For a break, run `berth vm stop builds` and later `berth vm start builds`. The disk survives the stop.

While it's stopped, `berth vm clone builds copy` can make a second VM with new hardware identifiers. The disk copy can contain passwords, tokens and SSH host keys. Review [what the clone inherits](/docs/reference/cli/vm/clone/) before sharing it.

A **volume** is a disk you can keep independently of a VM. To remove `builds` and keep its disks as volumes, turn off deletion protection and request retention explicitly. The VM's settings will be lost.

```sh
berth vm set builds --protected off
berth vm delete builds --keep-volumes
berth volume list
```

`--force` cuts power during deletion. Deletion protection still applies. Omitting `--keep-volumes` deletes the disks created with the VM. See [Images and storage](/docs/storage/) for reusing volumes.
