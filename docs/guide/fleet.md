---
title: Your first fleet
description: Connect two Linux hosts and control their VMs from a laptop using single-use invites.
---

A **node** runs VMs. A **device** is a computer you use to manage them. You can join two nodes to a fleet and control both from a laptop that has just the CLI.

Start with [a running user instance](/docs/installation/) on each host. Use two fresh hosts with distinct names. In this example the first host is `attic` and the second is `cellar`.

## Give each node an address

On each host, set `listen.iroh` in `~/.local/state/berth/default/node.toml`. Use an address that belongs to that machine and a free UDP port reachable from the other computers. For example, replace `192.0.2.10` with the first host's LAN address.

```toml
listen.iroh = "192.0.2.10:7845"
```

Use the second host's address on the other machine. On each host, run `berthd user up` again to read the configuration. On NixOS the equivalent option is `services.berth.node.listen.iroh`.

## Create the fleet on attic

```sh
berth --instance default fleet init
berth --context home fleet status
```

The first command makes you the first administrator and prints the paths of two keys. The device key signs everyday commands. The authority key controls membership and recovery. Keep it offline between uses. If you've moved it, pass `--authority-key` with its path when issuing a node invite.

## Join cellar

On **attic**, create a one-time invite.

```sh
berth --context home fleet invite node
```

Anyone with the invite can use it until it expires. Transfer it privately. On **cellar**, run this command and paste the invite at the prompt.

```sh
berth --instance default fleet join -
```

Back on **attic**, check the node list.

```sh
berth --context home node list
```

You should see both nodes. A joined node can run VMs for the fleet. Its local administrator still needs a **device** login to manage the entire fleet.

## Log in on a laptop

On **attic**, run `berth --context home fleet invite device`. On the **laptop**, open a [CLI shell](/docs/installation/#manage-an-existing-fleet) and use the new invite.

```sh
berth login -
berth node list
berth vm list
```

If the laptop also runs a user daemon, check `BERTH_INSTANCE` and `BERTH_CONTEXT`. An explicit `--context home` selects the fleet for one command.

## Choose where a VM runs

With the [Debian image](/docs/start/#get-a-debian-image) available, compare automatic placement with a request for a specific node.

```sh
berth vm create web-auto --image debian-13 --dry-run
berth vm create db --image debian-13 --on attic --dry-run
```

Remove `--dry-run` to create the VM. A node administrator can read its guests' disks and memory. To keep a node out of automatic placement, invite it with `berth fleet invite node --explicit-only`. You'll have to request that node by name.

Next, [give a teammate access to one project](/docs/access/) or read about [relays and the home node](/docs/architecture/).
