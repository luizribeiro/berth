{ config, lib, ... }:
{
  options.services.berth-guest.enable = lib.mkEnableOption "the berth guest agent";

  config = lib.mkIf config.services.berth-guest.enable {
    warnings = [ "services.berth-guest is not implemented yet and does nothing." ];
  };
}
