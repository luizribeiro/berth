# `roost.seed`: what a node must know before it has an API (roost_service::Seed). It comes as a
# systemd credential, or as a file in a FAT file system labelled ROOST-SEED.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  state = config.roost.appliance.stateDirectory;
  claimed = "${state}/claimed";
  roost = lib.getExe config.services.roost.clientPackage;
  systemctl = lib.getExe' config.systemd.package "systemctl";
  jq = lib.getExe pkgs.jq;

  environment = {
    SEED_CLAIMED = claimed;
    SEED_STATE = "${state}/seed";
    # Who may read an invite.
    SEED_GROUP = "roost";
  };
  seed = pkgs.callPackage ./seed-program.nix {
    roost = config.services.roost.clientPackage;
    roost-os = config.roost.appliance.package;
    systemd = config.systemd.package;
  };
in
{
  # Root's file, because it bounds what roostd can do. Until there is one, the defaults apply.
  environment.etc."roost/node.toml".source = lib.mkForce "${state}/seed/node.toml";

  systemd.services = {
    roost-seed = {
      description = "Apply roost.seed";
      unitConfig = {
        # Whoever can plug in a disk must not reconfigure a node that belongs to somebody.
        ConditionPathExists = "!${claimed}";
        RequiresMountsFor = state;
      };
      before = [ "roostd.service" ];
      requiredBy = [ "roostd.service" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${lib.getExe seed} apply";
        ImportCredential = "roost.seed";
        UMask = "0077";
        CapabilityBoundingSet = [
          "CAP_CHOWN"
          "CAP_SYS_ADMIN"
        ];
        NoNewPrivileges = true;
        PrivateNetwork = true;
        PrivateTmp = true;
        ProtectHome = true;
        ProtectSystem = "strict";
        ReadWritePaths = [ state ];
      };
      inherit environment;
    };

    roost-claimed = {
      description = "Ignore every other roost.seed, because the node is in a fleet";
      unitConfig.ConditionPathExists = "!${claimed}";
      after = [ "roostd.service" ];
      # roost looks for contexts there.
      environment = environment // {
        HOME = "/var/empty";
      };
      serviceConfig = {
        Type = "oneshot";
        CapabilityBoundingSet = "";
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        # An attempt that finds nothing to do is not news.
        LogLevelMax = "notice";
        ExecCondition = pkgs.writeShellScript "roost-is-claimed" ''
          set -o pipefail
          ${roost} --output json fleet status | ${jq} --exit-status .claimed > /dev/null
        '';
        ExecStart = [
          "+${lib.getExe seed} done"
          "+${systemctl} stop --no-block roost-claimed.timer"
        ];
      };
    };
  };

  systemd.timers.roost-claimed = {
    wantedBy = [ "timers.target" ];
    unitConfig.ConditionPathExists = "!${claimed}";
    timerConfig = {
      OnActiveSec = "5s";
      OnUnitInactiveSec = "10s";
      AccuracySec = "1s";
    };
  };
}
