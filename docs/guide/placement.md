---
title: VM placement
description: Compare nodes, narrow the choice with pools and labels, and see which settings apply to a new VM.
---

**Placement** is how Roost chooses the node that will run a new VM. You can ask for one machine, pick a group or leave the choice to Roost.

Use an administrator's `home` context from [Your first fleet](/docs/fleet/), with the [Debian image](/docs/start/#get-a-debian-image) available on `attic`.

## Read a plan

A **plan** shows which nodes can run a VM and how they rank. Compare automatic placement with a request for `attic`. Both commands enter through `attic` so it can supply the image, and both leave the fleet unchanged.

```sh
berth --context home --via attic vm create worker --image debian-13 --dry-run
berth --context home --via attic vm create worker --image debian-13 --on attic --dry-run
```

Start with **WHY NOT**. A node might lack memory, a required volume or a free port. Stopped VMs still count against capacity. Among the nodes that qualify, the highest **SCORE** wins. Room to spare, a local copy of the image and recent failures all affect the score.

The plan shows the image digest. Roost uses that fingerprint to pin a named image during creation. A dry run reserves nothing. Running the command again without `--dry-run` makes a fresh plan.

## Choose a group of nodes

A **node pool** groups machines for a particular kind of work. A [storage pool](/docs/storage/) holds data on one node. A **label** is a key and value you assign to describe a machine.

Put `attic` and `cellar` in a pool called `builds`. Mark `attic` as the machine upstairs, then ask for a plan that requires both the pool and the label.

```sh
berth --context home node set attic --pool builds --label floor=upstairs
berth --context home node set cellar --pool builds
berth --context home --via attic vm create worker --image debian-13 \
  --pool builds --require floor=upstairs --dry-run
```

Only `attic` matches. Drop `--require` to consider both nodes. Choose one of `--pool`, `--on` or `--somewhere` (automatic placement, the default). A node marked `explicit-only` needs `--on` even if it belongs to the pool. The global `--via` option chooses which node receives your request. The VM can run elsewhere.

## Require a feature or express a preference

A **capability** is a feature the software running the VM can provide. For example, add `--require-capability identity.vmgenid` if the guest needs to detect that it's a copy. If you see a permission error, check [access to the project and its resources](/docs/access/) before adjusting placement.

In a VM's JSON spec, `placement.require.arch` selects a CPU architecture and `placement.require.notOn` excludes named nodes. Preferences only change the ranking. Use `placement.prefer.near` to favor the node running another named VM. The default `balanced` strategy favors spare capacity. Set `placement.prefer.strategy` to `pack` to favor fuller nodes.

Roost normally exposes the host CPU model. You can request a versioned model such as `EPYC-v4` in `cpu.model`. Roost records the guest's virtual hardware layout, called its **ABI**, and checks compatibility on restart.

## Find the setting that applies

A **default** fills in a value you left out. A **limit** sets a boundary even when you supply the value. Check what a new VM in the default project would get on `attic`.

```sh
berth --context home settings show --project default --node attic
berth --context home node settings attic
```

For settings such as agent installation, the VM's own choice comes first, followed by project, node, fleet and built-in defaults. The strictest applicable limit wins. Changing a default affects new VMs. Use `berth vm show` with an existing VM's name to see where its settings came from.

Use `node set` for the fleet's labels and pools. Use `node settings` for the CPU, memory and disk capacity the node offers. Local limits in `node.toml` still apply. On a system service, the node's `--shutdown-timeout` covers all VMs together while `--stop-timeout` sets the default for each VM. [CPU overcommit](/docs/architecture/#how-a-node-shares-cpu-time) changes how many vCPUs a node can assign. CPU weight determines how busy guests share CPU time.
