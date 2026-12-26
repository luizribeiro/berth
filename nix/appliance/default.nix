# The appliance: a node that is built as an image and managed only through its API.
{
  config,
  lib,
  modulesPath,
  options,
  ...
}:
let
  # What the image itself chooses. The node would never hear of the other options.
  chosen = [
    "enable"
    "package"
    "clientPackage"
    "bundle"
  ];
  ignored = lib.filter (option: option.highestPrio < (lib.mkOptionDefault null).priority) (
    lib.collect lib.isOption (
      lib.recursiveUpdate (removeAttrs options.services.berth chosen) {
        # The module sets this one.
        node.manifest = null;
      }
    )
  );
in
{
  imports = [
    "${modulesPath}/profiles/image-based-appliance.nix"
    "${modulesPath}/profiles/perlless.nix"
    ./disk.nix
    ./os-status.nix
    ./seed.nix
    ./status.nix
    ./system.nix
  ];

  options.berth.appliance = {
    package = lib.mkOption {
      type = lib.types.package;
      internal = true;
      description = "The package with `berth-os`, which the scripts of the system use.";
    };
    patience = lib.mkOption {
      type = lib.types.str;
      default = "10min";
      internal = true;
      description = "How long after its start a new system may still be on trial.";
    };
    sources = lib.mkOption {
      type = lib.types.attrsOf lib.types.ints.unsigned;
      example = lib.literalExpression "{ mine = self.lastModified; }";
      description = ''
        What the system is made of, and when each of that last changed, in seconds since 1970. A node
        takes no update in which one of them is older or missing, unless you ask for that. The flake
        fills in `berth` and `nixpkgs`. Add your own flake if you build the image in it.
      '';
    };
    stateDirectory = lib.mkOption {
      type = lib.types.path;
      default = "/var/lib/berth-os";
      internal = true;
      readOnly = true;
      description = "What the system itself keeps, apart from berthd's own state.";
    };
  };

  config = {
    services.berth.enable = true;
    systemd.services.berth-converge.enable = false;
    assertions = [
      {
        assertion = ignored == [ ];
        message = ''
          An appliance takes its settings from berth.seed and its objects through the API, so ${
            lib.concatMapStringsSep ", " (option: lib.showOption option.loc) ignored
          } would have no effect.
        '';
      }
    ];

    system.image.id = "berth-appliance";
    system.stateVersion = config.system.nixos.release;

    # Every way to log in. Also a check: a build of an image that has one fails.
    console.enable = false;
    services.getty.enable = false;
    security.sudo.enable = false;
    # No program in the system may do more than the one that starts it.
    security.enableWrappers = false;
    systemd.enableEmergencyMode = false;
    systemd.coredump.enable = false;
    users.allowNoPasswordLogin = true;
    system.forbiddenDependenciesRegexes = [
      "unit-[a-z-]*getty"
      "unit-backdoor"
      "unit-sshd"
      "-nix-[0-9.]+$"
    ];

    boot = {
      initrd.availableKernelModules = [
        "nvme"
        "virtio_blk"
        "virtio_pci"
        "virtio_scsi"
      ];
      kernelParams = [
        "console=tty0"
        "console=ttyS0,115200"
        # Otherwise systemd looks for a login service for every console above.
        "systemd.getty_auto=no"
      ];
      tmp.useTmpfs = true;
    };

    networking = {
      hostName = lib.mkDefault "appliance";
      useDHCP = false;
      # Only berth listens, on ports that the seed and the API choose.
      firewall.enable = false;
    };
    systemd.network = {
      networks."50-ethernet" = {
        matchConfig = {
          Type = "ether";
          # Not the virtual ones, such as those of VMs.
          Kind = "!*";
        };
        networkConfig.DHCP = "yes";
        # An address that only its own link knows is of no use to a node.
        linkConfig.RequiredForOnline = "routable";
      };
      wait-online.anyInterface = true;
    };
    services.resolved = {
      enable = true;
      # Listens nowhere: programs ask the servers from DHCP themselves.
      settings.Resolve = {
        DNSStubListener = false;
        LLMNR = false;
        MulticastDNS = false;
      };
    };
    environment.etc."resolv.conf".source = lib.mkForce "/run/systemd/resolve/resolv.conf";

    services.journald.settings.Journal = {
      Storage = "persistent";
      SystemMaxUse = "512M";
    };

    # Nobody types commands here; units name the programs that they run.
    environment.systemPackages = lib.mkForce [ ];
    # What the message bus allows is found through the list above. Without the rules of systemd the
    # power button does nothing.
    services.dbus.packages = [ config.systemd.package ];
  };
}
