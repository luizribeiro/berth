# feature fleet.declarative: A service applies what a NixOS configuration declares for the fleet.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.roost;
  inherit (import ./render.nix { inherit lib pkgs cfg; }) manifestFile applyArgs;
  user = "roost-converge";
in
{
  config = lib.mkIf cfg.enable {
    environment.etc."roost/manifest.json".source = manifestFile;
    services.roost.node.manifest = "/etc/roost/manifest.json";

    users = {
      users.${user} = {
        isSystemUser = true;
        group = user;
        description = "Roost converger";
      };
      groups.${user} = { };
    };

    systemd.services.roost-converge = {
      description = "Apply the Roost objects that are declared in Nix";
      wantedBy = [ "multi-user.target" ];
      requires = [ "roostd.service" ];
      after = [ "roostd.service" ];
      restartTriggers = [ config.environment.etc."roost/manifest.json".source ];
      # A node that is down for a while is no reason to give up.
      startLimitIntervalSec = 0;
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = lib.escapeShellArgs ([ (lib.getExe cfg.clientPackage) ] ++ applyArgs);
        Restart = "on-failure";
        RestartSec = "2s";
        RestartSteps = 8;
        RestartMaxDelaySec = "5min";
        TimeoutStartSec = "infinity";

        User = user;
        Group = user;
        # What was declared last, and what to do with it once it is gone.
        StateDirectory = "roost-converge";
        StateDirectoryMode = "0700";

        CapabilityBoundingSet = "";
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        NoNewPrivileges = true;
        PrivateDevices = true;
        PrivateTmp = true;
        ProtectClock = true;
        ProtectControlGroups = true;
        ProtectHome = "read-only";
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectProc = "invisible";
        ProtectSystem = "strict";
        RestrictAddressFamilies = [ "AF_UNIX" ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@privileged"
        ];
        UMask = "0077";
      };
    };
  };
}
