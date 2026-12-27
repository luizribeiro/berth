---
title: Fleet recovery
description: Prepare a backup authority, revoke access, retire a node and recover a lost or compromised home node.
---

Use the [`home` context](/docs/fleet/#choose-a-connection) on a trusted administrator device. The examples cover separate incidents. If you plan to use `cellar` to replace the home node `attic`, skip [retiring it](#retire-a-node).

## Prepare a second authority

Losing your only authority key prevents you from transferring the home node. While the fleet is healthy, mount two separate protected drives. Substitute your [first authority key](/docs/fleet/#create-the-fleet-on-attic) and an unused backup path.

```sh
roost --context home fleet status
roost --context home fleet authority add backup --key-file /media/backup/authority.pem \
  --authority-key /media/primary/authority.pem
roost --context home fleet status
```

Record the new public key with the fleet ID. Store the private keys separately offline. [Removing an authority](/docs/reference/cli/fleet/authority/remove/) ends its signing power and leaves previous removals in force. Check `fleet status` after removal. You can't remove the last authority. [Appliances](/docs/appliance/#check-the-running-system) keep separate trust records for updates.

## Withdraw access

Use IDs to avoid name collisions. Check the relevant list.

```sh
roost --context home access device list
roost --context home access token list
roost --context home fleet invite list
roost --context home node list -o json
```

For a node, use `status.id` from its entry in `items`.

| What happened | What to do |
| --- | --- |
| An unused invite leaked | Cancel it with `roost --context home fleet invite revoke INVITE_ID`. Anyone who joined earlier keeps access. |
| An invite may already have been used by a stranger | Use the authority command below with the invite ID. This shuts out the node or device that used it too. |
| A laptop or automation key was stolen | Use `roost --context home fleet revoke KEY_ID`. Without an authority key the home node must answer. |
| A node was compromised or the home is unreachable | Use the authority command below through a trusted surviving node. A revoked home needs a replacement. |

For an authority-signed removal, replace `TARGET_ID` with the intended invite, key or node ID. The command takes effect immediately.

```sh
roost --context home fleet revoke TARGET_ID --authority-key /media/primary/authority.pem
```

A stolen key could have approved other devices or tokens. Add [`--with-approved`](/docs/reference/cli/fleet/revoke/) to revoke those keys and further approvals down the chain. The device making the request is spared when it appears among those descendants.

Check the report for surviving keys, refusals and unreachable nodes. Repeat the list to confirm the revocations. Offline nodes enforce removals once they receive them.

## Retire a node

Move the home first if it's the node you plan to remove. For a planned retirement of `cellar`, inspect the host and its workloads while it's reachable. Look for `cellar` in the VM list across projects. Match `status.id` from `node show` to the `NODE` column for images and `status.node` for volumes, including retained disks.

```sh
roost --context home node show cellar -o json
roost --context home vm list
roost --context home --via cellar volume list -o json
roost --context home image list
roost --context home node remove cellar --dry-run
```

The preview checks membership removal. **VMs can keep running and disks stay on the machine.** Stop workloads, save needed data and replace any [relay](/docs/connections/#retire-a-relay) on the node before giving up access.

When ready, run `roost --context home node remove cellar`. Check `roost --context home --via attic node list` and confirm `cellar` is absent. Removal clears node-specific access entries, local user mappings and grants created by that node's services or local administrators. A trusted machine can [join again with a fresh invite](/docs/fleet/#join-cellar). Review its permissions again.

## Replace a home node

Wait out a temporary outage. If `attic` is permanently lost, use a trusted surviving node such as `cellar`. First inspect its [signed history](/docs/architecture/#how-nodes-learn-about-changes).

```sh
roost --context home --via cellar fleet status -o json
roost --context home fleet home set cellar --authority-key /media/primary/authority.pem --dry-run
```

Compare `epoch`, `seq` and `head` against trusted records and other surviving nodes. The preview normally preserves changes known to reachable nodes. Changes known only to an unreachable node can be lost. Adding `--via cellar` limits the preview to that node's history. Do this only after verifying which history to trust.

If someone may have tampered with the old home, find the last trusted `seq` in independent records from before the incident. The newest number alone can't tell you when compromise began. For example, if 42 was the last trusted change, inspect what would be lost.

```sh
roost --context home fleet home set cellar --authority-key /media/primary/authority.pem \
  --after 42 --dry-run
```

**A cutoff discards later changes**, including changes to projects and permissions. Recreating a project by name gives it a new identity. Review the numbered changes in the preview. Removals normally survive. [`--forget-removals`](/docs/reference/cli/fleet/home/set/) can restore access for removed devices, tokens and nodes. Removals signed by a remaining authority still stand.

Once satisfied, repeat the chosen preview without `--dry-run`. Check `roost --context home --via cellar fleet status` and `roost --context home node list` for the new home. Revoke a compromised former home or remove a retired one, then [check effective permissions](/docs/access/#check-the-resulting-permissions).
