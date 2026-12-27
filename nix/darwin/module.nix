{ roost-node-dist, roost-dist }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.services.roost;
  inherit (import ../module/render.nix { inherit lib pkgs cfg; }) manifestFile nodeConfig applyArgs;
  environment = {
    BERTH_INSTANCE = cfg.instance;
    XDG_STATE_HOME = cfg.stateHome;
  }
  // lib.optionalAttrs (cfg.runtimeDir != null) {
    XDG_RUNTIME_DIR = cfg.runtimeDir;
  };
  absolute = types.addCheck (types.strMatching "/[^[:cntrl:]]+") (
    path:
    lib.all (
      part:
      !builtins.elem part [
        ""
        "."
        ".."
      ]
    ) (lib.tail (lib.splitString "/" path))
  );
  file =
    description:
    mkOption {
      type = types.nullOr absolute;
      default = null;
      inherit description;
    };
  want = name: builtins.elem name cfg.backends;
  qemuFiles = [
    cfg.qemu
    cfg.ovmfCode
    cfg.ovmfVars
  ];
  bin = "${cfg.package}/bin";
  paths = lib.filterAttrs (_: value: value != null) {
    vz = "${bin}/berth-vz";
    vmm-proxy = "${bin}/berth-vmm-proxy";
    inherit (cfg) kernel initrd qemu;
    ovmf-code = cfg.ovmfCode;
    ovmf-vars = cfg.ovmfVars;
  };
  bundle = pkgs.writeText "berth-${cfg.instance}.toml" (
    lib.concatStrings (lib.mapAttrsToList (key: path: "${key} = ${builtins.toJSON path}\n") paths)
  );
  socket = "${cfg.runtimeDir}/berth/${cfg.instance}/vm/00000000-0000-0000-0000-000000000000/io/archive.sock";
in
{
  key = "berth#darwinModules.berth";
  imports = [ ../module/shared.nix ];
  options.services.roost = {
    instance = mkOption {
      type = types.strMatching "[a-z0-9]([a-z0-9-]{0,22}[a-z0-9])?";
      default = "default";
      description = "Instance name used by the daemon and client.";
    };
    stateHome = mkOption {
      type = absolute;
      description = "Private XDG state home for the primary user.";
    };
    runtimeDir = mkOption {
      type = types.nullOr absolute;
      default = null;
      description = "Short private XDG runtime directory. By default the client and both agents use Roost's private per-user directory.";
    };
    kernel = file "Absolute path to an uncompressed ARM64 Linux Image.";
    initrd = file "Absolute path to the matching Linux initramfs.";
    qemu = file "Absolute path to qemu-system-aarch64.";
    ovmfCode = file "Absolute path to the ARM64 UEFI firmware code.";
    ovmfVars = file "Absolute path to the ARM64 UEFI variables template.";
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = pkgs.stdenv.hostPlatform.system == "aarch64-darwin";
        message = "services.roost requires Apple Silicon macOS.";
      }
      {
        assertion =
          cfg.runtimeDir == null
          || (
            !(lib.hasPrefix "${cfg.runtimeDir}/" "${cfg.stateHome}/")
            && !(lib.hasPrefix "${cfg.stateHome}/" "${cfg.runtimeDir}/")
          );
        message = "Use separate, non-overlapping Roost state and runtime directories.";
      }
      {
        assertion = cfg.node.localAdmins == [ ];
        message = "The private launchd socket is accessible only to its owner. Leave services.roost.node.localAdmins empty.";
      }
      {
        assertion = (cfg.kernel != null) == (cfg.initrd != null);
        message = "Set services.roost.kernel and initrd together for direct Linux boot.";
      }
      {
        assertion =
          lib.all (path: path != null) qemuFiles || (!want "qemu" && lib.all (path: path == null) qemuFiles);
        message = "Set services.roost.qemu, ovmfCode and ovmfVars together for QEMU.";
      }
      {
        assertion = cfg.runtimeDir == null || builtins.stringLength socket <= 103;
        message = "Shorten services.roost.runtimeDir or instance to fit Darwin socket paths.";
      }
    ];

    services.roost = {
      package = lib.mkDefault roost-node-dist;
      clientPackage = lib.mkDefault roost-dist;
      bundle = lib.mkDefault bundle;
      node.manifest = toString manifestFile;
    };

    launchd.user.agents.berth-converge = {
      environment = environment // {
        STATE_DIRECTORY = "${cfg.stateHome}/berth/${cfg.instance}/converge";
      };
      serviceConfig = {
        Umask = 63;
        Label = "org.berth.nix.${cfg.instance}.converge";
        ProgramArguments = [
          (lib.getExe cfg.clientPackage)
          "--instance"
          cfg.instance
        ]
        ++ applyArgs
        ++ [ "--require-node-manifest" ];
        RunAtLoad = true;
        # The daemon may still be starting when launchd loads both agents.
        KeepAlive.SuccessfulExit = false;
        ThrottleInterval = 10;
      };
    };

    launchd.user.agents.berth = {
      environment = environment // {
        BERTH_BUNDLE = toString cfg.bundle;
        BERTH_MODE = "user";
        BERTH_NODE_CONFIG = toString nodeConfig;
      };
      serviceConfig = {
        Umask = 63;
        Label = "org.berth.nix.${cfg.instance}";
        ProgramArguments = [
          "${bin}/berthd"
          "--backend"
          (lib.concatStringsSep "," cfg.backends)
        ];
        KeepAlive = true;
      };
    };
  };
}
