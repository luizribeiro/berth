# The NixOS module and `lib` work from another flake, and refuse what the API would refuse.
{ pkgs, berth }:
let
  inherit (pkgs) lib;
  nixosSystem = args: import (pkgs.path + "/nixos/lib/eval-config.nix") (args // { system = null; });

  consumer = (import ./consumer/flake.nix).outputs {
    inherit berth;
    nixpkgs = {
      lib = lib // {
        inherit nixosSystem;
      };
      legacyPackages.x86_64-linux = pkgs;
    };
  };
  # Built for the system of the check, so that nothing needs a builder of another one.
  attic =
    (consumer.nixosConfigurations.attic.extendModules {
      modules = [ { nixpkgs.hostPlatform = lib.mkForce pkgs.stdenv.hostPlatform.system; } ];
    }).config;

  minimal = {
    imports = [ berth.nixosModules.berth ];
    nixpkgs.hostPlatform = pkgs.stdenv.hostPlatform.system;
    system.stateVersion = lib.trivial.release;
    boot.isContainer = true;
    services.berth.enable = true;
  };
  system =
    module:
    (nixosSystem {
      modules = [
        minimal
        module
      ];
    }).config.system.build.toplevel;
  works = module: (builtins.tryEval (system module).drvPath).success;
  withSettings = lib.mapAttrs (_: settings: { services.berth = settings; });
  withUsers = count: {
    users.users = lib.genAttrs' (lib.range 1 count) (
      number: lib.nameValuePair "user${toString number}" { isNormalUser = true; }
    );
  };
  appliance = {
    imports = [ berth.nixosModules.berth-appliance ];
    boot.isContainer = lib.mkForce false;
    system.image.version = "1";
    system.stateVersion = lib.mkForce lib.trivial.release;
  };

  refused =
    withSettings {
      "a name with capitals".vms.Web.spec = { };
      "an unknown field".vms.web.spec.cpu.sockets = 2;
      "text for a number".vms.web.spec.cpu.vcpus = "2";
      "a number that is too large".vms.web.spec.cpu.vcpus = 65536;
      "two sources of one disk".vms.web.spec.disks.root.source = {
        image = "debian";
        volume = "data";
      };
      "an image without a format".images.debian.source.file = "/srv/debian.qcow2";
      "an unknown privilege".roles.all.spec.privileges = [ "vm.everything" ];
      "a path that is none".acl.ana.spec = {
        path = "lab";
        subject.user = "ana";
        role = "admin";
      };
      "a private key".tokens.bot.spec = {
        owner = "ana";
        publicKey = "-----BEGIN PRIVATE KEY-----";
      };
      "policy on a node that joins a fleet" = {
        node.fleet.joinTokenFile = "/run/secrets/invite";
        users.ana.spec = { };
      };
    }
    // {
      "no room for the accounts of VMs" = withUsers 13;
      "an object in an appliance, which takes none" = {
        imports = [ appliance ];
        services.berth.vms.web.spec = { };
      };
    };
  accepted =
    withSettings {
      nothing = { };
      "objects of its own on a node that joins a fleet" = {
        node.fleet.joinTokenFile = "/run/secrets/invite";
        volumes.data.spec.size = 8;
      };
    }
    // {
      "just enough room for the accounts of VMs" = withUsers 12;
      "an appliance" = appliance;
    };

  names = wanted: cases: lib.attrNames (lib.filterAttrs (_: module: works module != wanted) cases);
  wrong =
    map (name: "not refused: ${name}") (names false refused)
    ++ map (name: "refused: ${name}") (names true accepted);
in
lib.throwIfNot (wrong == [ ]) (lib.concatStringsSep "\n" wrong) (
  pkgs.runCommand "berth-module-eval"
    {
      nativeBuildInputs = [ pkgs.check-jsonschema ];
      # Evaluated only: it needs no more than what other checks and tests build.
      evaluated = map (drv: builtins.unsafeDiscardStringContext drv.drvPath) [
        attic.system.build.toplevel
        consumer.packages.x86_64-linux.image
      ];
      manifests = [
        attic.environment.etc."berth/manifest.json".source
        consumer.packages.x86_64-linux.manifest
      ];
      inherit (consumer.packages.x86_64-linux) vm;
      schemas = ../../crates/berth-api/schema;
    }
    ''
      check-jsonschema --schemafile $schemas/manifest.json $manifests
      check-jsonschema --schemafile $schemas/vm.json $vm
      echo $evaluated > $out
    ''
)
