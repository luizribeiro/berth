---
title: Users and permissions
description: Give a teammate access to a project and the images and storage it needs, then check effective privileges.
---

Sign in as a [fleet administrator](/docs/fleet/#choose-a-connection). A fleet user is an identity for managing machines. A guest login like `me` lives inside one VM.

A **privilege** permits one action, such as `vm.power` to start and stop VMs. A **role** bundles privileges. An **access control list (ACL)** entry connects three things.

- **Who** receives access. This **subject** can be a user, a group of users or a service running on one node.
- **What** they can do, expressed as a role.
- **Where** they can do it. A path like `/projects/lab` scopes access to a project. By default it also covers objects below that path. Use `--propagate false` to limit the entry to the path itself.

## Give Ana a project

Create a project named `lab`, add a user called `ana`, and grant her the built-in `operator` role there. It lets her create, change and delete VMs in the project, including running commands inside them.

```sh
berth access project set lab
berth access user set ana
berth access acl set ana-lab --path /projects/lab --user ana --role operator
```

For a team, create a [group](/docs/reference/cli/access/group/set/) with `berth access group set researchers --add ana`. Use `--group researchers` as the subject when granting access to everyone in that group.

## Grant access to shared resources

The image catalog and storage pools live outside the project. To let Ana create VMs, give her a role for reading and using images and using the default storage pool.

```sh
berth access role set tenant --allow image.read --allow image.use --allow storage.use
berth access acl set ana-images --path /images --user ana --role tenant
berth access acl set ana-disks --path /storage/default --user ana --role tenant
```

## Check the resulting permissions

**Effective privileges** are the actions Ana can actually take after combining her roles and group memberships. Check each path.

```sh
berth access effective /projects/lab --user ana
berth access effective /images --user ana
berth access effective /storage/default --user ana
```

Review the privileges before inviting Ana. In particular, `vm.exec` normally gives someone root access through the [guest agent](/docs/guest-agent/#decide-who-can-run-commands).

## Invite her device

A device can approve keys for its own user. Inviting a different user requires an authority key. On `attic`, use the key saved during [fleet setup](/docs/fleet/#create-the-fleet-on-attic). Substitute its actual path below. To restrict a device further, `--ceiling` names a role whose privileges are the most it may use, even when its user has more.

```sh
berth --context home fleet invite device --user ana --authority-key /media/primary/authority.pem
```

Return the key to offline storage and send Ana the one-time invite privately. She runs `berth login -` on her laptop and pastes the invite. She can then list the project's VMs with `berth vm list --project lab`.

### Manage Ana's other logins

A Unix account has a numeric user ID (UID) on a particular host. If Ana uses the local service there, [`access user set`](/docs/reference/cli/access/user/set/) accepts `--local-uid NODE=UID` to identify her without a device key on that node. Verify both values first. To suspend requests from her devices and tokens, use `--disable`. Use `--enable` to restore them.

## Give a program its own identity

Back on your laptop, use your own administrator context. A **token** lets a program act for an owner with a limited set of roles. It can never do more than the owner. A signed approval binds the key to that particular user. Recreating the same username doesn't transfer the approval.

Use a fresh private key path that only the program's account can read. Keep it out of source control. The example creates a token for the current user, gives it the read-only `viewer` role in `lab` for seven days and saves a separate context.

```sh
berth access token create report --role /projects/lab=viewer \
  --expires 7d --key-file ./report.pem --save-context report
berth --context report vm list --project lab
```

If you already have a key, [register its public part](/docs/reference/cli/access/token/create/). Keep the private part on the computer that will use it. **Key assurance** describes how it's protected. A software key can be copied from disk. A hardware key stays on its device.

## Respond to a lost laptop

Find the lost device in `berth access device list`. If its name is `laptop`, run `berth fleet revoke laptop` from another authorized device. A device may have approved other devices. Use `--with-approved` to revoke those too. Revoking an unused invite only prevents future use of that invite. See [fleet recovery](/docs/recovery/) if an authority key, node or token is at risk.
