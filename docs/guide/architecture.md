---
title: How Roost works
description: Follow a VM from the CLI to a node and learn which parts keep working if a machine goes offline.
---

Roost runs Linux virtual machines on hardware you control. Start with one host. When you add a second, the same commands can manage both. The machines that run VMs are **nodes**, and the set of nodes and devices that share an access policy is a **fleet**.

## What happens when you create a VM

1. **Choose a node.** The client asks where the VM fits. CPU capacity, memory, disks, ports and your placement rules narrow the choices. Add `--dry-run` to a create command to see the plan.
2. **Check access.** The node handling a request checks what the caller may do. A project gives VMs a namespace and a place to [grant access](/docs/access/).
3. **Start the guest.** The node prepares the disks and starts QEMU with KVM. Each VM has its own systemd unit. If `berthd` restarts, the running guests keep working.
4. **Connect.** A [guest agent](/docs/guest-agent/) can run commands and reach services over vsock, independently of the VM's network card.

A node keeps its VMs' disks locally. The fleet doesn't automatically move VMs between hosts or keep a second copy of their data.

## How a node shares CPU time

By default, a host with eight CPU threads can assign up to 32 vCPUs in total, with at most eight in one VM. To reduce that total to 16 on a node called `attic`, run this command.

```sh
berth node settings attic --cpu-overcommit 2
```

Existing VMs keep running. New ones must fit under the new limit.

A VM's [CPU weight](/docs/virtual-machines/#share-a-busy-cpu) determines its share of CPU time during contention. Overcommit determines how much work the node can admit. The settings answer different questions.

## How machines find each other

Local clients use a Unix socket. A remote device uses the fleet's addresses to contact nodes directly over UDP. If that path is unavailable, a configured relay can carry encrypted traffic between them. A relay can see which endpoints communicate and delay messages. It doesn't get a node's authority to act.

The fleet supplies its own relays. To check the ones it knows about, run `berth fleet relay list`. To test the relay path alone, use `berth --relay-only node list`.

## What happens if a machine disappears

- **A laptop goes missing.** [Revoke its access](/docs/access/#respond-to-a-lost-laptop) from another device.
- **A node goes offline.** Its VMs and disks are unavailable. Other nodes keep running their own guests. Removing a node doesn't recover its files.
- **The home node goes offline.** This node records fleet policy and membership. Existing VMs continue running. Ordinary changes to membership and permissions must wait for the home node or a replacement. An administrator with the authority key can still revoke a lost device.

If the home node is permanently gone, use the saved authority key to choose a surviving node, then remove the failed node. For example, to promote `cellar`, supply the actual path to your key.

```sh
berth fleet home set cellar --authority-key authority.pem
```

See [Your first fleet](/docs/fleet/) for the complete setup.
