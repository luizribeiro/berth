{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.services.roost;
  inherit (import ./render.nix { inherit lib pkgs cfg; }) generated kinds;
  systems = lib.importJSON ../../crates/bin/roost/backends.json;
  # Any of them on another system, so that its assertion is read and not an error about this type.
  usable = systems.${pkgs.stdenv.hostPlatform.system} or (lib.concatLists (lib.attrValues systems));
  joined = cfg.node.fleet.joinTokenFile != null;
  isEmpty = value: value == null || value == { } || value == [ ];
  misplaced = lib.filter (name: !isEmpty cfg.${name}) generated.fleetWide;
in
{
  imports = [ ./settings.nix ];
  options.services.roost = kinds // {
    enable = lib.mkEnableOption "Roost, a virtualization platform";
    package = lib.mkOption {
      type = lib.types.package;
      description = "The daemon and its helpers.";
    };
    clientPackage = lib.mkOption {
      type = lib.types.package;
      description = "The `roost` command.";
    };
    bundle = lib.mkOption {
      type = lib.types.package;
      description = ''
        The file that lists the hypervisor tools, firmware and the other programs that VMs run with. A VM keeps
        the ones that it was last configured with until it is restarted with newer ones.
      '';
    };
    backends = mkOption {
      type = types.listOf (types.enum usable);
      # backends.json lists the default of each system first.
      default = [ (lib.head usable) ];
      description = "Enabled hypervisors in preference order.";
    };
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
    environment.systemPackages = [ cfg.clientPackage ];
    assertions = [
      {
        assertion = cfg.backends != [ ] && lib.unique cfg.backends == cfg.backends;
        message = "services.roost.backends needs one or more distinct backends.";
      }
      {
        assertion = joined -> cfg.node.fleet.admins == { };
        message = "Set either services.roost.node.fleet.admins or joinTokenFile.";
      }
      {
        assertion = joined -> misplaced == [ ];
        message = ''
          This node joins another node's fleet, so ${
            lib.concatMapStringsSep ", " (name: "services.roost.${name}") misplaced
          } must be set on the home node of that fleet.
        '';
      }
    ];

  };
}
