---
title: How Roost works
description: Follow a VM from the CLI to a node and learn which parts keep working if a machine goes offline.
---

Roost runs Linux virtual machines on hardware you control. Start with one host. When you add a second, the same commands can manage both. The machines that run VMs are **nodes**, and the set of nodes and devices that share an access policy is a **fleet**.

## What happens when you create a VM

1. **Choose a node.** The client asks where the VM fits. CPU capacity, memory, disks, ports and your placement rules narrow the choices. Add `--dry-run` to a create command to see the plan.
2. **Check access.** The node handling a request checks what the caller may do. A project gives VMs a namespace and a place to [grant access](/docs/access/).
3. **Start the guest.** The node prepares the disks and starts QEMU, the program that supplies the virtual hardware. It uses Linux's KVM facility to run guest code. The host service manager, systemd, tracks each VM separately. If `berthd` restarts, the running guests keep working.
4. **Connect.** A [guest agent](/docs/guest-agent/) can run commands and reach services over vsock, independently of the VM's network card.

A node keeps its VMs' disks locally. The fleet doesn't automatically move VMs between hosts or keep a second copy of their data.

## How a node shares CPU time

**CPU overcommit** is the ratio of virtual CPUs the node can assign to the hardware threads it has. By default, a host with eight CPU threads can assign up to 32 vCPUs in total, with at most eight in one VM. To reduce that total to 16 on a node called `attic`, run this command.

```sh
berth node settings attic --cpu-overcommit 2
```

Existing VMs keep running. New ones must fit under the new limit.

A VM's [CPU weight](/docs/virtual-machines/#share-a-busy-cpu) determines its share of CPU time during contention. Overcommit determines how much work the node can admit. The settings answer different questions.

## How machines find each other

Local clients use a Unix socket. A remote device uses the fleet's addresses to contact nodes directly over UDP. If that path is unavailable, a configured relay can carry encrypted traffic between them. A relay can see which endpoints communicate and delay messages. It doesn't get a node's authority to act.

The fleet supplies its own relays. To check the ones it knows about, run `berth fleet relay list`. To test the relay path alone, use `berth --relay-only node list`.

### Set up a relay

A **listener** accepts connections at a network address. Running a relay listener and telling clients about it are separate steps.

1. Choose a machine reachable from both ends. Configure a listener in [node settings](/docs/reference/cli/node/settings/) or use an existing relay. For a node relay, plan the listening address, connection limits and bandwidth.
2. Provide a public HTTPS URL with a trusted TLS certificate. The name in the URL must resolve to the relay. If clients can't look up the name, supply a `--host-hint` address when registering it.
3. Advertise the URL with [`fleet relay set`](/docs/reference/cli/fleet/relay/set/). For example, replace the URL in `berth fleet relay set main --url https://relay.example.org` with your own.
4. Test with `berth --relay-only node list`. If all your nodes depend on relays, test a second one before disabling the first with `berth fleet relay set main --disabled true`.

## What happens if a machine disappears

- **A laptop goes missing.** [Revoke its access](/docs/access/#respond-to-a-lost-laptop) from another device.
- **A node goes offline.** Its VMs and disks are unavailable. Other nodes keep running their own guests. Removing a node doesn't recover its files.
- **The home node goes offline.** This node records fleet policy and membership. Existing VMs continue running. Ordinary changes to membership and permissions must wait for the home node or a replacement. An administrator with the authority key can still revoke a lost device.

If the home node is permanently gone or might have been compromised, [review the recovery choices](/docs/recovery/) before promoting another node.
