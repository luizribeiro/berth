---
title: Defaults and limits
description: Trace a new VM's settings to their source, set fleet and project limits, choose how long new VMs live and clear the changes.
---

Give VMs in `lab` a minute to shut down and cap them at one CPU each. A VM can request a different timeout. An explicit CPU request still has to fit the limit.

Use the [`home` context and Debian image on `attic`](/docs/fleet/#choose-where-a-vm-runs) and the [`lab` project](/docs/access/#give-ana-a-project). If you skipped permissions, check that `lab` is free with `roost --context home access project list`, then run `roost --context home access project set lab`.

## Trace a setting

Read the settings through `attic` to see what a new VM in `lab` would get there. If Roost reports a concurrent change, check for other edits before retrying.

```sh
roost --context home --via attic fleet settings
roost --context home --via attic access project show lab
roost --context home --via attic node settings attic
roost --context home --via attic settings show --project lab --node attic
```

Check `DEFAULT` and `FROM` for [guest agent installation](/docs/guest-agent/) and shutdown time. Roost uses the first value it finds.

1. The VM's own request
2. Project defaults
3. Node defaults
4. Fleet defaults
5. Built-in defaults

Nodes have no say in [how long a new VM lives](#choose-whether-new-vms-stay) by default. For that, the project comes right before the fleet.

`AT MOST` and `SAYS` show the strictest applicable limit and who set it. Local limits in `node.toml` also apply. If `MANAGER` names a [configuration manager](/docs/declarative/), edit its configuration.

### Capacity and shutdown time

Use `node settings` for the CPU, memory and disk capacity a node offers across all its VMs. For example, `node settings attic --vcpus 8` caps the whole node at eight virtual CPUs. [CPU overcommit](/docs/architecture/#how-a-node-shares-cpu-time) can further restrict that total. Use `node set` for [placement labels and pools](/docs/placement/).

On a system service, the node's `--shutdown-timeout` covers all its VMs together when the host shuts down. The `--stop-timeout` default applies to each VM.

## Set a fleet policy

Use a test fleet where these values are unset. If you already have a policy, stick to the previews or record the original values to restore later. Preview a three-minute shutdown default and a maximum of four virtual CPUs per VM across the fleet.

```sh
roost --context home --via attic fleet settings --stop-timeout 3m --vm-vcpus 4 --dry-run
```

Apply the policy. Then give `lab` a one-minute timeout and a stricter limit of one virtual CPU per VM.

```sh
roost --context home --via attic fleet settings --stop-timeout 3m --vm-vcpus 4
roost --context home --via attic access project set lab --stop-timeout 1m
roost --context home --via attic fleet settings --project lab --vm-vcpus 1
roost --context home --via attic settings show --project lab --node attic
roost --context home --via attic settings show --project default --node attic
```

Look for `stop.gracefulTimeoutSeconds` from project `lab` and `cpu.vcpus` limited to one. In `default`, expect the fleet values unless a node or project setting takes precedence.

The project owns the timeout. Both CPU limits belong to the fleet, so project editors can't raise them. The limit for `lab` survives deleting and recreating the project by name.

## Test the boundary

Try an explicit two-CPU request in `lab`. Expect the plan to fail because it exceeds the project limit. Then leave the CPU count out.

```sh
roost --context home --via attic vm create probe --project lab --on attic \
  --image debian-13 --cpus 2 --dry-run
roost --context home --via attic vm create probe --project lab --on attic \
  --image debian-13 --dry-run
```

Roost reduces the built-in default of two CPUs to one, so the second request can fit if the node has capacity. Neither command creates a VM. A tighter limit leaves existing VMs at their current size and blocks further increases beyond the limit. Use `vm show` with an existing VM's name and project to check its values and their sources.

[Other fleet limits](/docs/reference/cli/fleet/settings/) cover memory, total disk size per VM, CPU weight, agent installation and lifetime. With `--max-ttl`, new VMs need a [stop time or a hard end](/docs/lifetimes/#create-a-vm-that-ends-by-itself) within that duration.

Some limits decide how long VMs stay. `--vm-persistent off` allows no new VM that stays until somebody deletes it. With `--max-delete-after 30d`, a new ephemeral VM is deleted after 30 days unless it asks for less. Set both to give every new VM an end, including one whose request says nothing about it. VMs that you declare in a manifest are persistent, so `--vm-persistent off` refuses new ones. A persistent VM that exists can still move to another node, unless that node's own configuration has this limit.

## Choose whether new VMs stay

A new VM is ephemeral unless you say otherwise. Roost stops it after an hour in which nobody has used it, and deletes it once it has been stopped for seven days. [How long VMs live](/docs/lifetimes/) explains what counts as use and how people save a VM. A project can give its new VMs other times. Use the same options with `fleet settings` to set this for everybody.

```sh
roost --context home --via attic access project set lab --idle-timeout 2h --keep-stopped 14d
roost --context home --via attic settings show --project lab --node attic
```

Look for `idleTimeoutSeconds` and `keepStoppedSeconds` from project `lab`, and for `persistent`, which is built in. In a project for servers, set `--persistent on`. Its new VMs then stay until somebody deletes them.

- **Only new VMs follow the default.** Setting, changing or clearing it leaves the lifetime of every existing VM alone. Today's timers reach such a VM only if somebody takes back one of its timers or its hard end, or makes a persistent VM ephemeral. That takes `vm.power` if the VM could then be stopped sooner, and `vm.delete` if it could be deleted sooner. VMs that you [declare in a manifest](/docs/declarative/) are persistent whatever the default is.
- **The project comes before the fleet.** With `--persistent on`, the new VMs of one project stay even if the fleet says `off`. Limits still apply to both.
- **A persistent VM takes `vm.persist`.** Where new VMs are ephemeral, [`vm.create`](/docs/access/#give-ana-a-project) is enough for a request that says nothing about it. With `--persistent on`, it takes both rights.
- **The two timers also work with `--persistent on`.** They apply to every new ephemeral VM whose request names no hard end, so `settings show` lists them even if new VMs are persistent by default. It marks what holds only for ephemeral VMs with `if ephemeral`. An idle timeout is at least five minutes, and neither timer can be longer than 90 days.
- **With `--keep-stopped 0s`, stopping an ephemeral VM deletes it.** Such a new VM can reach the internet but [not your local network](/docs/networking/).
- **Deletion protection needs a persistent VM.** Where new VMs are ephemeral, a request that only says `--protected on` is refused. Say `--persistent` as well, or alone, because a persistent VM is protected anyway.

There is no default for a hard end. Use the limit `--max-delete-after`, which also gives an end to new ephemeral VMs that name none. The two timers stay as they would be without it, so Roost still stops and deletes a VM that nobody uses. A worker that a VM creates with a [grant](/docs/grants/) can be busy with work that Roost doesn't see as use. If it has a hard end, it gets only the timers that you set for the project or the fleet.

Update all nodes and clients before you set these defaults. An older home node refuses to store them, and any other older node ignores them. A node from before new VMs were ephemeral makes a persistent VM of a request that says nothing. An older client can read settings that have them, but refuses to write them back. VMs that you declare with an older `roost apply` stay persistent. If every new VM must have an end, set the limits, because a node that doesn't know a limit creates no VMs under it.

## Clear the example settings

Use `none` to remove a value at the level where you set it. For a fleet that started with these fields unset, clear just the examples and verify the result.

```sh
roost --context home --via attic access project set lab --stop-timeout none \
  --idle-timeout none --keep-stopped none
roost --context home --via attic fleet settings --project lab --vm-vcpus none
roost --context home --via attic fleet settings --stop-timeout none --vm-vcpus none
roost --context home --via attic fleet settings
roost --context home --via attic settings show --project lab --node attic
```

Check that the effective values match your first reading. Fleet settings always exist, even when empty.
