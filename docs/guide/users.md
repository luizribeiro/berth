---
title: Users and groups
description: Add a teammate, check group membership, link a local account and decide how to withdraw access.
---

Give Ana a fleet account so she can manage VMs without a login inside each guest. Add her to `researchers` to share permissions with teammates.

## Add Ana to a team

On the [administrator's laptop](/docs/fleet/#choose-a-connection), check your identity and make sure `ana` and `researchers` are free. `set` also updates existing records.

```sh
roost --context home whoami
roost --context home access user list
roost --context home access group list
```

Create Ana's account and make her the first member of `researchers`.

```sh
roost --context home access user set ana --display-name Ana
roost --context home access group set researchers --add ana
roost --context home access user show ana
roost --context home access group show researchers
```

Check that Ana appears in the group. Keep both for [Roles and permissions](/docs/access/), where you'll give Ana access to a project and invite her laptop.

## Link a Unix account

If Ana already has access to a node's service socket, you can link her local account to her fleet identity. Check her UID on that host with `id -u ana`, substituting her Unix login.

On your laptop, replace `attic=1002` with the verified node and UID.

```sh
roost --context home access user set ana --local-uid attic=1002
roost --context home access user show ana
```

That account can now act as Ana locally without a device key. Local administrators retain administrator access. Remove the mapping before reassigning the UID.

```sh
roost --context home access user set ana --no-local-uid attic
roost --context home access user show ana
```

## When someone leaves

Keep Ana's account active for the next guide. When she leaves, choose which access to withdraw.

| Goal | Action |
| --- | --- |
| End one permission assignment | [Remove its access control entry](/docs/access/#withdraw-access). A group entry affects everyone in that group. |
| Take Ana off the team | Run `roost --context home access group set researchers --remove ana`. Direct permissions and her other groups still apply. |
| Disband the team | Run `roost --context home access group delete researchers`. This removes the group's access entries and keeps the user accounts. |
| Pause all access as Ana | Run `roost --context home access user set ana --disable`. Her devices, tokens and mapped login can't act as her. Use `--enable` to restore access through credentials that are still valid. |

After changing membership, review `roost --context home access group list` and [recheck Ana's permissions](/docs/access/#check-the-resulting-permissions) while the account is active.

### Delete the account permanently

Review `roost --context home grant list` for [guest grants](/docs/grants/) Ana created. Deleting her account removes those grants, direct access entries, group memberships and UID mappings, and revokes all her devices and tokens. VMs and volumes remain. A new `ana` would need fresh key approvals.

```sh
roost --context home access user delete ana --dry-run
```

When you're ready, repeat without `--dry-run`. Check `access user list` for the account and the `REVOKED` column of `access device list` and `access token list` for her keys. A disconnected node must learn the change before it can enforce it.
