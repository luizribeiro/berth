# The daemon, its helpers and the settings that a node needs before it has an API.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.services.roost;
  roots = cfg.node.storageRoots;
  backupPaths = map (root: root.path) (lib.attrValues cfg.node.backupRoots);

  inherit (import ./render.nix { inherit lib pkgs cfg; }) nodeConfig;
  units = pkgs.runCommand "roost-units" { } ''
    ${lib.getExe' cfg.package "roost-vmctl"} render-units --mode system --bundle ${cfg.bundle} $out
  '';

  # A disk that is missing holds up neither roostd nor the VMs that are elsewhere.
  optional = map (root: "-${root}");
  waitFor = paths: lib.optionalAttrs (paths != [ ]) { WantsMountsFor = paths; };

  # ProtectHome also hides what ReadWritePaths names in there.
  hiddenRoots = [
    "/home/"
    "/root/"
    "/run/user/"
  ];

  # Accounts of VMs, from roost_hostfx::accounts.
  firstVmUid = 900000;
  lastVmUid = 965535;
in
{
  options.services.roost = {
    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = "Whether to open the UDP port of {option}`services.roost.node.listen.iroh`.";
    };

  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion =
          !lib.any (root: lib.any (home: lib.hasPrefix home "${root}/") hiddenRoots) (roots ++ backupPaths);
        message = "services.roost.node.storageRoots and backupRoots cannot be in ${lib.concatStringsSep " or " hiddenRoots}, which the Roost units do not see.";
      }
      {
        assertion = cfg.openFirewall -> cfg.node.listen.iroh != null;
        message = "services.roost.openFirewall needs services.roost.node.listen.iroh.";
      }
      {
        # NixOS lends each of them 65536 ids, one after the other from 100000 on.
        assertion =
          100000 + 65536 * lib.count (user: user.autoSubUidGidRange) (lib.attrValues config.users.users)
          <= firstVmUid;
        message = "Too many users have autoSubUidGidRange. The last ones would get ids that are for Roost VMs.";
      }
    ]
    ++ lib.mapAttrsToList (name: user: {
      assertion = lib.all (
        range: range.startUid + range.count <= firstVmUid || range.startUid > lastVmUid
      ) user.subUidRanges;
      message = "The subordinate ids of ${name} include some of ${toString firstVmUid}-${toString lastVmUid}, which are for Roost VMs.";
    }) config.users.users;

    environment = {
      etc."roost/node.toml".source = nodeConfig;
    };

    users = {
      users = {
        roost = {
          isSystemUser = true;
          group = "roost";
          description = "Roost daemon";
        };
        roost-relay = {
          isSystemUser = true;
          group = "roost-relay";
          description = "Roost relay";
        };
      };
      groups = {
        roost = { };
        roost-relay = { };
      };
    };

    networking.firewall.allowedUDPPorts = lib.optional (
      cfg.openFirewall && cfg.node.listen.iroh != null
    ) (lib.toInt (lib.last (lib.splitString ":" cfg.node.listen.iroh)));

    systemd = {
      packages = [ units ];
      tmpfiles.packages = [ units ];
      # NixOS ignores the [Install] section of packaged units.
      sockets = lib.genAttrs [ "roost-privd-core" "roost-privd-storage" ] (_: {
        wantedBy = [ "sockets.target" ];
      });
      services = {
        roostd = {
          wantedBy = [ "multi-user.target" ];
          restartTriggers = [ nodeConfig ];
          unitConfig = waitFor (roots ++ backupPaths);
          serviceConfig.ReadWritePaths = optional (roots ++ backupPaths);
        };
        roost-autostart = {
          wantedBy = [ "multi-user.target" ];
          restartIfChanged = false;
        };
        roost-shutdown = {
          wantedBy = [ "multi-user.target" ];
          restartIfChanged = false;
        };
        # A switch that stops a helper closes its socket too, and roostd, which is still there for a
        # moment, starts it again before that. The new socket then cannot listen. A socket whose
        # settings change therefore keeps the old ones until the host starts again.
        roost-privd-core.stopIfChanged = false;
        roost-privd-storage = {
          stopIfChanged = false;
          restartTriggers = roots;
          unitConfig = waitFor roots;
          serviceConfig.ReadWritePaths = optional roots;
        };
      }
      // lib.optionalAttrs (roots != [ ]) (
        lib.genAttrs [ "roost-vm@" "roost-backup@" "roost-restore@" ] (_: {
          restartIfChanged = false;
          unitConfig = waitFor roots;
          serviceConfig.BindPaths = optional roots;
        })
      );
    };
  };
}
