---
title: How Roost works
description: Follow a VM request from the CLI to its host and learn how the fleet shares membership and permissions.
---

In the [two-node fleet](/docs/fleet/), a laptop can send a request to `attic` and end up with a VM on `cellar`. The **entry node** receives the request. The **host** supplies the VM's CPU, memory and disks. The **home node** records shared permissions and membership. One machine can do all three jobs.

## What happens when you create a VM

1. **Check access.** Nodes check what the caller may do, including whether they can create VMs in the requested [project](/docs/projects/).
2. **Choose a host.** CPU capacity, memory, disks, ports and [placement rules](/docs/placement/) narrow the choices. Add `--dry-run` to see the plan.
3. **Prepare the guest.** The chosen node prepares the disks. When the VM starts, QEMU supplies the virtual hardware and Linux's KVM facility runs guest code. The host service manager, systemd, tracks each VM separately. Running guests survive a restart of `berthd`.
4. **Connect.** A [guest agent](/docs/guest-agent/) can run commands and reach services over **vsock**, a direct channel between host and guest that works without a network card.

The fleet doesn't automatically move VMs between hosts or keep a second copy of their data.

## How a node shares CPU time

**CPU overcommit** is the ratio of virtual CPUs a node can assign to the hardware threads it has. By default, a host with eight CPU threads can assign up to 32 vCPUs in total, with at most eight in one VM.

From the administrator's laptop, preview reducing that total to 16 on an eight-thread `attic`.

```sh
berth --context home node settings attic --cpu-overcommit 2 --dry-run
```

Applying the change leaves existing VMs running. New ones must fit under the new limit. A VM's [CPU weight](/docs/virtual-machines/#share-a-busy-cpu) determines its share of CPU time when guests compete.

## How machines find each other

A saved context gives the laptop addresses to try. The CLI can reach a node directly over UDP or use an encrypted connection through a relay. Run `berth --context home node list` to see how the answering node reaches its peers.

### Set up a relay

For networks that block direct connections, [start a relay listener, register its URL and test the route](/docs/connections/#set-up-a-relay). A relay can forward traffic without becoming the home node.

## How nodes learn about changes

The **roster** is the fleet's record of members and access rules. The home node signs ordinary changes in sequence. Nodes exchange changes and verify the signatures before using them. An authority can also sign removals independently of the numbered history. Nodes exchange those removals too.

On the laptop, compare the two views.

```sh
berth --context home --via attic fleet status -o json
berth --context home --via cellar fleet status -o json
```

Look for the same fleet `id` and `home`. The `epoch` advances when an authority moves the home. The `seq` number identifies the latest change and `head` is its fingerprint. Matching values tell you the numbered histories agree. Check membership separately because an authority-signed removal can leave those values unchanged.

A disconnected node can have an older view until it catches up. Save trusted status snapshots alongside your change records for [recovery](/docs/recovery/#replace-a-home-node).

## What happens if a machine disappears

- **A laptop goes missing.** [Revoke its key](/docs/recovery/#withdraw-access) from another trusted device.
- **A node goes offline.** Its guests and disks may be unreachable even if still running. Other nodes continue hosting their own guests.
- **The home node goes offline.** Existing VMs continue running. Ordinary changes to membership and permissions must wait for the home node or a replacement. An administrator with the authority key can still revoke access through a surviving node.

Next, [add a user and a group](/docs/users/).
