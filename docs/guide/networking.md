---
title: Networking
description: Set outbound access for a VM and connect to a guest service from the laptop or the host.
---

For a service you only need on your laptop, use `vm connect`. To make a service available at a fixed port on the node, set up a forward. The VM's outbound access is a separate choice.

## Reach a guest service from your laptop

Suppose a development server in `web` listens on port 8080. Run this on your laptop.

```sh
berth vm connect web 8080
```

The command listens on a free local port and prints the address. Use that address while the command runs. To choose a local port yourself, run `berth vm connect web 8080 --listen 127.0.0.1:9000`.

The [guest agent](/docs/guest-agent/) reaches services listening on the guest's loopback interface, even with no network card. Without the agent, the port needs a forward.

## Publish a port on the node

Create a VM that forwards host port 8080 to guest port 80.

```sh
berth vm create site --image debian-13 --forward 8080:80
```

Once the guest has a web server listening on its network interface, open `http://127.0.0.1:8080` **on the node**. To expose it on a LAN, specify an address the node owns, such as `--forward 192.0.2.10:8080:80`, and configure the host firewall. Anyone who can reach that address and port can reach the service.

## Limit outbound access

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

The LAN follows the host's route to the internet. A second interface can require `all`. Public router addresses may still expose services back into a LAN. Address rewriting on a Kubernetes node and VPNs without their own interface can make `lan` broader than expected.

Roost doesn't yet provide a private network between VMs. Two VMs on one node can communicate through a forward bound to the node's LAN address if the connecting VM has `--reach all`.
