---
title: Networking
description: Set outbound access for a VM and connect to a guest service from the laptop or the host.
---

Use `vm connect` for a temporary TCP connection on your laptop. Use `--forward` for a fixed port on the VM's host. You can [limit outbound access](#limit-outbound-access) independently.

The first example works on Linux KVM and Mac VZ. It uses the guest agent and works offline. The port forwarding and outbound policy examples use Linux. Neither [Mac backend](/docs/backends/) supports host port forwards.

## Reach a guest service from your laptop

Start with [`my-first-vm`](/docs/start/#create-the-vm) running locally. Its [guest agent](/docs/guest-agent/) can reach services on the guest's loopback interface even when the VM has no network card.

From the host, start a web server inside the guest. Serve an empty directory so you won't expose any files.

```sh
roost vm exec my-first-vm --user me -- sh -c 'cd "$(mktemp -d)" && python3 -m http.server 8080 --bind 127.0.0.1'
```

In a second terminal, connect to guest port 8080.

```sh
roost --context local vm connect my-first-vm 8080
```

The command listens on a free local port and prints the address. Use that address while the command runs. To choose a local port yourself, add `--listen 127.0.0.1:9000` to the command.

Stop both commands with **Ctrl+C** when you're done.

## Publish a port on the node

On Linux, create a VM that forwards host port 8080 to guest port 8000. This is part of the VM's configuration and survives a restart. This time the guest server needs to listen on its network card. Run it as the guest user `me` and bind it to all guest interfaces (`0.0.0.0`). The host end of the forward stays on loopback.

```sh
roost vm create site --image debian-13 --user me --forward 8080:8000
roost vm exec site --user me -- sh -c 'cd "$(mktemp -d)" && python3 -m http.server 8000 --bind 0.0.0.0'
```

Open `http://127.0.0.1:8080` **on the node**. If port 8080 is already in use, choose `--forward 8000` at creation to allocate a free host port. Check the result with `roost vm show site`.

To expose a port on the LAN, you need [`network.expose`](/docs/access/). Specify an address the node owns, such as `--forward 192.0.2.10:8080:8000`, and configure the host firewall. Anyone who can reach that address and port can reach the service.

## Withdraw a forward

Stop the test server with **Ctrl+C**. Removing a forward from the VM's configuration also prevents it from coming back at next boot.

Compare the requested forwards in `spec.nics` with the ports the host assigned in `status.forwards`. Roost can generate the MAC address for each interface.

```sh
roost -o json vm show site
```

For a single port, `roost vm set site --remove-forward 8000` removes the forward by guest port. To add it back, use `roost vm set site --forward 8080:8000`. Restart the VM after a change. The steps below show the equivalent removal using a file.

In this example `lan` is the name of the card and `port-8000` is the name Roost gave the forward. In a [JSON patch](/docs/virtual-machines/#change-settings), `null` removes just that entry. Save the following as `unpublish.json`.

```json
{
  "nics": { "lan": { "forwards": { "port-8000": null } } }
}
```

Preview the patch. When it's safe to interrupt the guest, apply it and restart. Check that the forward is gone from both the configuration and the active ports.

```sh
roost vm set site --file unpublish.json --dry-run
roost vm set site --file unpublish.json
roost vm restart site
roost -o json vm show site
```

On the node, check that nothing is listening on the old port. Substitute the assigned host port if you let Roost choose one. With the Linux `ss` tool, expect just the header.

```sh
ss -ltn 'sport = :8080'
```

To disconnect the whole card, use `{"nics":{"lan":null}}` as the patch and follow the same steps. That removes its forwards too. To add a card back without publishing a port, use `{"nics":{"lan":{"network":"user","reach":"internet"}}}`.

When you're done with `site`, [remove the test VM and its disk](/docs/start/#optional-cleanup) using `site` in place of `my-first-vm`. Keep `my-first-vm` for the next example.

## Limit outbound access

On a Mac, a new VM from an image starts offline by default. QEMU/HVF is offline only. On VZ you can opt into [unrestricted networking](/docs/macos/#choose-a-backend-for-other-guests) with `--reach all`. **This gives the guest access to the Mac and the LAN.**

On Linux KVM the VM gets a virtual network card (`--network user`) by default. `--reach` controls the destinations it can contact. Here `lan` names an access policy. You can use that policy on a card with any name. The broadest option also requires `network.expose`.

| Choice | What the guest can reach |
| --- | --- |
| `--network none` | No network card. The guest agent uses a separate channel. |
| `--reach internet` | Public addresses and DNS through the host's resolver. Default for VMs with a deletion time that you choose, and for those deleted as soon as they stop. |
| `--reach lan` | Internet plus the local network and private networks behind the router. Default for all other VMs. |
| `--reach all` | Addresses the host can reach, including the host itself, VPNs and containers. Requires `network.expose`. |

These defaults are for new VMs. If you change when an ephemeral VM ends, it keeps its reach. Only a persistent VM that becomes ephemeral can go from `lan` to `internet`.

Services bound only to the host's `127.0.0.1` or `::1` stay private even with `all`.

To restrict an existing VM, change its setting and restart it. This interrupts the guest's work.

```sh
roost vm set my-first-vm --reach internet
roost vm stop my-first-vm
roost vm start my-first-vm
```

The LAN follows the host's route to the internet. A second host interface can require `all`. Public router addresses may still expose services back into a LAN. Address rewriting on a Kubernetes node and VPNs without their own interface can make `lan` broader than expected.

Roost doesn't yet provide a private network between VMs. Two VMs on one node can communicate through a forward bound to the node's LAN address if the connecting VM has `--reach all`.
