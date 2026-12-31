# The NixOS module and `lib` work from another flake, and refuse what the API would refuse.
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  manifestSchema = ../../crates/portable/api/schema/manifest.json;
  nixosSystem = args: import (pkgs.path + "/nixos/lib/eval-config.nix") (args // { system = null; });

  consumer = (import ./consumer/flake.nix).outputs {
    inherit roost;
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
    imports = [ roost.nixosModules.roost ];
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
  works = module: (builtins.tryEval (configOf module).system.build.toplevel.drvPath).success;
  withSettings = lib.mapAttrs (_: settings: { services.roost = settings; });
  days = count: count * 24 * 60 * 60;
  withUsers = count: {
    users.users = lib.genAttrs' (lib.range 1 count) (
      number: lib.nameValuePair "user${toString number}" { isNormalUser = true; }
    );
  };
  appliance = {
    imports = [ roost.nixosModules.roost-appliance ];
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
      "a limit that limits nothing".node.limits.vm.persistent = true;
      "a limit that allows nothing".node.limits.agent.install = [ ];
      "a limit with an unknown word".node.limits.agent.install = [ "maybe" ];
      "a directory for backups that roost does not see" = {
        node.backupRoots.usb.path = "/home/ana/backups";
      };
      "no room for any backup".node.backupRoots.usb = {
        path = "/mnt/usb/roost";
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
      "a fleet limit under which there is no VM".fleetSettings.limits.vm.memoryMib = 64;
      "a project limit that allows nothing".fleetSettings.projectLimits.lab.agent.install = [ ];
      "new VMs of a node that end by themselves".nodeSettings.defaults.persistent = false;
      "new VMs of a node that stay".nodeSettings.defaults.persistent = true;
      "an idle timeout for a node".nodeSettings.defaults.idleTimeoutSeconds = 3600;
      "a time for which a node keeps stopped VMs".nodeSettings.defaults.keepStoppedSeconds = 0;
      "an idle timeout that is too short".fleetSettings.defaults.idleTimeoutSeconds = 299;
      "an idle timeout that is too long".fleetSettings.defaults.idleTimeoutSeconds = days 91;
      "a stopped VM that is kept for too long".projects.lab.spec.defaults.keepStoppedSeconds = days 91;
      "a hard end for a project".projects.lab.spec.defaults.deleteAfterSeconds = 3600;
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
      "new VMs that end by themselves, but not in one project" = {
        fleetSettings.defaults = {
          persistent = false;
          idleTimeoutSeconds = 300;
          keepStoppedSeconds = 0;
        };
        projects.lab.spec.defaults.persistent = true;
      };
      "new VMs that live as long as they can by default".projects.lab.spec.defaults = {
        idleTimeoutSeconds = days 90;
        keepStoppedSeconds = days 90;
      };
      "other defaults for a node".nodeSettings.defaults.stop.gracefulTimeoutSeconds = 60;
      "backups on another disk and somebody who can open them" = {
        node.backupRoots.usb.path = "/mnt/usb/roost";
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

  atLeast = least: {
    takes = [
      null
      least
    ];
    refuses = [ (least - 1) ];
  };
  between = least: most: {
    takes = [
      null
      least
      most
    ];
    refuses = [
      (least - 1)
      (most + 1)
    ];
  };
  # The check of a list does not look at its elements, so `refused` has the unknown word.
  edges = {
    "agent.install" = {
      takes = [
        null
        [ "off" ]
        [
          "off"
          "on"
        ]
      ];
      refuses = [ [ ] ];
    };
    "perNode.diskGib" = atLeast 1;
    "perNode.memoryMib" = atLeast 128;
    "perNode.vcpus" = between 1 4294967295;
    "perNode.vms" = between 1 4294967295;
    "vm.cpuWeight" = between 1 65535;
    "vm.deleteAfterSeconds" = atLeast 1;
    "vm.diskGib" = atLeast 1;
    "vm.idleTimeoutSeconds" = atLeast 300;
    "vm.keepStoppedSeconds" = atLeast 0;
    "vm.memoryMib" = atLeast 128;
    "vm.persistent" = {
      takes = [
        null
        false
      ];
      refuses = [ true ];
    };
    "vm.ttlSeconds" = atLeast 1;
    "vm.vcpus" = between 1 65535;
  };
  nodeLimits = (nixosSystem { modules = [ minimal ]; }).options.services.roost.node.limits;
  wrongAtEdges =
    name:
    { takes, refuses }:
    let
      inherit (lib.getAttrFromPath (lib.splitString "." name) nodeLimits) type;
      shown = value: "node.limits.${name} = ${builtins.toJSON value}";
    in
    map (value: "not refused: ${shown value}") (lib.filter type.check refuses)
    ++ map (value: "refused: ${shown value}") (lib.filter (value: !type.check value) takes);

  names = wanted: cases: lib.attrNames (lib.filterAttrs (_: module: works module != wanted) cases);
  wrong =
    map (name: "not refused: ${name}") (names false refused)
    ++ map (name: "refused: ${name}") (names true accepted)
    ++ lib.concatLists (lib.mapAttrsToList wrongAtEdges edges);
in
lib.throwIfNot (wrong == [ ]) (lib.concatStringsSep "\n" wrong) (
  pkgs.runCommand "roost-module-eval"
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
        attic.environment.etc."roost/manifest.json".source
        consumer.packages.x86_64-linux.manifest
      ];
      inherit (consumer.packages.x86_64-linux) vm;
      inherit manifestSchema;
      vmSchema = pkgs.writeText "vm-schema.json" (
        builtins.toJSON {
          inherit (lib.importJSON manifestSchema) "$schema" "$defs";
          "$ref" = "#/$defs/VmSpec";
        }
      );
      limited =
        (configOf {
          services.roost.node.limits = {
            agent.install = [ "off" ];
            vm.memoryMib = 4096;
          };
        }).environment.etc."roost/node.toml".source;
      reasons = pkgs.writeText "reasons" (
        lib.concatMapStrings (test: test.message) (
          lib.filter (test: !test.assertion)
            (configOf { services.roost.nodeSettings.defaults.keepStoppedSeconds = 0; }).assertions
        )
      );
    }
    ''
      check-jsonschema --schemafile $manifestSchema $manifests
      check-jsonschema --schemafile $vmSchema $vm
      grep --quiet "nodeSettings.defaults.keepStoppedSeconds must be a default of a project" $reasons
      grep --quiet "memoryMib = 4096" $limited
      grep --quiet 'install = \["off"\]' $limited
      echo $evaluated > $out
    ''
)
