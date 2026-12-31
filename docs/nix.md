# Declaring objects in Nix

The NixOS module runs a node, and can also say which VMs, users, roles and other
objects should exist. Each of them is the same object that `roost` on the
command line or any other client of the API would make: the options are
generated from the API's schema, so names, fields and defaults are the same
everywhere.

```nix
{
  inputs.roost.url = "path:/absolute/path/to/rc2-checkout";

  outputs = { nixpkgs, roost, ... }: {
    nixosConfigurations.attic = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        roost.nixosModules.roost
        {
          # The node takes the name of the host, unless `services.roost.node.name` says otherwise.
          networking.hostName = "attic";
          services.roost = {
            enable = true;

            images.debian = {
              source.url = "https://cloud.debian.org/images/cloud/trixie/…/debian-13-genericcloud-amd64-….qcow2";
              sha256 = "…";
              format = "qcow2";
            };
            vms.web = {
              labels.team = "ops";
              spec = {
                cpu.vcpus = 2;
                memory.mib = 2048;
                disks.root = { source.image = "debian"; size = 20; };
                # Only this host reaches the port, unless `hostAddress` is one of its addresses.
                nics.lan.forwards.https = { hostPort = 8443; guestPort = 443; };
              };
            };

            users.ana.spec.localUids.attic = 1000;
            # The last one lets `roost vm start` wait until the VM runs.
            roles.starter.spec.privileges = [ "vm.read" "vm.power" "operation.read" ];
            acl.ana-starts-web.spec = {
              path = "/projects/default";
              subject.user = "ana";
              role = "starter";
            };
          };
        }
      ];
    };
  };
}
```

The module does not open the firewall for the ports of VMs. A port that others should reach needs a
`hostAddress`, such as `0.0.0.0` for all addresses of the host, and an entry in
`networking.firewall.allowedTCPPorts`.

## What can be declared

`projects`, `users`, `groups`, `roles`, `acl`, `tokens`, `devices`, `relays`,
`backupKeys`, `nodes`, `grants`, `storagePools`, `images`, `volumes` and `vms`, each by name;
`fleetSettings` with the defaults and limits for all VMs; `nodeSettings` for the
node itself; `revokedKeys`; and `fleet.signedChanges`.
All of them are options of `services.roost`. Next to `spec`, every entry can
have `labels`. `volumes` and `vms` are in the project `default` unless they have
a `project`.

Nix checks names, types and misspelled fields when you build the system. The
rest, such as whether a role exists, is checked when the configuration is
applied.

What bounds the API cannot be changed through it, so it is only in Nix and in
the node's own file: `services.roost.node`, with the address to listen on, the
directories that may hold storage or [backups](backups.md), the local administrators and the first
administrators of the fleet. The last ones count only until the node is in a
fleet, and who administers that later is up to the fleet. `roost node show`
displays all of it.

**No secret goes into Nix**, because everybody on the machine can read the Nix
store. That includes the `cloudInit` data of a VM. Tokens and devices are
declared by their public keys. Invites are not declared at all; put one into a
file and name it in `node.fleet.joinTokenFile`.

## How a change is applied

A switch writes `/etc/roost/manifest.json` and starts `roost-converge.service`,
which runs `roost apply`. It compares each object with the API and changes only
what is different. If something fails, the rest is still applied, the switch
says so, and the service tries again until it works.

```console
$ journalctl -u roost-converge     # what it did
# roost apply diff --file /etc/roost/manifest.json --manager nix --prune \
    --state-dir /var/lib/roost-converge     # what it would do now, as root
```

- **What you made in another way is left alone.** An object that Nix made says
  `managedBy: nix`. A VM, a volume, an image, a pool and the settings of a node
  also say whose configuration it was, as `nix@` and the id of that node. If an
  object of that name exists already, the service reports it. Set
  `adopt = true` on the entry to take it over. VMs cannot be adopted.
- **Changing a declared object by hand** needs `--force`, and lasts until the
  service runs again.
- **Power is not declared.** `roost vm stop web` works, and the VM stays stopped
  after a switch.
- **Some changes need a restart of the VM**, such as more memory. They are
  stored and reported. With `restart = "apply"` on the VM, the service restarts
  it if it is running.
- **A VM that failed**, although it should run, is reported at every run. Look at
  it with `roost vm show`, and start or stop it.
- **A node that is down** is reported. Its VMs are never made a second time
  elsewhere.
- **`persistent`, `idleTimeoutSeconds` and `keepStoppedSeconds`** in the
  `defaults` of a project or in `fleetSettings.defaults` say how long new VMs
  live that somebody makes in another way. `nodeSettings.defaults` refuses them,
  because how long a VM lives must not depend on where it was placed. A hard end
  has no default, only the limit `fleetSettings.limits.vm.deleteAfterSeconds`.
- **A declared VM is persistent**, whatever the default of its project is. With
  `spec.ttlSeconds` it is stopped at a time and keeps its disks. It cannot have
  `persistent = false` or one of the timers of ephemeral VMs, because the next
  run would make it again, without its data.
