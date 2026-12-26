# `berth.seed`: what a node must know before it has an API (berth_service::Seed). It comes as a
# systemd credential, or as a file in a FAT file system labelled BERTH-SEED.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  state = config.berth.appliance.stateDirectory;
  claimed = "${state}/claimed";
  berth = lib.getExe config.services.berth.clientPackage;
  systemctl = lib.getExe' config.systemd.package "systemctl";
  jq = lib.getExe pkgs.jq;

  environment = {
    SEED_CLAIMED = claimed;
    SEED_STATE = "${state}/seed";
    # Who may read an invite.
    SEED_GROUP = "berth";
  };
  seed = pkgs.callPackage ./seed-program.nix {
    berth = config.services.berth.clientPackage;
    berth-os = config.berth.appliance.package;
    systemd = config.systemd.package;
  };
in
{
  # Root's file, because it bounds what berthd can do. Until there is one, the defaults apply.
  environment.etc."berth/node.toml".source = lib.mkForce "${state}/seed/node.toml";

  systemd.services = {
    berth-seed = {
      description = "Apply berth.seed";
      unitConfig = {
        # Whoever can plug in a disk must not reconfigure a node that belongs to somebody.
        ConditionPathExists = "!${claimed}";
        RequiresMountsFor = state;
      };
      before = [ "berthd.service" ];
      requiredBy = [ "berthd.service" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${lib.getExe seed} apply";
        ImportCredential = "berth.seed";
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

    berth-claimed = {
      description = "Ignore every other berth.seed, because the node is in a fleet";
      unitConfig.ConditionPathExists = "!${claimed}";
      after = [ "berthd.service" ];
      # berth looks for contexts there.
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
        ExecCondition = pkgs.writeShellScript "berth-is-claimed" ''
          set -o pipefail
          ${berth} --output json fleet status | ${jq} --exit-status .claimed > /dev/null
        '';
        ExecStart = [
          "+${lib.getExe seed} done"
          "+${systemctl} stop --no-block berth-claimed.timer"
        ];
      };
    };
  };

  systemd.timers.berth-claimed = {
    wantedBy = [ "timers.target" ];
    unitConfig.ConditionPathExists = "!${claimed}";
    timerConfig = {
      OnActiveSec = "5s";
      OnUnitInactiveSec = "10s";
      AccuracySec = "1s";
    };
  };
}
