# The programs and firmware that Roost runs. Read by berth_hostfx::Bundle.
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
            patches = (old.patches or [ ]) ++ [
              ./patches/passt-v4-mapped.patch
              # Nobody would reach a VM through a forwarded port if it had started before its host had
              # a network.
              ./patches/passt-fixed-address.patch
            ];
            # berthd looks for this, because the date alone says that the patch is missing.
            makeFlags = old.makeFlags ++ [ "VERSION=${old.version}+drops-v4-mapped" ];
          });
      vhost-device-vsock = pkgs.vhost-device-vsock.overrideAttrs (old: {
        patches = (old.patches or [ ]) ++ [
          # Whoever dials while the guest starts would end the helper's work for this VM.
          ./patches/vhost-device-vsock-early-dials.patch
          # The guest would not hear that a host has hung up that had more to read.
          ./patches/vhost-device-vsock-hangups.patch
        ];
        # They need the kernel module vsock_loopback, which a builder may not have.
        checkFlags = (old.checkFlags or [ ]) ++ [
          "--skip=thread_backend::tests::test_vsock_thread_backend_vsock"
          "--skip=vhu_vsock_thread::tests::test_vsock_thread_vsock_backend"
        ];
      });
      only = pkgs.callPackage ./bundle/only.nix { };
      qemu = pkgs.callPackage ./bundle/qemu.nix { };
      emulator = qemu.override { tcg = true; };
      # One copy of each flash bank suffices, with the full 64 MiB required by ARM virt.
      firmware =
        part: file:
        pkgs.runCommand "ovmf-${part}.fd" { } (
          lib.optionalString pkgs.stdenv.hostPlatform.isAarch64 ''
            test "$(stat -c %s ${file})" = 67108864
          ''
          + "cp ${file} $out"
        );
    in
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux rec {
        roost-qemu = only "roost-qemu" qemu [ qemu.meta.mainProgram ];
        berth-qemu = roost-qemu;
        roost-qemu-tcg = only "roost-qemu-tcg" emulator [ emulator.meta.mainProgram ];
        berth-qemu-tcg = roost-qemu-tcg;

        roost-vmm-proxy =
          (pkgs.callPackage ./bundle/only.nix {
            aliases.roost-vmm-proxy = "berth-vmm-proxy";
          })
            "vmm-proxy"
            (berthBuild { crates = [ "berth-vmm-proxy" ]; })
            [ "berth-vmm-proxy" ];

        roost-bundle = (pkgs.formats.toml { }).generate "bundle.toml" {
          qemu = lib.getExe roost-qemu;
          vhost-device-vsock = lib.getExe (
            only "vhost-device-vsock" vhost-device-vsock [ "vhost-device-vsock" ]
          );
          # It starts the other one, which has to be beside it, where the processor has AVX2.
          passt = lib.getExe (
            only "passt" passt ([ "passt" ] ++ lib.optional pkgs.stdenv.hostPlatform.isx86_64 "passt.avx2")
          );
          # A running VM keeps the proxy it was started with, independently of the node package.
          vmm-proxy = lib.getExe' roost-vmm-proxy "berth-vmm-proxy";
          # The unit that waits for KVM expects udevadm beside it.
          systemctl = lib.getExe (
            only "systemctl" pkgs.systemd [
              "systemctl"
              "udevadm"
            ]
          );
          ovmf-code = firmware "code" pkgs.OVMF.firmware;
          ovmf-vars = firmware "vars" pkgs.OVMF.variables;
          guest-agent = config.packages.roost-guest-agent-setup;
        };
        berth-bundle = roost-bundle;
      };
    };
}
