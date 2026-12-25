# The programs and firmware that berth runs. Read by berth_hostfx::Bundle.
{
  perSystem =
    {
      lib,
      pkgs,
      config,
      berthBuild,
      ...
    }:
    let
      # Before this version, a guest reaches the host's 127.0.0.1 through ::ffff:127.0.0.1.
      passt =
        if lib.versionAtLeast pkgs.passt.version "2026_12_04" then
          pkgs.passt
        else
          pkgs.passt.overrideAttrs (old: {
            patches = (old.patches or [ ]) ++ [ ./patches/passt-v4-mapped.patch ];
            # berthd looks for this, because the date alone says that the patch is missing.
            makeFlags = old.makeFlags ++ [ "VERSION=${old.version}+drops-v4-mapped" ];
          });
      only = pkgs.callPackage ./bundle/only.nix { };
      qemu = pkgs.callPackage ./bundle/qemu.nix { };
      emulator = qemu.override { tcg = true; };
    in
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        berth-qemu = only "berth-qemu" qemu [ qemu.meta.mainProgram ];
        berth-qemu-tcg = only "berth-qemu-tcg" emulator [ emulator.meta.mainProgram ];

        berth-bundle = (pkgs.formats.toml { }).generate "bundle.toml" {
          qemu = lib.getExe config.packages.berth-qemu;
          vhost-device-vsock = lib.getExe' pkgs.vhost-device-vsock "vhost-device-vsock";
          passt = lib.getExe' passt "passt";
          # A running VM keeps the proxy it was started with. Not from berth-node, whose programs
          # refer to this bundle.
          vmm-proxy = lib.getExe' (berthBuild { crates = [ "berth-vmm-proxy" ]; }) "berth-vmm-proxy";
          ovmf-code = pkgs.OVMF.firmware;
          ovmf-vars = pkgs.OVMF.variables;
          systemctl = lib.getExe' pkgs.systemd "systemctl";
        };
      };
    };
}