- **A local image** has `source.file`, such as a path in the store. The service
  uploads it when its content changes.

### Removing an entry

| Entry | What happens |
|---|---|
| `vms` | The VM is stopped and deleted, and its disks stay as volumes. `onRemove = "deleteData"` deletes them too. `onRemove = "release"` leaves the VM as it is. With `spec.protected = true` it is not deleted but reported, until its entry is there again without that. |
| `nodes`, `devices` | They stay in the fleet, and are no longer managed by Nix. Deleting the user of a device revokes it. |
| `volumes` | It stays, and the service names it at every run. `onRemove = "deleteData"` deletes it, and `onRemove = "release"` leaves it to you. |
| `images` | Deleted. While a VM uses one it is kept, and the next run tries again. |
| `tokens` | Deleted, and the key never works again. |
| `revokedKeys` | Nothing. A revoked key stays revoked. |
| `fleet.signedChanges`, `nodeSettings` | Nothing. What was applied stays. |
| `roles` | Deleted, unless one still limits a device that stays. |
| everything else | Deleted. |

Users, tokens, roles, ACL entries and grants go first, before the service waits
for any image or VM.

**An older generation removes what it does not know.** The host starts one after
`nixos-rebuild test` and a power cut, with an older entry of the boot menu, and
with `nixos-rebuild switch --rollback`. To the service that looks as if you had
removed every entry that is newer. Once you are back at the newer generation:

- Volumes are as they were.
- VMs are made anew. Their former disks are still there as volumes, unless the
  entry had `onRemove = "deleteData"`. A VM with `spec.protected = true` is the
  same as before.
- Tokens stay invalid, and so do the devices of users that were removed. Each
  needs a new key.

What an entry of a VM or a volume said last is kept in `/var/lib/roost-converge`.
If that directory is lost, volumes and VMs without an entry stay, because nobody
knows any more what the entry said. The service names them at every run.
This deletes such a VM:

```sh
roost vm set old --protected off --force
roost vm delete old --override-manager
```

`services.roost.prune = false` turns removal off.

## Fleets

Policy belongs to the whole fleet, and only its home node can change it. Declare
`projects`, `users`, `groups`, `roles`, `acl`, `tokens`, `devices`, `relays`,
`backupKeys`, `nodes`, `grants` and `revokedKeys` on the home node. Every node can declare its
own `storagePools`, `images`, `volumes` and `nodeSettings`.

Declare each VM on one node only. If a second node declares one of the same name,
its service reports that the name is taken, and neither changes the VM nor sees
its user data. The home node can put a VM on any other; a VM
that another node declares can only run on that one. `spec.placement` says where
it runs:

```nix
services.roost = {
  nodes.cellar.spec.pools = [ "quiet" ];
  vms.web.spec.placement.target.pool = "quiet";
};
```

Nodes join with an invite, so `nodes.<name>` only sets what the fleet says about
a node that has joined. Before that, the service reports the entry as failed, and
tries again until the node is there. The same goes for everything else that names
the node.

Once a fleet has an administrator, the home node alone cannot let in a new key.
A new token or device then needs a `binding`, signed with the administrator's
authority key. `roost access device create NAME --public-key KEY --print-binding`
makes one. It holds for the key as the fleet has it when you sign, so nobody can
use it again once the key was changed or revoked. To take one back that nobody has
used yet, run `roost fleet revoke ID --unused`.

To shut out a stolen device while the home node is down, sign the
removal on any device that has the authority key, and add what it prints to
`fleet.signedChanges` of any node:

```console
$ roost fleet revoke laptop --print
```

## What the service may do

`roost-converge` runs as a user of its own without any privilege. The daemon
reads the manifest too, and takes from that user only the changes that the file
asks for. The file belongs to root, so whoever takes over the service gains
nothing but the right to read. `roost audit` shows such a change as made by root,
through the manifest.

## Without the module

`roost.lib` has the same types for other uses:

```nix
{
  # The spec of a VM, for `roost vm create web --file web.json`.
  vm = pkgs.writeText "web.json" (roost.lib.mkVm {
    persistent = true;
    disks.root.source.image = "debian";
  });

  # Any objects, for `roost apply --file objects.json`.
  objects = pkgs.writeText "objects.json" (roost.lib.mkManifest {
    projects.lab.spec = { };
    vms.web = { project = "lab"; spec = { }; };
  });

  # The disk of a NixOS guest that has the guest agent, for `services.roost.images`.
  image = roost.lib.mkGuestImage {
    system = "x86_64-linux";
    modules = [ { services.nginx.enable = true; } ];
  };
}
```

`mkManifest` takes the objects that `services.roost` has. Only
`fleet.signedChanges` is called `signedChanges` there.

`roost apply` tags what it makes with the name in `--manager`, which is `cli`
unless you say something else. With `--prune` it removes everything with that
name that the file does not have, so **each file needs a name of its own**.

A VM is protected from `--prune`, unless its entry was applied with
`spec.protected = false` before. A volume stays unless its last entry had
`onRemove = "deleteData"`.
