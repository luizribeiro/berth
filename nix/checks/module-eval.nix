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
    imports = [ berth.nixosModules.roost ];
    nixpkgs.hostPlatform = pkgs.stdenv.hostPlatform.system;
    system.stateVersion = lib.trivial.release;
    boot.isContainer = true;
    services.roost.enable = true;
  };
  configOf =
    module:
    (nixosSystem {
      modules = [
        minimal
        module
      ];
    }).config;
  legacy = configOf {
    imports = [ berth.nixosModules.berth ];
    services.berth.node.name = "legacy";
  };
  works = module: (builtins.tryEval (configOf module).system.build.toplevel.drvPath).success;
  withSettings = lib.mapAttrs (_: settings: { services.roost = settings; });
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
      "no hypervisor".backends = [ ];
      "a repeated hypervisor".backends = [
        "qemu"
        "qemu"
      ];
      "an Apple hypervisor on Linux".backends = [ "vz" ];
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
      "a limit under which there is no VM".node.limits.vm.memoryMib = 64;
      "a limit that allows nothing".node.limits.agent.install = [ ];
      "a directory for backups that berth does not see" = {
        node.backupRoots.usb.path = "/home/ana/backups";
      };
      "no room for any backup".node.backupRoots.usb = {
        path = "/mnt/usb/berth";
        perVm = 0;
      };
      "a private key".tokens.bot.spec = {
        owner = "ana";
        publicKey = "-----BEGIN PRIVATE KEY-----";
      };
      "policy on a node that joins a fleet" = {
        node.fleet.joinTokenFile = "/run/secrets/invite";
        users.ana.spec = { };
      };
      "limits for a fleet on a node that joins it" = {
        node.fleet.joinTokenFile = "/run/secrets/invite";
        fleetSettings.limits.vm.vcpus = 8;
      };
      "an unknown limit for the fleet".fleetSettings.limits.vm.floppies = 1;
    }
    // {
      "no room for the accounts of VMs" = withUsers 13;
      "an object in an appliance, which takes none" = {
        imports = [ appliance ];
        services.roost.vms.web.spec = { };
      };
    };
  accepted =
    withSettings {
      nothing = { };
      "explicit QEMU".backends = [ "qemu" ];
      "limits for a fleet of one node".fleetSettings = {
        limits.vm.vcpus = 8;
        projectLimits.lab.vm.ttlSeconds = 3600;
      };
      "backups on another disk and somebody who can open them" = {
        node.backupRoots.usb.path = "/mnt/usb/berth";
        backupKeys.owner.spec.recipient = "age1pq1example";
      };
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
assert legacy.services.roost.node.name == "legacy";
assert legacy.services.berth.node.name == "legacy";
assert legacy.systemd.services.berthd.aliases == [ "roostd.service" ];
lib.throwIfNot (wrong == [ ]) (lib.concatStringsSep "\n" wrong) (
  pkgs.runCommand "berth-module-eval"
    {
      parity = import ../darwin/check.nix {
        inherit pkgs lib;
        linux = services: configOf { services.roost = services; };
      };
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
      schemas = ../../crates/portable/api/schema;
      limited =
        (configOf {
          services.roost.node.limits = {
            agent.install = [ "off" ];
            vm.memoryMib = 4096;
          };
        }).environment.etc."berth/node.toml".source;
    }
    ''
      check-jsonschema --schemafile $schemas/manifest.json $manifests
      check-jsonschema --schemafile $schemas/vm.json $vm
      grep --quiet "memoryMib = 4096" $limited
      grep --quiet 'install = \["off"\]' $limited
      echo $evaluated > $out
    ''
)
