# What a NixOS guest needs so that its host can reach it without a network.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.berth-guest;
  toml = pkgs.formats.toml { };
in
{
  options.services.berth-guest = {
    enable = lib.mkEnableOption "the berth guest agent";
    package = lib.mkOption {
      type = lib.types.package;
      description = "The guest agent.";
    };
    clientPackage = lib.mkOption {
      type = lib.types.package;
      description = "The `berth` command, which inside a guest talks to the guest's own host.";
    };
    accept = lib.mkOption {
      inherit (toml) type;
      default = { };
      example = {
        exec.users = [ "deploy" ];
        connect.ports = [ 22 ];
        sshKeys.enable = false;
        shutdown.enable = false;
        report.enable = false;
      };
      description = "What the host may do through the agent. Whatever is absent is allowed.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment = {
      systemPackages = [ cfg.clientPackage ];
      # The agent takes an empty file for one that somebody is still writing, and allows nothing.
      etc."berth/agent.toml".source = pkgs.concatText "agent.toml" [
        (pkgs.writeText "agent-head.toml" "# Made from services.berth-guest.accept.\n")
        (toml.generate "agent-rules.toml" cfg.accept)
      ];
    };

    # Members may use the host's API with the rights of this VM.
    users.groups.berth-guest = { };

    systemd.services.berth-agent = {
      description = "berth guest agent";
      wantedBy = [ "multi-user.target" ];
      path = [ config.systemd.package ];
      # A command that the host runs through the agent may be the one that switches the system.
      restartIfChanged = false;
      startLimitIntervalSec = 0;
      serviceConfig = {
        ExecStart = lib.getExe cfg.package;
        Restart = "always";
        RestartSec = 1;
        # The host's commands run in this unit; one that eats all memory must not end the agent.
        OOMPolicy = "continue";
        TasksMax = "infinity";
      };
    };

    services.openssh = {
      enable = lib.mkDefault true;
      # The agent writes the keys that the host has for this VM.
      authorizedKeysFiles = [ "/run/berth-guest/ssh/%u" ];
      settings = {
        PasswordAuthentication = lib.mkDefault false;
        KbdInteractiveAuthentication = lib.mkDefault false;
        PermitRootLogin = lib.mkDefault "prohibit-password";
      };
    };
  };
}
