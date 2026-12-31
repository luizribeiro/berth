---
title: Use the HTTP API
description: Query a local node, interpret the API reference and handle concurrent changes and errors.
---

The CLI sends HTTP requests to `roostd` under `/v1`. You can make the same requests with `curl`.

## List your VMs

On the Linux host running the [default user instance](/docs/installation/#run-as-your-own-user), connect over its Unix socket. The hostname `roost` in the URL needs no DNS entry.

```sh
curl --unix-socket "$XDG_RUNTIME_DIR/roost/default/api.sock" \
  'http://roost/v1/vms?project=default'
```

Read `items` for the VMs you can see. Check `unreachable` for nodes that didn't answer. An empty list with missing nodes can't tell you whether a particular VM is gone.

The system service uses `/run/roost/api.sock`. Local requests identify you through your operating system account. On a remote fleet connection, the CLI signs requests with a device or token key. Inside a VM, the [guest API](/docs/grants/) exposes a restricted set of requests through `/run/roost-guest/api.sock`.

## Read usage and guest processes

[Roostop](/docs/roostop/) reads `GET /v1/telemetry` from each node. Results include the local VMs you can read and host measurements if you have `node.read`. Add `?project=default` to filter the VMs. A missing counter means the node couldn't supply that reading.

`GET /v1/vms/{vm}/processes` requests a bounded sample from the guest agent. It requires `vm.process.read`. The guest supplies process names and usage figures. Command-line arguments are omitted.

## Requests from inside a guest

A guest's own requests go through the [guest agent's socket](/docs/grants/#inspect-what-the-guest-can-do). Run these calls inside the guest as root or a member of `roost-guest`, with the guest API enabled on the node. They concern the calling VM. Creating child VMs needs a separate grant.

| Request | Result |
| --- | --- |
| `GET /v1/self` | The VM's current identity, name and expiry. |
| `GET /v1/self/metadata` | Its ID, name, hostname and authorized public SSH keys. |
| `GET /v1/self/quota` | Limits and usage for the guest's grants. Run this on a guest hosted by the home node. |
| `POST /v1/self/ready` | Record a readiness event once per VM run. |
| `DELETE /v1/self` | **Delete the calling VM and its new disks.** Only a VM with a deletion timer can make this request. Save results outside the VM first. |

An agent marked `ready` can accept commands while your application is still starting. When the application is ready for work, it can signal that separately. For the [runner on `attic`](/docs/grants/#prepare-the-runner), start watching [events](/docs/operations/#watch-changes-and-check-access) on the administrator laptop **before** sending the signal.

```sh
roost --context home --via attic events --project default
```

In a second terminal on the laptop, [open a CLI shell](/docs/connections/#install-just-the-cli), then [open a shell in the runner](/docs/grants/#ask-for-a-worker-from-inside-the-runner). If the guest has `curl`, run this inside it.

```sh
curl --unix-socket /run/roost-guest/api.sock -X POST http://roost/v1/self/ready
```

Expect an empty response on success (HTTP 204). Look for `the guest is ready` with the runner's name in the first terminal. Repeating the request during the same run won't produce another event. Use `--since 0` to include earlier events and **Ctrl+C** to stop watching.

## Read an endpoint

Find `GET /v1/vms` in the [HTTP reference](/docs/reference/api/). The [OpenAPI 3.1 document](/openapi.json) describes request and response fields and includes several Roost-specific entries.

| Entry | What to check |
| --- | --- |
| `x-roost-auth` | Who can call it. Some requests are public. Others require an authenticated identity, an invite, a fleet authority, a local administrator or another node. |
| `x-roost-target` and `x-roost-privilege` | Which object and [permission](/docs/access/) the node checks. |
| `x-roost-uses` | Additional permissions the inputs can require, such as `image.use` when creating a VM. |
| `x-roost-guest` | Whether a guest can call it about itself (`self`), within a grant (`granted`), or never. |
| `x-roost-runs-on` | Any node, the home node, the VM's host, the node chosen by placement, or all nodes with results combined. |

## Make a change

Preview a VM with `POST /v1/placement/plan`. If the spec names images, copy the plan's `pins` into the create request. Each **pin** binds the image name to its exact digest so a change in the catalog can't silently change what boots. The CLI supplies these pins automatically. The plan's `lifetime` says whether the VM would be `persistent` or `ephemeral` on the node that comes first, and with which times. It is missing if no node can take the VM, if the VM exists already, if you may not read VMs in that project, if a guest asks, or if the node is an older one.

**Say `"persistent": true` in the spec if the VM shall stay.** A new VM is [ephemeral](/docs/lifetimes/) otherwise, unless the project or the fleet has another default. The answer has the lifetime in `spec`: `persistent`, and the timers of a VM that ends. If you aren't allowed to read the VM, the answer only repeats what you asked for. A spec without `persistent` then doesn't mean that the VM stays.

Creating the VM with `POST /v1/vms` returns `202 Accepted` and a body with `vm` and `operation`. Use `operation.id` with `GET /v1/operations/{operation}` to [follow the work](/docs/operations/) until it succeeds or fails.

For an existing VM, `PATCH` changes selected fields, `PUT` replaces the spec and `DELETE` requests removal. Use `dryRun=true` where supported to preview changes. Check [who manages the object](/docs/declarative/) before writing.

A single VM's `GET` response includes an `ETag` header identifying that version. Send the value, including its quotes, in `If-Match` on the update. If another writer got there first, the node returns `412`. Read the VM again and reconsider your change.

## Handle errors and streams

An error response carries a JSON problem document. Branch on `code`, display `detail` and any `hint`, and use `fields` to locate invalid input. Match `requestId` to the audit log. A conflict (`409`) calls for checking current state. For `outcome_unknown`, check whether the change took effect before resending it.

Check the response type before decoding it. `GET /v1/events` streams one JSON object per line. Image transfers carry binary data. Console, command and connection endpoints switch to a WebSocket for two-way communication.
