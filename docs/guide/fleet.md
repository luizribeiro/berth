---
title: Your first fleet
description: Connect two Linux hosts and control their VMs from a laptop using single-use invites.
---

A **fleet** is a set of computers that share membership and permissions. A **node** runs VMs. A **fleet user** is a person who manages them, and a **device** lets a computer act as that user.

You'll use two fresh Linux hosts named `attic` and `cellar`, and a laptop with the [CLI](/docs/installation/#manage-an-existing-fleet). Start [a user instance named `default`](/docs/installation/#run-as-your-own-user) on each host. Keep both sessions open. Your earlier single-host VMs and images stay on their original machine.

## Give each node an address

For direct connections, each node needs a stable address on the local network and a free UDP port. Allow traffic to that port from the other node and the laptop through the host firewall.

On **attic**, create or edit `~/.local/state/berth/default/node.toml`. Set this at the top level, replacing the example IP with the host's own address.

```toml
listen.iroh = "192.0.2.10:7845"
```

Repeat on **cellar** with its own address. Run `berthd user up` again on each host to read the configuration. On NixOS the equivalent option is `services.berth.node.listen.iroh`.

## Create the fleet on attic

A fresh node starts in a fleet of its own. Claiming it makes you the first administrator, called `alice` here. The **home node**, `attic`, records membership and access rules.

Initialization creates two private keys. The **device key** stays on this computer and signs everyday requests. The **authority key** can approve new nodes and recover the fleet. On **attic**, mount protected removable storage that supports owner-only file permissions (mode `600`). Substitute an unused path on it for `/media/primary/authority.pem` throughout.

The first command talks to the local instance. It saves a **context**, a named connection with your device identity. The second command uses that connection, called `home`, to check the fleet.

```sh
berth --instance default fleet init --user alice --authority-file /media/primary/authority.pem
berth --context home fleet status
```

Check the key paths, fleet ID and home node. Record the fleet ID and public authority key so you can verify them on the laptop.

## Join cellar

A node administrator can read its guests' disks and memory. Only add hosts you trust. By default, the fleet can choose a new node for VMs automatically. Add `--explicit-only` to the invite command if you want callers to request it by name.

An **invite** is a single-use secret. Anyone who has it can use it until it expires, after one hour by default. On **attic**, sign a node invite.

```sh
berth --context home fleet invite node --authority-key /media/primary/authority.pem
```

Return the authority key to offline storage. Transfer the invite privately. On **cellar**, paste it at the prompt.

```sh
berth --instance default fleet join -
```

Back on **attic**, check that both nodes appear online and `attic` is the home node.

```sh
berth --context home node list
berth --context home node show cellar
```

Joining lets `cellar` host guests. Its local administrator needs a separate device login to manage the whole fleet.

## Log in on a laptop

A **device invite** enrolls another computer as a fleet user. This one gives your laptop your own administrator access. On **attic**, run `berth --context home fleet invite device` and transfer the invite privately.

On the **laptop**, open a [CLI shell](/docs/installation/#manage-an-existing-fleet). Paste the invite when prompted. The device name `laptop` identifies this key in the fleet. The context name `home` is local to this computer. Choose another name with `--name` if it's taken, and substitute it in later commands.

```sh
unset BERTH_INSTANCE BERTH_CONTEXT BERTH_RELAY_ONLY
berth login - --device laptop --name home
berth --context home node list
```

Compare the fleet ID and authority key with your records from `attic`. You should see both hosts.

## Choose a connection

Stay on the laptop for the fleet examples. Check the saved user and destination, make `home` current and verify that the fleet sees you as `alice`.

```sh
berth context list
berth context show home
berth context use home
berth whoami
```

A context chooses a fleet and identity. A [project](/docs/projects/) selects resources within that fleet. See [Connections](/docs/connections/) to switch between the fleet and a local instance.

## Check or cancel an invite

Run `berth fleet invite list` to see each ID, intended recipient, state and expiry. Check that both invites are marked `used`. If the user or role an invite depends on was deleted, its state can be `void`.

To cancel an open invite, replace `INVITE_ID` in `berth fleet invite revoke INVITE_ID` with its ID and list again. Expect `revoked`. Cancelling a used invite fails and the member keeps access. If someone else might have used it, [revoking the invite with the authority key](/docs/recovery/#withdraw-access) also removes the member who used it.

## Choose where a VM runs

The **entry node** receives a request. Choose it with `--via` or let the CLI find one that answers. The **host** runs the VM. Choose it with `--on` or let the fleet place the VM. Either can also be the home node.

From the laptop, download Debian on `attic` and compare two plans in the `default` project.

```sh
berth --via attic image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2 \
  --sha256 439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369
berth --via attic vm create web-auto --image debian-13 --dry-run
berth --via attic vm create db --image debian-13 --on attic --dry-run
```

The first plan considers automatic placement. The second requires `attic`. Each host keeps its own storage, but an entry node with the image can supply it to another eligible host. If the entry node lacks the image, placement may be limited to hosts that have it.

These previews leave the image available for later guides without creating either VM.

Next, [choose how to connect to the fleet](/docs/connections/).
