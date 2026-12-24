# The programs and firmware that berth runs. Read by berth_hostfx::Bundle.
{
  perSystem =
    { lib, pkgs, ... }:
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        berth-bundle = (pkgs.formats.toml { }).generate "bundle.toml" {
          qemu = lib.getExe' pkgs.qemu_kvm "qemu-system-${pkgs.stdenv.hostPlatform.qemuArch}";
          qemu-img = lib.getExe' pkgs.qemu_kvm "qemu-img";
          vhost-device-vsock = lib.getExe' pkgs.vhost-device-vsock "vhost-device-vsock";
          passt = lib.getExe' pkgs.passt "passt";
          ovmf-code = pkgs.OVMF.firmware;
          ovmf-vars = pkgs.OVMF.variables;
          systemctl = lib.getExe' pkgs.systemd "systemctl";
        };
      };
    };
}
