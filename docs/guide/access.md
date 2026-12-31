---
title: Roles and permissions
description: Give a teammate access to a project, check what her keys can do and withdraw permissions when the work ends.
---

From [Alice's laptop](/docs/fleet/#choose-a-connection), give [Ana](/docs/users/#add-ana-to-a-team) control of a new project called `lab` and let `researchers` use shared images and storage.

## Give Ana a project

Check the roles and access control list (ACL) first. Choose unused names so `set` won't change another team's access. Start with the built-in `viewer` role on `/projects/lab`.

```sh
roost --context home access role list
roost --context home access acl list
roost --context home access project list
roost --context home access project set lab
roost --context home access acl set ana-lab --path /projects/lab --user ana --role viewer
roost --context home access acl show ana-lab
```

Ana can now inspect VMs in `lab`. By default, the ACL entry covers everything under its path. Add `--propagate false` to cover only the path itself.

Switch Ana to `operator` so she can create, change and delete VMs. **This includes `vm.exec`**, which normally gives [root access inside guests](/docs/guest-agent/#decide-who-can-run-commands).

```sh
roost --context home access acl set ana-lab --role operator
```

## Grant access to shared resources

Images and pools sit outside the project. Give `researchers` access to the catalog and all pools named `default` through a custom `tenant` role.

```sh
roost --context home access role set tenant --allow image.read --allow image.use --allow storage.use
roost --context home access role show tenant
roost --context home access acl set team-images --path /images --group researchers --role tenant
roost --context home access acl set team-disks --path /storage/default --group researchers --role tenant
```

Use `access role set tenant --allow PRIVILEGE` or `--remove PRIVILEGE` to change every assignment of `tenant`. Built-in roles such as `viewer`, `operator` and `admin` can't be edited or deleted.

A custom role that creates VMs needs `vm.persist` as well as `vm.create`. With only `vm.create`, its members can create VMs that [end by themselves](/docs/lifetimes/), such as with `roost vm create --ephemeral` or `--delete-after 8h`, but none that stay until somebody deletes them. They also can't use `roost vm set --persistent` to keep one. If a project or the fleet makes [new VMs ephemeral by default](/docs/settings/#let-new-vms-end-by-themselves), `vm.create` is also enough for a request that says nothing about it.

This setup allows automatic [placement](/docs/placement/). Choosing a particular host or node pool also requires `node.target` on the candidate nodes.

## Check the resulting permissions

Check Ana's combined privileges from direct, group and inherited assignments before inviting her and after each change.

```sh
roost --context home access effective /projects/lab --user ana
roost --context home access effective /images --user ana
roost --context home access effective /storage/default --user ana
```

Look for `vm.create` on the project, `image.read` and `image.use` on the catalog, and `storage.use` on the pool. Granting `storage.use` on the project alone wouldn't cover the pool.

## Invite her device

Alice can invite her own devices directly. For Ana's device, mount the [authority key](/docs/fleet/#create-the-fleet-on-attic) on `attic`. Run this command on `attic` with the key's actual path.

```sh
roost --context home fleet invite device --user ana --authority-key /media/primary/authority.pem
```

Return the key to offline storage. Send the single-use invite privately to Ana. On her laptop, have her open a [CLI shell](/docs/connections/#install-just-the-cli) and paste the invite when prompted.

```sh
roost login - --device ana-laptop --name lab-team
roost --context lab-team whoami
roost --context lab-team vm list --project lab
```

Expect user `ana` and an empty list in a new project.

### Manage Ana's other logins

On Alice's laptop, inspect the device with `roost --context home access device show ana-laptop`. A device ceiling can limit the privileges you saw with `--user ana`. For read-only access, add `--ceiling viewer` to the invite or run `roost --context home access device set ana-laptop --ceiling viewer`. Use `--no-ceiling` to restore Ana's full privileges.

## Give a program its own identity

Create a seven-day token for a report on Alice's laptop. Roost combines the token's roles and ACL entries, then limits them to Alice's own privileges. Choose an unused key path outside source control readable only by the report's account.

```sh
roost --context home access token create report --role /projects/lab=viewer \
  --expires 7d --key-file ./report.pem --save-context report
roost --context report vm list --project lab
roost --context home access token show report
```

For an existing key, [register the public key](/docs/reference/cli/access/token/create/). The assurance field distinguishes software keys, which can be copied from disk, from hardware keys that stay on the device.

### Change or retire the token

Narrow the report to VM names and details. Supplying `--role` replaces the token's entire role list. Repeat it for each assignment you want to keep. Separate ACL entries still apply.

```sh
roost --context home access role set inventory --allow vm.read
roost --context home access token set report --role /projects/lab=inventory
roost --context home access effective /projects/lab --token report
```

To shorten this fresh token's lifetime by one day, use [jq](https://jqlang.org/) to edit the complete `spec`. The `expiresAt` field counts milliseconds since the Unix epoch. Preview the change, then repeat the pipeline without `--dry-run` and check `access token show report`.

```sh
roost --context home -o json access token show report |
  jq '.spec | .expiresAt -= 86400000' |
  roost --context home access token set report --file - --dry-run
```

When the report ends, `roost --context home access token delete report` permanently revokes the key and removes its ACL entries and any [guest grants](/docs/grants/) the token created. Check `REVOKED` in `roost --context home access token list`.

## Respond to a lost laptop

From a trusted administrator device, identify the lost key with `roost --context home access device list`. For a retired device, `access device delete` permanently revokes that key. If Ana's laptop was stolen, also revoke devices and tokens it approved, including later approvals down the chain.

```sh
roost --context home fleet revoke ana-laptop --with-approved
roost --context home access device list
roost --context home access token list
```

Check the revocations. An offline node must receive the change before it can enforce it. See [fleet recovery](/docs/recovery/) if the home node is unavailable.

## Withdraw access

When Ana leaves the project, remove her assignment. If she also leaves the team, remove her membership separately.

```sh
roost --context home access acl delete ana-lab
roost --context home access group set researchers --remove ana
roost --context home access group show researchers
```

[Recheck all three paths](#check-the-resulting-permissions). Removing only `ana-lab` leaves her shared access through the group. Other assignments, including entries on `/`, may still apply. For a temporary suspension or permanent departure, [manage her account](/docs/users/#when-someone-leaves).

Before retiring a custom role, review `access acl list`, `access token list` and `access device list`. Preview with `roost --context home access role delete tenant --dry-run`. Deletion removes **every** ACL entry and token role assignment using that role. An unrevoked device using it as a ceiling blocks deletion. Choose a suitable replacement ceiling or revoke that device first.

## Retire a shared project

Keep `lab` for [Defaults and limits](/docs/settings/). From the administrator laptop, check the VMs across the fleet, list volumes on each node and preview removal.

```sh
roost --context home access project show lab
roost --context home vm list --project lab
roost --context home --via attic volume list --project lab
roost --context home --via cellar volume list --project lab
roost --context home settings show --project lab --node attic
roost --context home access project delete lab --dry-run
```

The home node needs confirmation from every current node. A stopped VM, retained volume or unreachable node blocks deletion. Restore connectivity and [empty the project](/docs/projects/#retire-the-practice-project) before retrying. Deletion repeats the checks.

Removing `lab` also removes its defaults, ACL entries at `/projects/lab`, token role assignments at that path and guest grants for the project. If you reuse the name, the new project gets a fresh identity. It inherits neither those assignments nor old workloads left on a previously removed host. Broader permissions and [fleet limits for the name](/docs/settings/) can still apply.
