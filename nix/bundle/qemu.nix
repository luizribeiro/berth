# QEMU with nothing but what berth asks it for. Version and security fixes are those of nixpkgs.
{
  lib,
  stdenv,
  qemu,
  dtc,
  zstd,
  # For tests on machines that are too slow with KVM. berth never emulates a processor.
  tcg ? false,
}:
let
  arch = stdenv.hostPlatform.qemuArch;
in
(qemu.override {
  minimal = true;
  hostCpuTargets = [ "${arch}-softmmu" ];
  seccompSupport = true;
  uringSupport = false;
  pluginsSupport = false;
}).overrideAttrs
  (old: {
    pname = "berth-qemu" + lib.optionalString tcg "-tcg";
    # Images from elsewhere may be compressed with zstd.
    buildInputs = old.buildInputs ++ [ zstd ] ++ lib.optional stdenv.hostPlatform.isAarch64 dtc;
    separateDebugInfo = false;
    preConfigure = old.preConfigure + ''
      cp ${./. + "/${arch}.mak"} configs/devices/${arch}-softmmu/berth.mak
    '';
    # The last one of two that contradict each other counts.
    configureFlags =
      old.configureFlags
      ++ [
        "--without-default-features"
        "--without-default-devices"
        "--with-devices-${arch}=berth"
        "--disable-debug-info"
        "--disable-gnutls"
        "--disable-linux-aio"
        "--enable-kvm"
        "--enable-malloc-trim"
        "--enable-stack-protector"
        "--enable-vhost-user"
        "--enable-zstd"
        (lib.enableFeature tcg "tcg")
        # Whatever an image names as its base, QEMU opens no network connection for it.
        "--block-drv-rw-whitelist=file,qcow2,raw"
      ]
      ++ lib.optional stdenv.hostPlatform.isAarch64 "--enable-fdt=system";
    meta = old.meta // {
      mainProgram = "qemu-system-${arch}";
    };
  })
