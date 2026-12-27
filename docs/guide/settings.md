---
title: Defaults and limits
description: Trace a new VM's settings to their source, set fleet and project limits, test a request and clear the changes.
---

A **default** fills in a value you leave out. A **limit** sets a boundary even if you supply the value yourself. For example, a project can give guests extra time to shut down while the fleet caps how many CPUs each guest gets.

Use the administrator laptop and `home` context from [Your first fleet](/docs/fleet/), with `debian-13` on `attic` and the [lab project](/docs/access/#give-ana-a-project). If you skipped the access lesson, check that `lab` is free with `berth --context home access project list`. Then run `berth --context home access project set lab`.

## Trace a setting

Use `--via attic` throughout so each command reads from the same node. If Roost reports that the object changed, read the settings again and check for other edits before retrying.

Read the fleet, project and node settings, then see what a new VM in `lab` would get on `attic`.

```sh
berth --context home --via attic fleet settings
berth --context home --via attic access project show lab
berth --context home --via attic node settings attic
berth --context home --via attic settings show --project lab --node attic
```

Read **DEFAULT** and **FROM** together. For the stop timeout and [guest agent installation](/docs/guest-agent/), Roost takes the first value it finds in this order.

1. The VM's own request
2. Project defaults
3. Node defaults
4. Fleet defaults
5. Built-in defaults

**AT MOST** and **SAYS** show the strictest applicable limit and who set it. Local limits in the node's `node.toml` also apply. If **MANAGER** names a [configuration manager](/docs/declarative/), make changes in that configuration.

### Capacity and shutdown time

Use `node settings` for the CPU, memory and disk capacity a node offers across all its VMs. For example, `node settings attic --vcpus 8` caps the whole node at eight virtual CPUs. [CPU overcommit](/docs/architecture/#how-a-node-shares-cpu-time) can further restrict that total. Use `node set` for [placement labels and pools](/docs/placement/).

On a system service, the node's `--shutdown-timeout` covers all its VMs together when the host shuts down. The `--stop-timeout` default applies to each VM.

## Set a fleet policy

Use a test fleet where these values are unset. If you already have a policy, stick to the previews or record the original values to restore later. Preview a three-minute shutdown default and a maximum of four virtual CPUs per VM across the fleet.

```sh
berth --context home --via attic fleet settings --stop-timeout 3m --vm-vcpus 4 --dry-run
```

Apply the policy. Then give `lab` a one-minute timeout and a stricter limit of one virtual CPU per VM.

```sh
berth --context home --via attic fleet settings --stop-timeout 3m --vm-vcpus 4
berth --context home --via attic access project set lab --stop-timeout 1m
berth --context home --via attic fleet settings --project lab --vm-vcpus 1
berth --context home --via attic settings show --project lab --node attic
berth --context home --via attic settings show --project default --node attic
```

Look for `stop.gracefulTimeoutSeconds` from project `lab` and `cpu.vcpus` limited to one. In `default`, expect the fleet values unless a node or project setting takes precedence.

The timeout belongs to the project. Both CPU limits belong to the fleet. Someone who can edit the project alone can't lift its limit. The fleet applies that limit by name, even if you delete `lab` and create it again.

## Test the boundary

Try an explicit two-CPU request in `lab`. Expect the plan to fail because it exceeds the project limit. Then leave the CPU count out.

```sh
berth --context home --via attic vm create probe --project lab --on attic \
  --image debian-13 --cpus 2 --dry-run
berth --context home --via attic vm create probe --project lab --on attic \
  --image debian-13 --dry-run
```

Roost reduces the built-in default of two CPUs to one, so the second request can fit if the node has capacity. Neither command creates a VM. A tighter limit leaves existing VMs at their current size and blocks further increases beyond the limit. Use `vm show` with an existing VM's name and project to check its values and their sources.

[Other fleet limits](/docs/reference/cli/fleet/settings/) cover memory, total disk size per VM, CPU weight, agent installation and lifetime. With `--max-ttl`, new VMs need a [stop or deletion timer](/docs/sandboxes/) within that duration.

## Clear the example settings

Use `none` to remove a value at the level where you set it. For a fleet that started with these fields unset, clear just the examples and verify the result.

```sh
berth --context home --via attic access project set lab --stop-timeout none
berth --context home --via attic fleet settings --project lab --vm-vcpus none
berth --context home --via attic fleet settings --stop-timeout none --vm-vcpus none
berth --context home --via attic fleet settings
berth --context home --via attic settings show --project lab --node attic
```

Check that the effective values match your first reading. Fleet settings always exist, even when empty.
