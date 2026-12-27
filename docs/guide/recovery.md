---
title: Fleet recovery
description: Prepare a backup authority, revoke access and recover a lost or compromised home node.
---

A fleet keeps its shared membership and permissions on the **home node**. A laptop can go missing while the home node is healthy. If the home node itself fails, the other nodes can keep running their VMs. First establish what you lost and which machines and keys you still trust.

## Prepare a second authority

An **authority** approves changes to who belongs to the fleet. Keep its private key offline between uses. Make sure another trusted authority is available before retiring one. With the first authority available, check the fleet and create a second key on separate protected storage. Replace both paths with yours.

```sh
berth fleet status
berth fleet authority add backup --key-file /media/backup/authority.pem \
  --authority-key /media/primary/authority.pem
berth fleet status
```

Check the new public key against your records. Store the two private keys separately. [Removing an authority](/docs/reference/cli/fleet/authority/remove/) stops trusting that key. Removals it already signed still stand. [Appliances](/docs/appliance/#update-or-roll-back) keep a separate list of keys for system updates.

## Withdraw access

Before revoking anything, check the name or ID on a trusted device. Review [who else the lost key approved](/docs/reference/cli/fleet/revoke/). Revoking with `--with-approved` also removes devices and tokens approved through that key, including further approvals down the chain.

| What happened | What to do |
| --- | --- |
| An unused invite leaked | Use [`fleet invite revoke`](/docs/reference/cli/fleet/invite/revoke/). If someone already used it, identify and revoke the new member. |
| A laptop or automation key was stolen | Look up the device or token with `berth access device list` or `berth access token list`. Use `berth fleet revoke` with its name or ID. Deleting your local copy leaves other copies usable. |
| A node is being retired | Save its data first. Preview [`node remove`](/docs/reference/cli/node/remove/) with `--dry-run`. Membership changes can't recover or erase local disks. |
| The home node is down and access must end now | Contact a surviving node and supply `--authority-key` to `fleet revoke`. A disconnected machine must receive the removal before it can enforce it. |

## Replace a home node

For a temporary outage, wait for the home node to return. For a permanent loss, choose a trusted surviving node. If you suspect compromise, review the history **before** selecting a replacement.

The fleet numbers its changes in sequence. By default a new home keeps the changes known to responding nodes. The following preview assumes you trust that history. Here `cellar` survives and the authority key is available locally.

```sh
berth --via cellar fleet home set cellar --authority-key authority.pem --dry-run
```

If the old home might have been tampered with, establish the last change number you trust from independent records. Preview again with `--after` and that number. **Later changes will be discarded.** Removals normally survive. The additional `--forget-removals` option can restore access for removed devices, tokens and nodes. Check [the exact rules](/docs/reference/cli/fleet/home/set/) before considering it.

Review the preview with the chosen options. Only then repeat without `--dry-run`. Verify `berth fleet status` and `berth node list`. Revoke a compromised node or remove a retired one. Check [effective permissions](/docs/access/#check-the-resulting-permissions) for affected users.
