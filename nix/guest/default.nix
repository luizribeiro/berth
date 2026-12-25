# What a NixOS guest needs so that its host can reach it without a network.
{ config, lib, ... }:
let
  cfg = config.services.berth-guest;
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
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.clientPackage ];

    # Members may use the host's API with the rights of this VM.
    users.groups.berth = { };

    systemd = {
      # Held by systemd, so that no other process can take the ports while the agent restarts.
      sockets.berth-agent = {
        description = "Sockets of the berth guest agent";
        wantedBy = [ "sockets.target" ];
        listenStreams = [
          "vsock::1000"
          "vsock::1001"
          "/run/berth/guest-api.sock"
        ];
        socketConfig = {
          DirectoryMode = "0755";
          SocketGroup = "berth";
          SocketMode = "0660";
        };
      };

      services.berth-agent = {
        description = "berth guest agent";
        wantedBy = [ "multi-user.target" ];
        requires = [ "berth-agent.socket" ];
        after = [ "berth-agent.socket" ];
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
    };

    services.openssh = {
      enable = lib.mkDefault true;
      # The agent writes the keys that the host has for this VM.
      authorizedKeysFiles = [ "/run/berth/ssh/%u" ];
      settings = {
        PasswordAuthentication = lib.mkDefault false;
        KbdInteractiveAuthentication = lib.mkDefault false;
        PermitRootLogin = lib.mkDefault "prohibit-password";
      };
    };
  };
}
