{ lib, ... }:
let
  inherit (lib) mkOption types;
  # Without `..`, which Roost refuses, and characters that mean something to systemd.
  plainPath = types.strMatching "(/[.]?[A-Za-z0-9_+@-][A-Za-z0-9._+@-]*)+";

  atLeast =
    least:
    types.addCheck types.ints.positive (most: most >= least)
    // {
      description = "integer of at least ${toString least}";
    };
  limit =
    type: description:
    mkOption {
      type = types.nullOr type;
      default = null;
      inherit description;
    };

in
{
  options.services.roost = {
    # Written as they are, so their names are those of berth_service::NodeConfig.
    node = {
      name = mkOption {
        type = types.nullOr (types.strMatching "[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?");
        default = null;
        description = "The name of the node. The host's name by default. Has no effect after the first start.";
      };
      listen.iroh = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "192.0.2.10:7845";
        description = ''
          Address and port for other nodes and for clients. The fleet tells them this address, so
          with `0.0.0.0` they do not learn of any. Without it the node only dials out.
          It is then reached through a relay, and by the nodes that it is connected to.
        '';
      };
      log = mkOption {
        type = types.nullOr (
          types.enum [
            "error"
            "warn"
            "info"
            "debug"
            "trace"
          ]
        );
        default = null;
        description = ''
          The least that roostd writes to its log about itself: `info` unless set. The environment
          variable `RUST_LOG` of the service goes before it, and can name single parts.
        '';
      };
      storageRoots = mkOption {
        type = types.listOf plainPath;
        default = [ ];
        example = [ "/mnt/disks" ];
        description = ''
          Directories that may hold storage pools besides the default pool. They and all directories
          above them must meet the host ownership and permission checks.
        '';
      };
      backupRoots = mkOption {
        type = types.attrsOf (
          types.submodule {
            options = {
              path = mkOption {
                type = plainPath;
                example = "/mnt/usb/berth";
                description = ''
                  The directory. Make it once its disk is mounted, and give it to the daemon account. On NixOS use
                  `install -d -o berth -g berth -m 700 /mnt/usb/berth`. Roost does not make it, because
                  without the disk it would then be on the disk of the host.
                '';
              };
              sizeGib = mkOption {
                type = types.nullOr types.ints.positive;
                default = null;
                description = ''
                  How much all backups in it may take together, in GiB. When it is full, there are no
                  new ones, and nothing is deleted for them. No limit by default.
                '';
              };
              perVm = mkOption {
                type = types.ints.positive;
                default = 3;
                description = ''
                  How much the backups of one VM may take: this many times the size of its disks.
                '';
              };
              minAgeDays = mkOption {
                type = types.ints.unsigned;
                default = 14;
                description = ''
                  For how many days nobody can delete a backup over the API, administrators of the
                  fleet included. It counts for backups that are made from now on.
                '';
              };
            };
          }
        );
        default = { };
        example.usb.path = "/mnt/usb/berth";
        description = ''
          Directories for the backups that people make of the VMs on this node, by a name of your own.
          Choose another disk than that of the VMs. There are no automatic backups yet.
        '';
      };
      localAdmins = mkOption {
        type = types.listOf types.ints.unsigned;
        default = [ ];
        example = [ 1000 ];
        description = ''
          Ids of users of this host who may do everything on this node. Root always may. Other users
          get nothing.
        '';
      };
      manifest = mkOption {
        type = types.nullOr types.path;
        default = null;
        description = "The file with the objects that are declared in Nix.";
      };
      limits.agent.install = mkOption {
        type = types.nullOr (
          types.nonEmptyListOf (
            types.enum [
              "off"
              "on"
            ]
          )
        );
        default = null;
        example = [ "off" ];
        description = ''
          The values of `agent.install` that new VMs on this node may have. With `off` alone, none of
          them gets Roost's agent, and with `on` alone, nobody may turn it off.
        '';
      };
      limits.vm = {
        vcpus = limit (types.ints.between 1 65535) ''
          The most vCPUs that one VM on this node may have. The limits here hold for everybody, root
          and administrators of the fleet included, and only this option changes them. The fleet can
          be stricter, but not more generous. VMs that have more already keep it.
        '';
        cpuWeight = limit (types.ints.between 1 65535) ''
          The largest part of busy CPUs that one VM on this node may have beside others. Every VM
          has 100 unless somebody says otherwise.
        '';
        memoryMib = limit (atLeast 128) "The most memory that one VM on this node may have, in MiB.";
        diskGib = limit types.ints.positive "The most that all disks of one VM on this node may have together, in GiB.";
        ttlSeconds = limit types.ints.positive ''
          How long a VM may exist on this node, in seconds. A new VM without an end is refused then.
        '';
      };
      limits.perNode = {
        vms = limit types.ints.positive ''
          How many VMs one project may have on this node, those that are off included. As with every
          limit here, a project that has more already keeps them.
        '';
        vcpus = limit types.ints.positive "The most vCPUs that all VMs of one project may have together on this node.";
        memoryMib = limit (atLeast 128) "The most memory that all VMs of one project may have together on this node, in MiB.";
        diskGib = limit types.ints.positive ''
          The most that the disks of all VMs of one project may have together on this node, in GiB,
          volumes included. A volume that no VM uses does not count.
        '';
      };
      fleet = {
        admins = mkOption {
          type = types.attrsOf (
            types.submodule {
              options = {
                authority = mkOption {
                  type = types.str;
                  description = "The public key that signs changes of the roster.";
                };
                devices = mkOption {
                  type = types.attrsOf types.str;
                  default = { };
                  description = "Public keys that sign the user's requests, by device name.";
                };
              };
            }
          );
          default = { };
          description = "Users who administer the new fleet that this node starts.";
        };
        joinTokenFile = mkOption {
          type = types.nullOr types.externalPath;
          default = null;
          example = "/run/secrets/berth-invite";
          description = ''
            A file with an invite, to join an existing fleet. The account running roostd must be able to read it.
          '';
        };
        hostHints = mkOption {
          type = types.attrsOf (types.listOf types.str);
          default = { };
          description = "Addresses of relays by host name, to reach them without public DNS.";
        };
      };
    };
  };

}
