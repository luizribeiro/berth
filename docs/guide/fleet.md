---
title: Your first fleet
description: Connect two Linux hosts and control their VMs from a laptop using single-use invites.
---

A **fleet** is a set of computers that share membership and permissions. A **node** runs VMs. A **device** is the identity a computer uses to manage them. You can join two nodes to a fleet and control both from a laptop that has just the CLI.

Start with [a running user instance](/docs/installation/) on each host. Use two fresh hosts with distinct names. This is a new setup, so it won't include the VMs or images from the single-host examples. In this example the first host is `attic` and the second is `cellar`.

## Give each node an address

On each host, set `listen.iroh` in `~/.local/state/berth/default/node.toml`. Use an address that belongs to that machine and a free UDP port reachable from the other computers. For example, replace `192.0.2.10` with the first host's LAN address.

```toml
listen.iroh = "192.0.2.10:7845"
```

Allow that UDP port through the firewall for the other machines. Use the second host's address on the other machine. On each host, run `berthd user up` again to read the configuration. On NixOS the equivalent option is `services.berth.node.listen.iroh`.

## Create the fleet on attic

A fresh node starts in a fleet of its own. Claiming that fleet on `attic` makes you its first administrator. The **home node**, `attic`, records membership and access rules.

Initialization creates two private keys. The **device key** signs everyday requests. The **authority key** can approve new nodes and recover the fleet. Plan a safe offline location for it before you start. [`fleet init`](/docs/reference/cli/fleet/init/) accepts `--authority-file` to write it there directly.

The first command targets a local daemon called `default`. It saves a connection called `home` on this device. That name is your local **context**. The second command uses the context to inspect the new fleet.

```sh
berth --instance default fleet init
berth --context home fleet status
```

Check the key paths in the output. If you stored the authority key elsewhere, pass `--authority-key` with its path when issuing a node invite.

## Join cellar

A node administrator can read its guests' disks and memory. Joining allows the fleet to place VMs there automatically. Add `--explicit-only` to the invitation command to require callers to request this node by name. Each machine keeps its own storage.

An **invite** is a single-use secret that expires. Anyone holding it can use it while it's valid. On **attic**, issue one for a node.

```sh
berth --context home fleet invite node
```

Transfer it privately. On **cellar**, run this command and paste the invite at the prompt.

```sh
berth --instance default fleet join -
```

Back on **attic**, check the node list.

```sh
berth --context home node list
```

You should see both nodes. A joined node can run VMs for the fleet. Its local administrator still needs a **device** login to manage the entire fleet.

## Log in on a laptop

A **device invite** lets its holder act as a fleet user. By default it gives access as you and expires after an hour if unused. On **attic**, run `berth --context home fleet invite device`. On the **laptop**, open a [CLI shell](/docs/installation/#manage-an-existing-fleet) and use the new invite.

```sh
berth login -
berth --context home node list
berth --context home vm list
```

## Choose a connection

The **device name** identifies your laptop in the fleet. The **context name** selects a saved connection on that laptop. [`login`](/docs/reference/cli/login/) accepts `--device` and `--name` respectively. If your key is already registered, use the address from `berth fleet address` with `login --at` and your device key.

On the laptop, clear shell overrides and make `home` the current context for the remaining fleet examples. Check which identity the fleet sees.

```sh
unset BERTH_INSTANCE BERTH_CONTEXT
berth context list
berth context show home
berth context use home
berth whoami
```

For one command, specify either `--context` or `--instance`. An explicit choice overrides the environment. Without one, the CLI uses the first available destination in this order.

1. The context named by `BERTH_CONTEXT`.
2. Inside a guest, the host's [restricted connection](/docs/grants/), if present.
3. The local user instance named by `BERTH_INSTANCE`.
4. The current saved context.
5. The local system daemon.

`berth logout home` deletes that local connection and its device key. Add `--revoke` to ask the fleet to reject the key too. Keep your connection if you're following along.

## Choose where a VM runs

The **entry node** receives a request. Choose it with `--via` or let the CLI find one that answers. The **host** runs the VM. Choose it with `--on` or let the fleet place the VM. Either machine can also be the home node.

From the laptop, run just the [Debian image download](/docs/start/#get-a-debian-image) against the new fleet. Use `berth --via attic image pull` in place of `berth image pull` to download it on `attic`. Compare automatic placement with a request for a specific node.

```sh
berth --via attic vm create web-auto --image debian-13 --dry-run
berth --via attic vm create db --image debian-13 --on attic --dry-run
```

Remove `--dry-run` to create the VM. Here the entry node `attic` has the image, so it can supply the image to another eligible host. If the entry node lacks the image, the choice of host can narrow to nodes that already have it.

Next, [give a teammate access to one project](/docs/access/) or read about [relays and the home node](/docs/architecture/).
