---
title: Fleet recovery
description: Prepare a backup authority, revoke access, retire a node and recover a lost or compromised home node.
---

Start on a trusted administrator's device with the [`home` context](/docs/fleet/#choose-a-connection). In this fleet `attic` records membership and policy, and `cellar` is the other node. Keep both for the later examples. The removal and replacement steps below are for when you need them.

## Prepare a second authority

An **authority** signs membership and recovery decisions. If you lose the only private authority key, you can't sign a home transfer. While the fleet is healthy, mount two separate protected storage devices. Substitute the path of your [first authority key](/docs/fleet/#create-the-fleet-on-attic) and an unused backup path.

```sh
berth --context home fleet status
berth --context home fleet authority add backup --key-file /media/backup/authority.pem \
  --authority-key /media/primary/authority.pem
berth --context home fleet status
```

Verify the new public key and record it with the fleet ID. Keep the private keys offline and separate. [Removing an authority](/docs/reference/cli/fleet/authority/remove/) ends its signing power. Check `fleet status` again after removal. You can't remove the last authority. Previous removals still stand. [Appliances](/docs/appliance/#update-or-roll-back) keep separate trust records for updates.

## Withdraw access

Identify the affected member by ID, especially if names overlap. On a trusted device, check the relevant list.

```sh
berth --context home access device list
berth --context home access token list
berth --context home fleet invite list
berth --context home node list -o json
```

For a node, use `status.id` from its entry in `items`.

| What happened | What to do |
| --- | --- |
| An unused invite leaked | Cancel it with `berth --context home fleet invite revoke INVITE_ID`. Anyone who joined earlier keeps access. |
| An invite may already have been used by a stranger | Use the authority command below with the invite ID. This shuts out the node or device that used it too. |
| A laptop or automation key was stolen | Use `berth --context home fleet revoke KEY_ID`. Without an authority key the home node must answer. |
| A node was compromised or the home is unreachable | Use the authority command below through a trusted surviving node. A revoked home needs a replacement. |

For an authority-signed removal, replace `TARGET_ID` with the intended invite, key or node ID. The command takes effect immediately.

```sh
berth --context home fleet revoke TARGET_ID --authority-key /media/primary/authority.pem
```

A stolen key could have approved other devices or tokens. Add [`--with-approved`](/docs/reference/cli/fleet/revoke/) to revoke those keys and further approvals down the chain. The device making the request is spared when it appears among those descendants.

Read the report for surviving keys, refusals and unreachable nodes. Repeat the relevant list and check which keys are marked revoked or which node disappeared. An offline machine can enforce a removal only after learning it.

## Retire a node

Move the home first if it's the node you plan to remove. For a planned retirement of `cellar`, inspect the host and its workloads while it's reachable. Look for `cellar` in the VM list across projects. Match `status.id` from `node show` to the `NODE` column for images and `status.node` for volumes, including retained disks.

```sh
berth --context home node show cellar -o json
berth --context home vm list
berth --context home volume list -o json
berth --context home image list
berth --context home node remove cellar --dry-run
```

A successful preview checks membership removal. **Running VMs can keep running and disks stay on the machine.** Stop workloads, save any needed data and arrange a replacement for any [relay](/docs/connections/#retire-a-relay) there before giving up fleet access.

When ready, run `berth --context home node remove cellar`. Check `berth --context home --via attic node list` and confirm `cellar` is absent. Removal clears node-specific access entries, local user mappings and grants created by that node's services or local administrators. A trusted machine can [join again with a fresh invite](/docs/fleet/#join-cellar). Review its permissions again.

## Replace a home node

Wait out a temporary outage. If `attic` is permanently lost, use a trusted surviving node such as `cellar`. First inspect its [signed history](/docs/architecture/#how-nodes-learn-about-changes).

```sh
berth --context home --via cellar fleet status -o json
berth --context home fleet home set cellar --authority-key /media/primary/authority.pem --dry-run
```

The first command shows the latest change number in `seq`. Compare `epoch`, `seq` and `head` with trusted records and the views of other surviving nodes. The preview asks all reachable nodes and normally keeps the changes they know. Changes known only to an unreachable node can be lost. Adding `--via cellar` to the preview limits the history to that node's view. Use that only if you have verified which history to trust.

If someone may have tampered with the old home, find the last trusted `seq` in independent records from before the incident. The newest number alone can't tell you when compromise began. For example, if 42 was the last trusted change, inspect what would be lost.

```sh
berth --context home fleet home set cellar --authority-key /media/primary/authority.pem \
  --after 42 --dry-run
```

**A cutoff discards later changes**, including changes to projects and permissions. Recreating a project by name gives it a new identity. Review the numbered changes in the preview. Removals normally survive. [`--forget-removals`](/docs/reference/cli/fleet/home/set/) can restore access for removed devices, tokens and nodes. Removals signed by a remaining authority still stand.

Once satisfied, repeat the chosen preview without `--dry-run`. Check `berth --context home --via cellar fleet status` and `berth --context home node list` for the new home. Revoke a compromised former home or remove a retired one, then [check effective permissions](/docs/access/#check-the-resulting-permissions).

Next, [manage resources from a file](/docs/declarative/).
