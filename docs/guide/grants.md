---
title: Guest grants
description: Let a build VM ask the fleet for temporary workers, limit what it can create and withdraw access.
---

A **grant** lets a guest ask the fleet to create VMs of its own. The VM making the request is the **parent**. Each new VM is a **child** with its own disk, lifetime and place on a node.

For example, a build runner can start a clean Debian worker for each job. The fleet runs the workers alongside the runner. There's no need for **nested virtualization**, which lets a guest run its own virtualization software and requires the `vm.nest` privilege.

## Prepare the runner

Use an x86_64 Linux computer with the [CLI from Nix](/docs/installation/#manage-an-existing-fleet), the `home` administrator context from [Your first fleet](/docs/fleet/) and [Debian](/docs/start/#get-a-debian-image) on `attic`.

The [guest agent](/docs/guest-agent/) lets the host run commands inside a VM. In the other direction, it provides a local connection (a socket) through which the guest can make limited requests to the host's application programming interface (API). Check that `spec.guestApi` is enabled on `attic`, as it is by default.

```sh
berth --context home -o json node settings attic
```

Create a runner and copy the Linux CLI into it. The CLI is a single executable. The second command sends just that file through the agent. Keep your device key on your own computer.

```sh
berth --context home --via attic vm create runner --on attic --image debian-13 --disk 10G
berth --context home vm exec runner -- sh -c \
  'cat > /usr/local/bin/berth && chmod 755 /usr/local/bin/berth' < "$(command -v berth)"
```

Root and members of the guest's `berth-guest` group can use the socket. Anyone with permission to [run commands as root](/docs/guest-agent/#decide-who-can-run-commands) in the runner can use its grant too.

## Allow one worker at a time

**Binding** a grant gives it to a particular VM. Bind `jobs` to `runner`, allow it to create and inspect its own workers in the default project, and limit each worker to ten minutes. The grant itself expires in an hour. Listing the two privileges with `--allow` keeps the runner from getting the full set of guest privileges.

```sh
berth --context home --via attic grant create jobs --bind runner --project default \
  --allow vm.create --allow vm.read --max-vms 1 --max-ttl 10m --expires 1h \
  --image debian-13 --network user --reach internet \
  --vm-vcpus 1 --vm-memory 1G --vm-disk 10G
```

The grant allows the named image at its current digest, the default storage pool and the parent's own node. Without `--network`, no network is allowed. Host port forwards are off unless you allow a number of loopback ports with `--host-forwards`.

## Ask for a worker from inside the runner

Open a shell in the guest. The CLI there finds `/run/berth-guest/api.sock` automatically.

```sh
berth --context home vm exec --tty runner -- sh
```

Inside **runner**, check your identity. The host identifies the calling VM and its current run through the socket. There's no need to sign in as a fleet user.

```sh
berth whoami
```

### Inspect what the guest can do

A **quota** tells you how much of each grant the VM is using and what its limits are. If `curl` is available inside the runner, you can ask for this directly. The `/v1/self` path always refers to the calling VM. The socket carries the request even with no network card.

```sh
curl --unix-socket /run/berth-guest/api.sock http://berth/v1/self
curl --unix-socket /run/berth-guest/api.sock http://berth/v1/self/quota
```

The first reply includes the VM's name, identity and expiry. The second lists grants with their limits (`ceilings`), usage and expiry. The example works on `attic`, the home node. A guest with grants on another host can't query its quota there yet. An administrator can still use `grant show`.

### Start the worker

Still inside **runner**, ask for one worker and list the VMs you can see. Use `--no-wait` to return as soon as the node accepts the request. Waiting for the operation would also require `operation.read`.

```sh
berth vm create job-1 --on attic --image debian-13 --delete-after 10m \
  --cpus 1 --memory 1G --disk 10G --no-wait
berth vm list
exit
```

The runner can see `job-1`. It can't see other people's VMs in the project or create another worker while this one exists.

## Check usage and withdraw access

Back on **your computer**, connect through the home node with `--via attic`. Only the home node reports usage. Check the grant's usage and the VM list. Unbind the runner to end its access, then remove the grant.

```sh
berth --context home --via attic grant list
berth --context home --via attic grant show jobs
berth --context home vm list --project default
berth --context home --via attic grant unbind jobs runner
berth --context home --via attic grant delete jobs
```

Unbinding, expiration and deletion end access through the grant. Existing children keep their own timers. If the runner needs a different budget, create a replacement grant with those limits. Check for other bindings before retiring a shared grant. Roost deletes `job-1` ten minutes after creation. The runner keeps running.

Keep `runner` for [the guest API exercise](/docs/api/#requests-from-inside-a-guest). It can still report readiness after you remove the grant. When you're finished, run `berth --context home vm set runner --protected off`, then `berth --context home vm delete runner` to delete the VM and its disk.

## Adjust the limits for a larger build

- `grant bind` can give more runners the same grant. They share its VM count and total budgets for vCPUs, memory and disk. The per-VM limits still apply, including a separate CPU weight limit.
- `--node` names permitted nodes. `--any-node` allows the whole fleet. The usual [placement rules](/docs/placement/) still apply.
- `--persistent` allows workers with a stop timer or no timer. Without it, use a deletion timer.
- `--max-depth` limits how many generations can follow. The default is one. A larger value allows a parent to pass on a subset of its permissions and limits when creating a child. The separate `--nested` option allows nested virtualization.
