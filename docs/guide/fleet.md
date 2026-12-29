---
title: Your first fleet
description: Connect two Linux hosts and control their VMs from a laptop using single-use invites.
---

Take two fresh x86_64 Linux hosts named `attic` and `cellar`. On each, [open a shell](/docs/start/#open-a-shell) and run `roost local start` to start [your own node](/docs/installation/#run-as-your-own-user) and select it as `local`. If the hosts have different names, check `roost node list` on each one and substitute the names throughout. Keep both sessions open. You'll manage them from a laptop with the [CLI](/docs/installation/#manage-an-existing-fleet).

## Give each node an address

Give each host a stable LAN address and allow inbound UDP on a free port from the other host and the laptop.

On `attic`, add this top-level setting to `~/.local/state/roost/default/node.toml`, creating the file if needed. Replace `192.0.2.10` with the LAN address of `attic`.

```toml
listen.iroh = "192.0.2.10:7845"
```

Repeat on `cellar` with its own address. Run `roost local start` again on both hosts to reload the configuration. On NixOS, set `services.roost.node.listen.iroh`.

## Create the fleet on attic

Claim `attic` as the fleet's first administrator, `alice`. As home node, `attic` records membership and permissions.

`fleet init` creates two keys. The device key stays on `attic` to sign everyday requests. Store the authority key for adding nodes and recovering the fleet on a protected removable drive that supports mode `600`. Substitute an unused path on that drive for `/media/primary/authority.pem`.

Initialize the local instance, then check the fleet through the saved `home` connection. `init` leaves `local` selected on `attic`, so commands there stay local until you run `roost context use home`. These steps name the fleet connection when they need it. If `roost context list` already shows `home` on `attic`, pass `--name` with an unused name to `fleet init` and use it for `--context` on that host.

```sh
roost --context local fleet init --user alice --authority-file /media/primary/authority.pem
roost --context home fleet status
```

Check the key paths, fleet ID and home node. Record the fleet ID and public authority key so you can verify them on the laptop.

## Join cellar

Only add hosts you trust. Their administrators can read guests' disks and memory. To keep `cellar` out of automatic placement, add `--explicit-only` to the invite command.

On `attic`, sign a single-use invite. Anyone with it can join until it expires, by default in one hour.

```sh
roost --context home fleet invite node --authority-key /media/primary/authority.pem
```

Return the authority key to offline storage. Transfer the invite privately and paste it at the prompt on `cellar`.

```sh
roost --context local fleet join -
```

On `attic`, verify that both nodes are online and `attic` is still the home node.

```sh
roost --context home node list
roost --context home node show cellar
```

The administrator of `cellar` needs a separate device login to manage the fleet.

## Log in on a laptop

On `attic`, run `roost --context home fleet invite device` and send the invite privately to your laptop. It gives the laptop Alice's administrator access.

On the laptop, open a [CLI shell](/docs/installation/#manage-an-existing-fleet) and paste the invite when prompted. The fleet knows this device as `laptop`. The context name `home` is local to this computer. If it's taken, use another `--name` here and in later commands.

```sh
unset ROOST_INSTANCE ROOST_CONTEXT ROOST_RELAY_ONLY
roost login - --device laptop --name home
roost --context home node list
```

Compare the fleet ID and authority key with your records from `attic`. You should see both hosts.

## Choose a connection

Logging in on a fresh laptop selects `home` at once. A laptop that already had a current context keeps it until you switch. Make sure `home` is current and that you're signed in as `alice`.

```sh
roost context list
roost context show home
roost context use home
roost whoami
```

## Check or cancel an invite

Run `roost fleet invite list` to check recipients and expiry times. Both invites should show `used`. An invite can become `void` if its user or role is deleted.

Cancel an open invite with `roost fleet invite revoke INVITE_ID` and check for `revoked`. This fails for a used invite and the member keeps access. If someone else may have used it, [revoke it with the authority key](/docs/recovery/#withdraw-access) to remove that member too.

## Choose where a VM runs

`--via` chooses which node receives the request. `--on` chooses where the VM runs. Omit either to let Roost choose.

From the laptop, download Debian on `attic` and compare two plans in the `default` project.

```sh
roost --via attic image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2 \
  --sha256 439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369
roost --via attic vm create web-auto --image debian-13 --dry-run
roost --via attic vm create db --image debian-13 --on attic --dry-run
```

The first plan lets Roost choose a host. The second requires `attic`. Each node stores images locally. As the entry node, `attic` can supply Debian to another eligible host. If your entry node lacks the image, only hosts with their own copy may qualify.

Keep `debian-13` on `attic` for later guides. Neither preview creates a VM.
