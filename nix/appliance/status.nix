# What the node says about itself, on its screen and its serial console.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  program =
    name: runtimeInputs:
    lib.getExe (
      pkgs.writeShellApplication {
        inherit name runtimeInputs;
        text = builtins.readFile ./${name}.sh;
      }
    );
  sandbox = {
    CapabilityBoundingSet = "";
    NoNewPrivileges = true;
    PrivateTmp = true;
    ProtectControlGroups = true;
    ProtectHome = true;
    ProtectKernelTunables = true;
    ProtectSystem = "strict";
  };
in
{
  systemd.services = {
    # Without a key only root may ask, and whoever may ask may also change everything. So this one
    # does nothing else, and what works with the answers has no rights.
    roost-answers = {
      description = "Write down what the node says about itself";
      after = [ "roostd.service" ];
      wantedBy = [ "multi-user.target" ];
      # roost looks for contexts there, and the real home is hidden from this unit.
      environment.HOME = "/var/empty";
      serviceConfig = sandbox // {
        ExecStart = program "answers" [
          config.services.roost.clientPackage
          pkgs.coreutils
          pkgs.jq
        ];
        Restart = "always";
        RestartSec = 5;
        RuntimeDirectory = "roost-answers";
        InaccessiblePaths = [ "-/var/lib/roost" ];
        PrivateNetwork = true;
        RestrictAddressFamilies = [ "AF_UNIX" ];
      };
    };

    "roost-status@" = {
      description = "Show the state of the node on %I";
      environment.ANSWERS = "/run/roost-answers/node.json";
      unitConfig.ConditionPathExists = "/dev/%I";
      serviceConfig = sandbox // {
        ExecStart = program "status" [
          config.systemd.package
          pkgs.coreutils
          pkgs.iproute2
          pkgs.jq
        ];
        Restart = "always";
        RestartSec = 5;
        StandardOutput = "tty";
        StandardError = "journal";
        TTYPath = "/dev/%I";
        DynamicUser = true;
        # For what a unit said that failed.
        SupplementaryGroups = [ "systemd-journal" ];
        RestrictAddressFamilies = [
          "AF_UNIX"
          "AF_NETLINK"
        ];
      };
    };
  };
  systemd.targets.multi-user.wants = [
    "roost-status@tty1.service"
    "roost-status@ttyS0.service"
  ];
}
