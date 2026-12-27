---
title: Users and permissions
description: Give a teammate access to a project and the images and storage it needs, then check effective privileges.
---

A role groups privileges. An access control list (ACL) entry grants a role to a user or group at a path and below it. These commands assume you're signed in as an administrator of a [fleet](/docs/fleet/).

## Give Ana a project

Create a project named `lab`, add a user called `ana`, and grant her the operator role there.

```sh
berth access project set lab
berth access user set ana
berth access acl set ana-lab --path /projects/lab --user ana --role operator
```

## Grant access to shared resources

The image catalog and storage pools live outside the project. To let Ana create VMs, give her a role for reading and using images and using the default storage pool.

```sh
berth access role set tenant --allow image.read --allow image.use --allow storage.use
berth access acl set ana-images --path /images --user ana --role tenant
berth access acl set ana-disks --path /storage/default --user ana --role tenant
```

## Check the resulting permissions

```sh
berth access effective /projects/lab --user ana
berth access effective /images --user ana
berth access effective /storage/default --user ana
```

Review the privileges before inviting Ana. In particular, `vm.exec` normally gives someone root access through the [guest agent](/docs/guest-agent/#decide-who-can-run-commands).

## Invite her device

```sh
berth fleet invite device --user ana
```

Send Ana the one-time invite privately. She runs `berth login -` on her laptop and pastes the invite. She can then list the project's VMs with `berth vm list --project lab`.

## Respond to a lost laptop

Find the lost device in `berth access device list`. If its name is `laptop`, run `berth fleet revoke laptop` from another authorized device. A device may have approved other devices. Use `--with-approved` to revoke those too. Revoking an unused invite only prevents future use of that invite.
