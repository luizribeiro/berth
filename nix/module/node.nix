# The daemon, its helpers and the settings that a node needs before it has an API.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.services.berth;
  roots = cfg.node.storageRoots;
  backupPaths = map (root: root.path) (lib.attrValues cfg.node.backupRoots);

  # Without `..`, which berth refuses, and characters that mean something to systemd.
  plainPath = types.strMatching "(/[.]?[A-Za-z0-9_+@-][A-Za-z0-9._+@-]*)+";

  nodeConfig = (pkgs.formats.toml { }).generate "node.toml" (
    lib.filterAttrsRecursive (_: value: value != null) cfg.node
  );
  units = pkgs.runCommand "berth-units" { } ''
    ${lib.getExe' cfg.package "berth-vmctl"} render-units --mode system --bundle ${cfg.bundle} $out
  '';

  # A disk that is missing holds up neither berthd nor the VMs that are elsewhere.
  optional = map (root: "-${root}");
  waitFor = paths: lib.optionalAttrs (paths != [ ]) { WantsMountsFor = paths; };

  # ProtectHome also hides what ReadWritePaths names in there.
  hiddenRoots = [
    "/home/"
    "/root/"
    "/run/user/"
  ];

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

  # Accounts of VMs, from berth_hostfx::accounts.
  firstVmUid = 900000;
  lastVmUid = 965535;
in
{
  options.services.berth = {
    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = "Whether to open the UDP port of {option}`services.berth.node.listen.iroh`.";
    };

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
          The least that berthd writes to its log about itself: `info` unless set. The environment
          variable `RUST_LOG` of the service goes before it, and can name single parts.
        '';
      };
      storageRoots = mkOption {
        type = types.listOf plainPath;
        default = [ ];
        example = [ "/mnt/disks" ];
        description = ''
          Directories that may hold storage pools besides the default pool. They and all directories
          above them have to belong to root, and nobody else may write to them.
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
                  The directory. Make it once its disk is mounted, and give it to the user `berth`:
                  `install -d -o berth -g berth -m 700 /mnt/usb/berth`. berth does not make it, because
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
          them gets berth's agent, and with `on` alone, nobody may turn it off.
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
            A file with an invite, to join an existing fleet. The user `berth` must be able to read it.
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

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion =
          !lib.any (root: lib.any (home: lib.hasPrefix home "${root}/") hiddenRoots) (roots ++ backupPaths);
        message = "services.berth.node.storageRoots and backupRoots cannot be in ${lib.concatStringsSep " or " hiddenRoots}, which the units of berth do not see.";
      }
      {
        assertion = cfg.openFirewall -> cfg.node.listen.iroh != null;
        message = "services.berth.openFirewall needs services.berth.node.listen.iroh.";
      }
      {
        # NixOS lends each of them 65536 ids, one after the other from 100000 on.
        assertion =
          100000 + 65536 * lib.count (user: user.autoSubUidGidRange) (lib.attrValues config.users.users)
          <= firstVmUid;
        message = "Too many users have autoSubUidGidRange. The last ones would get ids that are for VMs of berth.";
      }
    ]
    ++ lib.mapAttrsToList (name: user: {
      assertion = lib.all (
        range: range.startUid + range.count <= firstVmUid || range.startUid > lastVmUid
      ) user.subUidRanges;
      message = "The subordinate ids of ${name} include some of ${toString firstVmUid}-${toString lastVmUid}, which are for VMs of berth.";
    }) config.users.users;

    environment = {
      systemPackages = [ cfg.clientPackage ];
      etc."berth/node.toml".source = nodeConfig;
    };

    users = {
      users = {
        berth = {
          isSystemUser = true;
          group = "berth";
          description = "berth daemon";
        };
        berth-relay = {
          isSystemUser = true;
          group = "berth-relay";
          description = "berth relay";
        };
      };
      groups = {
        berth = { };
        berth-relay = { };
      };
    };

    networking.firewall.allowedUDPPorts = lib.optional (
      cfg.openFirewall && cfg.node.listen.iroh != null
    ) (lib.toInt (lib.last (lib.splitString ":" cfg.node.listen.iroh)));

    systemd = {
      packages = [ units ];
      tmpfiles.packages = [ units ];
      # NixOS ignores the [Install] section of packaged units.
      sockets = lib.genAttrs [ "berth-privd-core" "berth-privd-storage" ] (_: {
        wantedBy = [ "sockets.target" ];
      });
      services = {
        berthd = {
          wantedBy = [ "multi-user.target" ];
          restartTriggers = [ nodeConfig ];
          unitConfig = waitFor (roots ++ backupPaths);
          serviceConfig.ReadWritePaths = optional (roots ++ backupPaths);
        };
        berth-autostart = {
          wantedBy = [ "multi-user.target" ];
          restartIfChanged = false;
        };
        berth-shutdown = {
          wantedBy = [ "multi-user.target" ];
          restartIfChanged = false;
        };
        # A switch that stops a helper closes its socket too, and berthd, which is still there for a
        # moment, starts it again before that. The new socket then cannot listen. A socket whose
        # settings change therefore keeps the old ones until the host starts again.
        berth-privd-core.stopIfChanged = false;
        berth-privd-storage = {
          stopIfChanged = false;
          restartTriggers = roots;
          unitConfig = waitFor roots;
          serviceConfig.ReadWritePaths = optional roots;
        };
      }
      // lib.optionalAttrs (roots != [ ]) (
        lib.genAttrs [ "berth-vm@" "berth-backup@" "berth-restore@" ] (_: {
          restartIfChanged = false;
          unitConfig = waitFor roots;
          serviceConfig.BindPaths = optional roots;
        })
      );
    };
  };
}
