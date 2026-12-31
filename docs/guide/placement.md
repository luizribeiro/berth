---
title: VM placement
description: Compare nodes, narrow the choice with pools and labels, and see which settings apply to a new VM.
---

Compare which hosts can run a VM, then narrow the choice by pool, label or required feature. Use the administrator's [`home` context and Debian image on `attic`](/docs/fleet/#choose-where-a-vm-runs).

## Choose a backend

Run `roost --context home node capabilities` to compare architectures and features. For storage, run `roost --context home --via attic storage capabilities` for each candidate, substituting its name for `attic`.

The `state` row identifies each backend offer as reported, blocked, stale, offline or unknown. In the feature rows, `no` means a current offer lacks the feature and `?` means the table has no usable answer. Look below the table for reported problems or add `-o json` to inspect the offers. In the storage report, check `AVAILABLE` and `WHY NOT`. An older node may leave a pool capability unknown. Use a VM dry run to check the full combination of settings.

When you create a VM from an image, placement skips nodes that report image isolation as unavailable. A ready image name alone is insufficient. You can still attach a compatible [existing volume](/docs/storage/) on such a node.

At creation, `--backend` requires one backend and `--prefer-backend` allows a compatible alternative. The VM remembers its hardware and backend for later boots. Changing a preference leaves that choice in place. To relocate an existing guest, [check where it can run](/docs/portability/).

## Read a plan

Compare automatic placement with a request for `attic`. Both previews go through `attic` so it can supply the image.

```sh
roost --context home --via attic vm create worker --image debian-13 --dry-run
roost --context home --via attic vm create worker --image debian-13 --on attic --dry-run
```

Check `WHY NOT` for missing memory, volumes or free ports. Stopped VMs still count against capacity. If Roost stopped one because nobody used it or its time was up, only its disks do. The eligible node with the highest `SCORE` wins. Spare capacity, a local image and recent failures all affect the score.

Roost pins the named image by digest. A preview reserves nothing. Running the command without `--dry-run` makes a fresh plan.

## Choose a group of nodes

Group hosts for build jobs in a node pool called `builds`. This leaves [storage pools](/docs/storage-pools/) on their original hosts.

Check existing memberships, labels and [permissions](/docs/access/) before adding nodes. Roles on `/pools/builds` can cover member nodes and their storage. VM permissions still come from the VM, its project and wider access rules.

```sh
roost --context home node show attic
roost --context home node show cellar
roost --context home access acl list
roost --context home access effective /pools/builds
```

`access effective` checks your own permissions. In the access list, look for roles assigned on `/pools/builds` and inherited from `/`. Check each role with `access role show` and use `access effective /pools/builds --user ana` to check a particular user.

Adding the first member creates the pool. Label `attic` with its location, then require both the pool and the label.

```sh
roost --context home node set attic --pool builds --label floor=upstairs
roost --context home node set cellar --pool builds
roost --context home --via attic vm create worker --image debian-13 \
  --pool builds --require floor=upstairs --dry-run
```

Only `attic` matches. Drop `--require` to consider both nodes. Choose one of `--pool`, `--on` or `--somewhere` (automatic placement, the default). A node marked `explicit-only` needs `--on` even if it belongs to the pool. The global `--via` option chooses which node receives your request. The VM can run elsewhere.

### Remove a member

Undo the changes you made for this exercise. After removing `cellar`, run the plan without the label. Only `attic` belongs to the pool. Removing the last member leaves no candidates for `--pool builds`. The VMs already running stay where they are.

```sh
roost --context home node set cellar --no-pool builds
roost --context home --via attic vm create worker --image debian-13 --pool builds --dry-run
roost --context home node set attic --no-pool builds --unlabel floor
roost --context home node show attic
```

Review any ACLs that refer to the pool name before reusing it. Use [`node set`](/docs/reference/cli/node/set/) with `--explicit-only true` if you want to reserve a host for named requests. Set it to `false` to make the host eligible for automatic placement again.

## Require a feature or express a preference

Add `--require-capability identity.vmgenid` if a guest needs to detect that it's a copy. For permission errors, [check access](/docs/access/) before adjusting placement.

In a VM's JSON spec, `placement.require.arch` selects a CPU architecture and `placement.require.notOn` excludes named nodes. Preferences only change the ranking. Use `placement.prefer.near` to favor the node running another named VM. The default `balanced` strategy favors spare capacity. Set `placement.prefer.strategy` to `pack` to favor fuller nodes.

For a VM created from an image, Roost favors nodes that can keep the default network and restart policy. A Mac may still qualify by booting offline or using manual restarts. If your workload needs LAN access or automatic recovery, request `--reach lan` or `--run-strategy rerun-on-failure` explicitly. Roost excludes nodes that can't provide those settings.

Roost exposes the host CPU model by default. To request a versioned model, set `cpu.model` to a value such as `EPYC-v4`. Roost records the virtual hardware layout (ABI) and checks compatibility on restart. If you plan to switch an ARM64 guest between backends, [check the requirements](/docs/portability/#change-the-backend) before you create it.

## Find the setting that applies

If the plan rejects a VM even when the node has room, check [defaults and limits](/docs/settings/) for that project and node.
