---
title: Guest grants
description: Let a build VM ask the fleet for temporary workers, limit what it can create and withdraw access.
---

Give a build runner permission to start one temporary Debian worker per job. The fleet runs each worker alongside the runner, with its own disk and lifetime. This works without nested virtualization or the `vm.nest` privilege.

## Prepare the runner

Use an x86_64 Linux computer with the [CLI from Nix](/docs/connections/#install-just-the-cli) and the [`home` context and Debian image on `attic`](/docs/fleet/#choose-where-a-vm-runs).

The [guest agent](/docs/guest-agent/) gives the runner a local socket for limited requests to the host. Check that `spec.guestApi` is enabled on `attic`, as it is by default.

```sh
roost --context home -o json node settings attic
```

Create the runner and copy only the Linux CLI into it. Keep your device key on your computer.

```sh
roost --context home --via attic vm create runner --on attic --image debian-13 --disk 10G --persistent
roost --context home vm exec runner -- sh -c \
  'cat > /usr/local/bin/roost && chmod 755 /usr/local/bin/roost' < "$(command -v roost)"
```

Root and members of the guest's `roost-guest` group can use the socket. Anyone with permission to [run commands as root](/docs/guest-agent/#decide-who-can-run-commands) in the runner can use its grant too.

## Allow one worker at a time

Bind `jobs` to `runner` for one hour. The `--allow` flags limit the runner to creating and inspecting its own workers in `default`. Each worker can live for ten minutes.

```sh
roost --context home --via attic grant create jobs --bind runner --project default \
  --allow vm.create --allow vm.read --max-vms 1 --max-ttl 10m --expires 1h \
  --image debian-13 --network user --reach internet \
  --vm-vcpus 1 --vm-memory 1G --vm-disk 10G
```

The grant pins the image by digest and restricts workers to the `default` storage pool on the runner's node. Without `--network`, workers have no network access. To allow host port forwards, set the number of loopback ports with `--host-forwards`.

## Ask for a worker from inside the runner

Open a shell in the guest. The CLI there finds `/run/roost-guest/api.sock` automatically.

```sh
roost --context home vm exec --tty runner -- sh
```

Inside `runner`, check your identity. The socket identifies this VM and its current run without a fleet login.

```sh
roost whoami
```

### Inspect what the guest can do

If the runner has `curl`, check its grants and usage. `/v1/self` always refers to the calling VM. The socket works without a network card.

```sh
curl --unix-socket /run/roost-guest/api.sock http://roost/v1/self
curl --unix-socket /run/roost-guest/api.sock http://roost/v1/self/quota
```

The first reply includes the VM's name, identity and expiry. The second lists grants with their limits (`ceilings`), usage and expiry. The example works on `attic`, the home node. A guest with grants on another host can't query its quota there yet. An administrator can still use `grant show`.

### Start the worker

Inside `runner`, request a worker with `--no-wait`. Waiting for completion would require `operation.read`.

```sh
roost vm create job-1 --on attic --image debian-13 --delete-after 10m \
  --cpus 1 --memory 1G --disk 10G --no-wait
roost vm list
exit
```

The runner can see `job-1`. It can't see other people's VMs in the project or create another worker while this one exists.

## Check usage and withdraw access

Back on your computer, check usage through `attic`. Only the home node reports it. Check for other bindings before removing a shared grant.

```sh
roost --context home --via attic grant list
roost --context home --via attic grant show jobs
roost --context home vm list --project default
roost --context home --via attic grant unbind jobs runner
roost --context home --via attic grant delete jobs
```

Unbinding, expiry and deletion end access through the grant. Existing workers keep their timers, so Roost deletes `job-1` ten minutes after creation. The runner keeps running. For a different budget, create a replacement grant.

Keep `runner` for [the guest API exercise](/docs/api/#requests-from-inside-a-guest). It can still report readiness after you remove the grant. When you're finished, run `roost --context home vm set runner --protected off`, then `roost --context home vm delete runner` to delete the VM and its disk.

## Adjust the limits for a larger build

- `grant bind` can give more runners the same grant. They share its VM count and total budgets for vCPUs, memory and disk. The per-VM limits still apply, including a separate CPU weight limit.
- `--node` names permitted nodes. `--any-node` allows the whole fleet. The usual [placement rules](/docs/placement/) still apply.
- `--persistent` allows workers with a stop timer or no timer. You need `vm.persist` in the project to give that out. Without it, Roost deletes a worker that names no time after `--max-ttl`, or after 90 days if that's sooner. A worker can go earlier if the project or the fleet has [timers for new VMs or a limit for how long they live](/docs/settings/#choose-whether-new-vms-stay). With `--persistent`, a worker that says nothing about its lifetime follows the [default of the project](/docs/settings/#choose-whether-new-vms-stay).
- `--max-depth` limits how many generations can follow. The default is one. A larger value allows a parent to pass on a subset of its permissions and limits when creating a child. The separate `--nested` option allows nested virtualization.
