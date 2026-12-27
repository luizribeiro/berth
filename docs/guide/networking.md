---
title: Networking
description: Set outbound access for a VM and connect to a guest service from the laptop or the host.
---

A **service** is a program that listens for connections on a numbered port. A **forward** takes connections at one address and port and passes them to another. For a service you only need on your laptop, use `vm connect`. To make a service available at a fixed port on the node, set up a forward. The VM's outbound access is a separate choice.

## Reach a guest service from your laptop

Use the running [`web` VM](/docs/start/#boot-and-log-in) and its [guest agent](/docs/guest-agent/). Here the laptop runs both the CLI and the node. The address `127.0.0.1` is **loopback**, which means the machine where the program runs.

In one terminal, start a small web server inside the guest. This uses Python 3 and serves only a new temporary directory on the guest's loopback address.

```sh
berth vm exec web --user me -- sh -c 'cd "$(mktemp -d)" && python3 -m http.server 8080 --bind 127.0.0.1'
```

In a second terminal on the laptop, [open a shell with the CLI](/docs/start/#open-a-shell). Point it at the same local instance and start a temporary connection to the server. `vm connect` carries TCP traffic, the kind of connection this web server uses.

```sh
berth --instance default vm connect web 8080
```

The command listens on a free local port and prints the address. Use that address while the command runs. To choose a local port yourself, add `--listen 127.0.0.1:9000` to the command.

Stop both commands with **Ctrl+C** when you're done.

The [guest agent](/docs/guest-agent/) reaches services listening on the guest's loopback interface, even with no network card. Without the agent, the port needs a forward.

## Publish a port on the node

Back in the first terminal, create a VM that forwards host port 8080 to guest port 8000. This is part of the VM's configuration and survives a restart. This time the guest server needs to listen on its network card. Run it as the guest user `me` and bind it to all guest interfaces (`0.0.0.0`). The host end of the forward stays on loopback.

```sh
berth vm create site --image debian-13 --user me --forward 8080:8000
berth vm exec site --user me -- sh -c 'cd "$(mktemp -d)" && python3 -m http.server 8000 --bind 0.0.0.0'
```

Open `http://127.0.0.1:8080` **on the node**. If port 8080 is already in use, choose `--forward 8000` at creation to allocate a free host port. Check the result with `berth vm show site`.

Exposing a port on a local network (LAN) requires a permission called `network.expose`. Specify an address the node owns, such as `--forward 192.0.2.10:8080:8000`, and configure the host firewall. Anyone who can reach that address and port can reach the service.

## Withdraw a forward

Stop the test server with **Ctrl+C**. Removing a forward from the VM's configuration also prevents it from coming back at next boot.

A **network interface** (NIC) is a virtual network card. Each card has a name and a hardware address (MAC), which Roost can generate for you. Inspect `spec.nics` for the requested settings and `status.forwards` for the ports the host assigned.

```sh
berth -o json vm show site
```

For a single port, `berth vm set site --remove-forward 8000` removes the forward by guest port. To add it back, use `berth vm set site --forward 8080:8000`. Restart the VM after a change. The steps below show the equivalent removal using a file.

In this example `lan` is the name of the card and `port-8000` is the name Roost gave the forward. In a [JSON patch](/docs/virtual-machines/#change-settings), `null` removes just that entry. Save the following as `unpublish.json`.

```json
{
  "nics": { "lan": { "forwards": { "port-8000": null } } }
}
```

Preview the patch. When it's safe to interrupt the guest, apply it and restart. Check that the forward is gone from both the configuration and the active ports.

```sh
berth vm set site --file unpublish.json --dry-run
berth vm set site --file unpublish.json
berth vm restart site
berth -o json vm show site
```

On the node, check that nothing is listening on the old port. Substitute the assigned host port if you let Roost choose one. With the Linux `ss` tool, expect just the header.

```sh
ss -ltn 'sport = :8080'
```

To disconnect the whole card, use `{"nics":{"lan":null}}` as the patch and follow the same steps. That removes its forwards too. To add a card back without publishing a port, use `{"nics":{"lan":{"network":"user","reach":"internet"}}}`.

When you're done with `site`, [remove the test VM and its disk](/docs/start/#optional-cleanup) using `site` in place of `web`. Keep `web` for the next example.

## Limit outbound access

By default the VM gets a virtual network card (`--network user`). `--reach` controls the destinations it can contact. Here `lan` names an access policy. You can use that policy on a card with any name. The broadest option also requires `network.expose`.

| Choice | What the guest can reach |
| --- | --- |
| `--network none` | No network card. The guest agent uses a separate channel. |
| `--reach internet` | Public addresses and DNS through the host's resolver. Default for VMs that delete themselves at expiry. |
| `--reach lan` | Internet plus the local network and private networks behind the router. Default for persistent VMs. |
| `--reach all` | Addresses the host can reach, including the host itself, VPNs and containers. Requires `network.expose`. |

Services bound only to the host's `127.0.0.1` or `::1` stay private even with `all`.

To restrict an existing VM, change its setting and restart it. This interrupts the guest's work.

```sh
berth vm set web --reach internet
berth vm stop web
berth vm start web
```

The LAN follows the host's route to the internet. A second host interface can require `all`. Public router addresses may still expose services back into a LAN. Address rewriting on a Kubernetes node and VPNs without their own interface can make `lan` broader than expected.

Roost doesn't yet provide a private network between VMs. Two VMs on one node can communicate through a forward bound to the node's LAN address if the connecting VM has `--reach all`.
