---
title: How Roost works
description: Follow a VM request from the CLI to its host and learn how the fleet shares membership and permissions.
---

In the [two-node fleet](/docs/fleet/), `berth --via attic vm create worker --image debian-13 --on cellar` sends the request to `attic` and puts the VM on `cellar`. As home node, `attic` also records membership and permissions.

## What happens when you create a VM

1. Roost checks the caller's permissions, including access to create VMs in the [project](/docs/projects/).
2. CPU capacity, memory, disks, ports and [placement rules](/docs/placement/) narrow the choice of host. Add `--dry-run` to see the plan.
3. The host prepares the disks. On Linux, QEMU and KVM run the VM under its own systemd unit, so running guests survive a restart of `berthd`.
4. The [guest agent](/docs/guest-agent/) can run commands and reach services over vsock even without a network card.

The fleet doesn't automatically move VMs between hosts or keep a second copy of their data.

## How a node shares CPU time

By default, Roost can assign four vCPUs per hardware thread across a node. An eight-thread host can offer 32 vCPUs in total and up to eight in any one VM.

On an eight-thread `attic`, preview reducing that total to 16.

```sh
berth --context home node settings attic --cpu-overcommit 2 --dry-run
```

Applying the change leaves existing VMs running. New ones must fit under the new limit. A VM's [CPU weight](/docs/virtual-machines/#share-a-busy-cpu) determines its share of CPU time when guests compete.

## How machines find each other

A saved context gives the laptop addresses to try. The CLI can reach a node directly over UDP or use an encrypted connection through a relay. Run `berth --context home node list` to see how the answering node reaches its peers.

### Set up a relay

For networks that block direct connections, [start a relay listener, register its URL and test the route](/docs/connections/#set-up-a-relay). A relay can forward traffic without becoming the home node.

## How nodes learn about changes

The home node signs changes to membership and permissions in sequence. Nodes exchange these changes and verify signatures before applying them. They also exchange removals signed independently by an authority.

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
