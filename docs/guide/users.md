---
title: Users and groups
description: Add a teammate, check group membership, link a local account and decide how to withdraw access.
---

A **fleet user** is an identity for managing machines. A guest account such as `me` logs in to one VM. Ana can manage that VM without having a guest account there.

A **device** lets Ana sign in from a computer. A **token** is a credential that lets a program act for a user. Each can have fewer permissions than its owner.

## Add Ana to a team

On your administrator laptop, use the `home` context from [Your first fleet](/docs/fleet/#choose-a-connection). Check who you are and whether the names `ana` and `researchers` are free. The `set` commands also update existing records.

```sh
berth --context home whoami
berth --context home access user list
berth --context home access group list
```

A **group** lets you give several people the same permissions. Create Ana's account and make her the first member of `researchers`.

```sh
berth --context home access user set ana --display-name Ana
berth --context home access group set researchers --add ana
berth --context home access user show ana
berth --context home access group show researchers
```

Check that Ana appears in the group. She still needs a way to log in and permission to do something. Continue with [Roles and permissions](/docs/access/) to give her both. Keep the account and group for that lesson.

## Link a Unix account

This optional step is for someone who already has access to a node's local service socket. Skip it for the laptop login. A Unix account has a numeric user ID (UID) specific to that host. Check it on the node with `id -u ana` if her local login is also `ana`.

On the administrator laptop, substitute the verified node name and UID for `attic=1002`.

```sh
berth --context home access user set ana --local-uid attic=1002
berth --context home access user show ana
```

That account can now act as Ana without a device key on this node. Local administrators retain their administrator access. Remove the mapping before anyone else gets that UID.

```sh
berth --context home access user set ana --no-local-uid attic
berth --context home access user show ana
```

## When someone leaves

Choose how much access to withdraw. These are alternatives for later.

| Goal | Action |
| --- | --- |
| End one permission assignment | [Remove its access control entry](/docs/access/#withdraw-access). A group entry affects everyone in that group. |
| Take Ana off the team | Run `berth --context home access group set researchers --remove ana`. Direct permissions and her other groups still apply. |
| Disband the team | Run `berth --context home access group delete researchers`. This removes the group's access entries and keeps the user accounts. |
| Pause all access as Ana | Run `berth --context home access user set ana --disable`. Her devices, tokens and mapped login can't act as her. Use `--enable` to restore access through credentials that are still valid. |

After changing membership, review `berth --context home access group list` and [recheck Ana's permissions](/docs/access/#check-the-resulting-permissions) while the account is active.

### Delete the account permanently

First review `berth --context home grant list` for [guest grants](/docs/grants/), which let VMs create other VMs. Deleting Ana removes the grants she authored, her direct access entries, group memberships and UID mappings. It revokes all her devices and tokens. VMs and volumes remain. A new user called `ana` would need fresh key approvals.

```sh
berth --context home access user delete ana --dry-run
```

When you're ready, repeat without `--dry-run`. Check `access user list` for the account and the `REVOKED` column of `access device list` and `access token list` for her keys. A disconnected node must learn the change before it can enforce it.
