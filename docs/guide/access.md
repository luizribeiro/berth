---
title: Roles and permissions
description: Give a teammate access to a project, check what her keys can do and withdraw permissions when the work ends.
---

Use Alice's administrator laptop with the [home context](/docs/fleet/#choose-a-connection). Start with [Ana and the researchers group](/docs/users/#add-ana-to-a-team). The examples use a fresh project called `lab`.

A **privilege** permits an action, such as `vm.power` to start and stop VMs. A **role** bundles privileges. An **access control list (ACL)** entry assigns a role to a **subject** (a user, group, token or service on a node) at a **path**.

## Give Ana a project

Check the available roles and existing assignments before creating the project. Use fresh names so `set` won't update another team's permissions. Built-in roles such as `viewer`, `operator` and `admin` are fixed. You can inspect their privileges, but you can't edit or delete them.

```sh
berth --context home access role list
berth --context home access acl list
berth --context home access project list
berth --context home access project set lab
berth --context home access acl set ana-lab --path /projects/lab --user ana --role viewer
berth --context home access acl show ana-lab
```

Ana can now inspect VMs in `lab`. By default, an entry also covers objects under its path. Use `--propagate false` for access to the path alone.

To let Ana create, change and delete VMs, update the same entry. **The operator role includes `vm.exec`**, which normally gives [root access inside guests](/docs/guest-agent/#decide-who-can-run-commands).

```sh
berth --context home access acl set ana-lab --role operator
```

## Grant access to shared resources

The image catalog and storage pools live outside the project. Give the researchers permission to read and use images and use storage pools called `default`. Everyone who joins the group receives these permissions.

```sh
berth --context home access role set tenant --allow image.read --allow image.use --allow storage.use
berth --context home access role show tenant
berth --context home access acl set team-images --path /images --group researchers --role tenant
berth --context home access acl set team-disks --path /storage/default --group researchers --role tenant
```

Because the role is shared, changing it with `access role set tenant --allow` or `--remove` followed by a privilege affects every assignment that uses it.

This setup allows automatic [placement](/docs/placement/). Choosing a particular host or node pool also requires `node.target` on the candidate nodes.

## Check the resulting permissions

**Effective privileges** combine Ana's direct permissions with those from her groups and inherited entries. Run all three checks before inviting her and after each change.

```sh
berth --context home access effective /projects/lab --user ana
berth --context home access effective /images --user ana
berth --context home access effective /storage/default --user ana
```

Look for `vm.create` on the project, `image.read` and `image.use` on the catalog, and `storage.use` on the pool. A privilege only helps where Roost checks it. For example, having `storage.use` solely on the project wouldn't allow using the pool.

## Invite her device

A device can approve keys for its own user. To invite a different user, Alice needs the authority key from [fleet setup](/docs/fleet/#create-the-fleet-on-attic). On **attic**, substitute its actual path.

```sh
berth --context home fleet invite device --user ana --authority-key /media/primary/authority.pem
```

Return the key to offline storage. Send the single-use invite privately to Ana. On **Ana's laptop**, she opens a [CLI shell](/docs/installation/#manage-an-existing-fleet), runs the login command and pastes the invite when prompted.

```sh
berth login - --device ana-laptop --name lab-team
berth --context lab-team whoami
berth --context lab-team vm list --project lab
```

Expect user `ana` and an empty list in a new project.

### Manage Ana's other logins

Back on **Alice's laptop**, run `berth --context home access device show ana-laptop`. A **ceiling** caps a device's privileges even if its user has more. The checks with `--user ana` show her rights before that cap. For a read-only laptop, add `--ceiling viewer` when inviting it or run `berth --context home access device set ana-laptop --ceiling viewer`. Removing the ceiling with `--no-ceiling` restores the user's full access on that device. See [Users and groups](/docs/users/) for local accounts and suspension.

## Give a program its own identity

A **token** lets a program act for its owner. Roost combines the token's roles and ACL entries, then restricts them to what the owner can do. Here Alice creates a seven-day token for a report on her laptop. Use a fresh private key path outside source control that only the account running the report can read.

```sh
berth --context home access token create report --role /projects/lab=viewer \
  --expires 7d --key-file ./report.pem --save-context report
berth --context report vm list --project lab
berth --context home access token show report
```

For an existing key, [register its public part](/docs/reference/cli/access/token/create/). Key **assurance** describes how the private key is protected. A software key can be copied from disk. A hardware key stays on its device.

### Change or retire the token

Narrow the report to VM names and details. Supplying `--role` replaces the token's entire role list. Repeat it for each assignment you want to keep. Separate ACL entries still apply.

```sh
berth --context home access role set inventory --allow vm.read
berth --context home access token set report --role /projects/lab=inventory
berth --context home access effective /projects/lab --token report
```

To shorten this fresh token's lifetime by one day, use [jq](https://jqlang.org/) to edit the complete `spec`. The `expiresAt` field counts milliseconds since the Unix epoch. Preview the change, then repeat the pipeline without `--dry-run` and check `access token show report`.

```sh
berth --context home -o json access token show report |
  jq '.spec | .expiresAt -= 86400000' |
  berth --context home access token set report --file - --dry-run
```

When the report ends, `berth --context home access token delete report` permanently revokes the key and removes its ACL entries and any [guest grants](/docs/grants/) the token created. Check `REVOKED` in `berth --context home access token list`.

## Respond to a lost laptop

From a trusted administrator device, identify the lost key with `berth --context home access device list`. For a retired device, `access device delete` permanently revokes that key. If Ana's laptop was stolen, also revoke devices and tokens it approved, including later approvals down the chain.

```sh
berth --context home fleet revoke ana-laptop --with-approved
berth --context home access device list
berth --context home access token list
```

Check the revocations. An offline node must receive the change before it can enforce it. See [fleet recovery](/docs/recovery/) if the home node is unavailable.

## Withdraw access

These are optional steps for later. When Ana leaves the project, remove her assignment. If she also leaves the team, remove her membership separately.

```sh
berth --context home access acl delete ana-lab
berth --context home access group set researchers --remove ana
berth --context home access group show researchers
```

[Recheck all three paths](#check-the-resulting-permissions). Removing only `ana-lab` leaves her shared access through the group. Other assignments, including entries on `/`, may still apply. For a temporary suspension or permanent departure, [manage her account](/docs/users/#when-someone-leaves).

Before retiring a custom role, review `access acl list`, `access token list` and `access device list`. Preview with `berth --context home access role delete tenant --dry-run`. Deletion removes **every** ACL entry and token role assignment using that role. An unrevoked device using it as a ceiling blocks deletion. Choose a suitable replacement ceiling or revoke that device first.

## Retire a shared project

Keep `lab` for [Defaults and limits](/docs/settings/). From the administrator laptop, inspect its contents and preview removal.

```sh
berth --context home access project show lab
berth --context home vm list --project lab
berth --context home volume list --project lab
berth --context home settings show --project lab --node attic
berth --context home access project delete lab --dry-run
```

The home node needs confirmation from **every current node**. A stopped VM, a retained volume or an unreachable member blocks deletion. Restore connectivity and [empty the project](/docs/projects/#retire-the-practice-project) before retrying. A successful preview reserves nothing. The actual deletion repeats the checks.

Removing `lab` also removes its defaults, ACL entries at `/projects/lab`, token role assignments at that path and guest grants for the project. If you reuse the name, the new project gets a fresh identity. It inherits neither those assignments nor old workloads left on a previously removed host. Broader permissions and [fleet limits for the name](/docs/settings/) can still apply.
