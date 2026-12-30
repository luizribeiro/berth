---
title: Fleets
description: Manage VMs across hosts, share access with a team and recover from a host failure.
---

With a fleet you can run `roost vm list` on your laptop and see VMs across all your hosts. You can also share a single host with teammates.

To join an existing fleet, [install just the CLI](/docs/connections/#install-just-the-cli) and sign in with an invite.

[Set up your first fleet](/docs/fleet/) with two fresh hosts and a laptop. The examples use `attic` and `cellar` for the hosts and `home` for the [connection saved on the laptop](/docs/connections/). You can leave your [first VM](/docs/start/) running separately.

## Share access

[Group machines into projects](/docs/projects/), [invite a teammate](/docs/users/) and [give them a role](/docs/access/). Set [defaults and limits](/docs/settings/) for new VMs or [let a build runner request its own workers](/docs/grants/).

## Choose where VMs run

[Add a storage pool](/docs/storage-pools/), [preview which host will take a VM](/docs/placement/) or [move a VM to another host](/docs/portability/).

## Operate a fleet

[Watch the fleet in Roostop](/docs/roostop/#watch-a-fleet) to compare host load and inspect busy VMs.

See [how nodes coordinate](/docs/architecture/) and [what to do if a host goes offline](/docs/recovery/). To deploy a host from configuration, use [NixOS](/docs/nixos/) or [build an appliance](/docs/appliance/).
