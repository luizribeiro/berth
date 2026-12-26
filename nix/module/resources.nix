# Objects declared in Nix. The options are generated from the API's schema, and end up in a
# manifest that `berth apply` compares with the API whenever it changes.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.services.berth;

  generated = import ../generated/options.nix { inherit lib; };
  kinds = removeAttrs generated.options [
    "version"
    "signedChanges"
  ];
  manifest = lib.mapAttrs (name: _: cfg.${name}) kinds // {
    version = generated.options.version.default;
    inherit (cfg.fleet) signedChanges;
  };

  user = "berth-converge";
  # The daemon takes only the changes that this file asks for, whoever sends them.
  path = "/etc/berth/manifest.json";
  joined = cfg.node.fleet.joinTokenFile != null;
  isEmpty = value: value == null || value == { } || value == [ ];
  misplaced = lib.filter (name: !isEmpty cfg.${name}) generated.fleetWide;
in
{
  options.services.berth = kinds // {
    fleet = { inherit (generated.options) signedChanges; };
    prune = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Whether to remove what was declared once and is not any more. What was made in another way is
        never touched.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = joined -> misplaced == [ ];
        message = ''
          This node joins another node's fleet, so ${
            lib.concatMapStringsSep ", " (name: "services.berth.${name}") misplaced
          } must be set on the home node of that fleet.
        '';
      }
    ];

    environment.etc."berth/manifest.json".source =
      pkgs.writers.writeJSON "berth-manifest.json" manifest;
    services.berth.node.manifest = path;

    users = {
      users.${user} = {
        isSystemUser = true;
        group = user;
        description = "berth converger";
      };
      groups.${user} = { };
    };

    systemd.services.berth-converge = {
      description = "Apply the berth objects that are declared in Nix";
      wantedBy = [ "multi-user.target" ];
      requires = [ "berthd.service" ];
      after = [ "berthd.service" ];
      restartTriggers = [ config.environment.etc."berth/manifest.json".source ];
      # A node that is down for a while is no reason to give up.
      startLimitIntervalSec = 0;
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe cfg.clientPackage)
            "apply"
            "--file"
            path
            "--manager"
            "nix"
            # For one image or one VM.
            "--timeout"
            "15m"
          ]
          ++ lib.optional cfg.prune "--prune"
        );
        Restart = "on-failure";
        RestartSec = "2s";
        RestartSteps = 8;
        RestartMaxDelaySec = "5min";
        TimeoutStartSec = "infinity";

        User = user;
        Group = user;
        # What was declared last, and what to do with it once it is gone.
        StateDirectory = "berth-converge";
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
