---
title: Use the HTTP API
description: Query a local node, interpret the API reference and handle concurrent changes and errors.
---

The CLI talks to the daemon through an **API**, a set of HTTP requests under `/v1`. Try a read-only request on the host running the [default user instance](/docs/installation/#run-as-your-own-user).

## List your VMs

A **Unix socket** is a local connection identified by a file path. Here `curl` connects to the daemon through that socket. The hostname `berth` in the URL requires no DNS entry.

```sh
curl --unix-socket "$XDG_RUNTIME_DIR/berth/default/api.sock" \
  'http://berth/v1/vms?project=default'
```

Read `items` for the VMs you can see. Check `unreachable` for nodes that didn't answer. An empty list with missing nodes can't tell you whether a particular VM is gone.

The system service uses `/run/berth/api.sock`. Local requests identify you through your operating system account. On a remote fleet connection, the CLI signs requests with a device or token key. Inside a VM, the [guest API](/docs/grants/) exposes a restricted set of requests through `/run/berth-guest/api.sock`.

## Read an endpoint

An **endpoint** pairs a method with a path. Find `GET /v1/vms` in the [HTTP reference](/docs/reference/api/). The [OpenAPI 3.1 document](/openapi.json) describes request and response fields and includes several Roost-specific entries.

| Entry | What to check |
| --- | --- |
| `x-berth-auth` | Who can call it. Some requests are public. Others require an authenticated identity, an invite, a fleet authority, a local administrator or another node. |
| `x-berth-target` and `x-berth-privilege` | Which object and [permission](/docs/access/) the node checks. |
| `x-berth-uses` | Additional permissions the inputs can require, such as `image.use` when creating a VM. |
| `x-berth-guest` | Whether a guest can call it about itself (`self`), within a grant (`granted`), or never. |
| `x-berth-runs-on` | Any node, the home node, the VM's host, the node chosen by placement, or all nodes with results combined. |

## Make a change

Preview a VM with `POST /v1/placement/plan`. If the spec names images, copy the plan's `pins` into the create request. Each **pin** binds the image name to its exact digest so a change in the catalog can't silently change what boots. The CLI supplies these pins automatically.

Creating the VM with `POST /v1/vms` returns `202 Accepted` and a body with `vm` and `operation`. Use `operation.id` with `GET /v1/operations/{operation}` to [follow the work](/docs/operations/) until it succeeds or fails.

For an existing VM, `PATCH` changes selected fields, `PUT` replaces the spec and `DELETE` requests removal. Use `dryRun=true` where supported to preview changes. Check [who manages the object](/docs/declarative/) before writing.

A single VM's `GET` response includes an `ETag` header identifying that version. Send the value, including its quotes, in `If-Match` on the update. If another writer got there first, the node returns `412`. Read the VM again and reconsider your change.

## Handle errors and streams

An error response carries a JSON problem document. Branch on `code`, display `detail` and any `hint`, and use `fields` to locate invalid input. Match `requestId` to the audit log. A conflict (`409`) calls for checking current state. For `outcome_unknown`, check whether the change took effect before resending it.

Check the response type before decoding it. `GET /v1/events` streams one JSON object per line. Image transfers carry binary data. Console, command and connection endpoints switch to a WebSocket for two-way communication.
