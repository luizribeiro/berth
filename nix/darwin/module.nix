{ berth-node }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.services.berth;
  absolute = types.strMatching "/[^[:cntrl:]]+";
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
  options.services.berth = {
    enable = lib.mkEnableOption "the Berth node in the primary user's login session";
    package = mkOption {
      type = types.package;
      default = berth-node;
      defaultText = lib.literalExpression "berth.packages.aarch64-darwin.berth-node";
      description = "Berth daemon, proxy, archive worker and signed VZ helper.";
    };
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
      type = absolute;
      description = "Short private XDG runtime directory for the primary user.";
    };
    backends = mkOption {
      type = types.listOf (
        types.enum [
          "vz"
          "qemu"
        ]
      );
      default = [ "vz" ];
      description = "Enabled backends in preference order.";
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
        message = "services.berth requires Apple Silicon macOS.";
      }
      {
        assertion = cfg.backends != [ ] && lib.unique cfg.backends == cfg.backends;
        message = "services.berth.backends needs one or more distinct backends.";
      }
      {
        assertion = (cfg.kernel != null) == (cfg.initrd != null);
        message = "Set services.berth.kernel and initrd together for direct Linux boot.";
      }
      {
        assertion =
          lib.all (path: path != null) qemuFiles || (!want "qemu" && lib.all (path: path == null) qemuFiles);
        message = "Set services.berth.qemu, ovmfCode and ovmfVars together for QEMU.";
      }
      {
        assertion = builtins.stringLength socket <= 103;
        message = "Shorten services.berth.runtimeDir or instance to fit Darwin socket paths.";
      }
    ];

    launchd.user.agents.berth = {
      environment = {
        BERTH_INSTANCE = cfg.instance;
        BERTH_BUNDLE = toString bundle;
        XDG_STATE_HOME = cfg.stateHome;
        XDG_RUNTIME_DIR = cfg.runtimeDir;
      };
      serviceConfig = {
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
