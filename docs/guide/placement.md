---
title: VM placement
description: Compare nodes, narrow the choice with pools and labels, and see which settings apply to a new VM.
---

**Placement** is how Roost chooses the node that will run a new VM. You can ask for one machine, pick a group or leave the choice to Roost.

Use an administrator's `home` context from [Your first fleet](/docs/fleet/), with the [Debian image](/docs/start/#get-a-debian-image) available on `attic`.

## Choose a backend

A **backend** runs a VM's virtual hardware. Check `berth --context home node capabilities` to compare architectures and features. For storage, use `berth --context home --via attic storage capabilities` on each candidate node, substituting its name for `attic`.

At creation, `--backend` requires one backend and `--prefer-backend` allows a compatible alternative. The VM remembers its hardware and backend for later boots. Changing a preference leaves that choice in place. To relocate an existing guest, [check where it can run](/docs/portability/).

## Read a plan

A **plan** shows which nodes can run a VM and how they rank. Compare automatic placement with a request for `attic`. Both commands enter through `attic` so it can supply the image, and both leave the fleet unchanged.

```sh
berth --context home --via attic vm create worker --image debian-13 --dry-run
berth --context home --via attic vm create worker --image debian-13 --on attic --dry-run
```

Start with **WHY NOT**. A node might lack memory, a required volume or a free port. Stopped VMs still count against capacity. Among the nodes that qualify, the highest **SCORE** wins. Room to spare, a local copy of the image and recent failures all affect the score.

The plan shows the image digest. Roost uses that fingerprint to pin a named image during creation. A dry run reserves nothing. Running the command again without `--dry-run` makes a fresh plan.

## Choose a group of nodes

A **node pool** groups machines for a particular kind of work. A [storage pool](/docs/storage-pools/) holds data on one node. A **label** is a key and value you assign to describe a machine.

A pool is created by assigning membership. Check existing memberships and labels on both nodes before changing them. Review [access rules](/docs/access/) for `/pools/builds` first. Roles there can cover the member nodes and their storage. A VM's own permissions still come from the VM, its project and wider access rules, wherever it runs.

```sh
berth --context home node show attic
berth --context home node show cellar
berth --context home access acl list
berth --context home access effective /pools/builds
```

`access effective` checks your own permissions. In the access list, look for roles assigned on `/pools/builds` and inherited from `/`. Check each role with `access role show` and use `access effective /pools/builds --user ana` to check a particular user.

On the fresh fleet, put `attic` and `cellar` in a pool called `builds`. Mark `attic` as the machine upstairs, then ask for a plan that requires both the pool and the label.

```sh
berth --context home node set attic --pool builds --label floor=upstairs
berth --context home node set cellar --pool builds
berth --context home --via attic vm create worker --image debian-13 \
  --pool builds --require floor=upstairs --dry-run
```

Only `attic` matches. Drop `--require` to consider both nodes. Choose one of `--pool`, `--on` or `--somewhere` (automatic placement, the default). A node marked `explicit-only` needs `--on` even if it belongs to the pool. The global `--via` option chooses which node receives your request. The VM can run elsewhere.

### Remove a member

Undo the changes you made for this exercise. After removing `cellar`, run the plan without the label. Only `attic` belongs to the pool. Removing the last member leaves no candidates for `--pool builds`. The VMs already running stay where they are.

```sh
berth --context home node set cellar --no-pool builds
berth --context home --via attic vm create worker --image debian-13 --pool builds --dry-run
berth --context home node set attic --no-pool builds --unlabel floor
berth --context home node show attic
```

Review any ACLs that refer to the pool name before reusing it. Use [`node set`](/docs/reference/cli/node/set/) with `--explicit-only true` if you want to reserve a host for named requests. Set it to `false` to make the host eligible for automatic placement again.

## Require a feature or express a preference

A **capability** is a feature the software running the VM can provide. For example, add `--require-capability identity.vmgenid` if the guest needs to detect that it's a copy. If you see a permission error, check [access to the project and its resources](/docs/access/) before adjusting placement.

In a VM's JSON spec, `placement.require.arch` selects a CPU architecture and `placement.require.notOn` excludes named nodes. Preferences only change the ranking. Use `placement.prefer.near` to favor the node running another named VM. The default `balanced` strategy favors spare capacity. Set `placement.prefer.strategy` to `pack` to favor fuller nodes.

Roost normally exposes the host CPU model. You can request a versioned model such as `EPYC-v4` in `cpu.model`. Roost records the guest's virtual hardware layout, called its **ABI**, and checks compatibility on restart.

## Find the setting that applies

If the plan rejects a VM even when the node has room, check [defaults and limits](/docs/settings/) for that project and node.
