{ config, lib, ... }:
let
  cfg = config.services.berth;
in
{
  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.clientPackage ];
    warnings = [ "services.berth does not start a daemon yet." ];
  };
}
