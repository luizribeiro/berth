# A guest that is up within seconds also inside another VM. It answers on ssh, shuts down when its
# power button is pressed, and then leaves a file on its disk.
{ pkgs }:
let
  inherit (pkgs) lib;
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
  inherit (pkgs.stdenv.hostPlatform) efiArch;
  kernel = pkgs.linuxPackages.kernel;
  modules = [
    "af_packet"
    "ext4"
    "button"
    "evdev"
    "virtio_blk"
    "virtio_net"
    "virtio_pci"
  ];
  tools = pkgs.buildEnv {
    name = "guest-tools";
    paths = [
      pkgs.busybox
      pkgs.dropbear
    ];
    pathsToLink = [ "/bin" ];
  };
  init = pkgs.writeScript "init" ''
    #!/bin/sh
    export PATH=/bin
    mkdir -p /proc /sys /dev /state /etc/dropbear /var/log /var/run
    mount -t proc none /proc
    mount -t sysfs none /sys
    mount -t devtmpfs none /dev
    mkdir -p /dev/pts
    mount -t devpts none /dev/pts
    for module in ${toString modules}; do modprobe $module; done
    until mount LABEL=state /state; do sleep 0.1; done
    ip link set lo up
    ip link set eth0 up
    udhcpc -b -i eth0 -s /etc/lease
    dropbear -R -E
    echo 'the guest is up'
    exec acpid -f
  '';
  lease = pkgs.writeScript "lease" ''
    #!/bin/sh
    [ "$1" = bound ] || exit 0
    ip address add "$ip/$mask" dev "$interface"
    ip route add default via "$router"
    for resolver in $dns; do echo "nameserver $resolver"; done > /etc/resolv.conf
  '';
  shutDown = pkgs.writeScript "shut-down" ''
    #!/bin/sh
    touch /state/shut-down
    umount /state
    poweroff -f
  '';
  initrd = pkgs.makeInitrdNG {
    symlinks = { };
    contents = [
      {
        source = init;
        target = "/init";
      }
      {
        source = "${tools}/bin";
        target = "/bin";
      }
      {
        source = lease;
        target = "/etc/lease";
      }
      {
        source = shutDown;
        target = "/etc/acpi/PWRF/00000080";
      }
      {
        source = "${
          pkgs.makeModulesClosure {
            kernel = kernel.modules;
            firmware = pkgs.emptyDirectory;
            rootModules = modules;
          }
        }/lib/modules";
        target = "/lib/modules";
      }
      {
        source = pkgs.writeText "passwd" "guest:x:0:0::/root:/bin/sh\n";
        target = "/etc/passwd";
      }
      {
        source = pkgs.writeText "authorized_keys" keys.snakeOilEd25519PublicKey;
        target = "/root/.ssh/authorized_keys";
      }
    ];
  };
  partitions = {
    "10-esp" = ''
      Type=esp
      Format=vfat
      SizeMinBytes=48M
      CopyFiles=/build/uki.efi:/EFI/BOOT/BOOT${lib.toUpper efiArch}.EFI
    '';
    "20-state" = ''
      Type=linux-generic
      Format=ext4
      Label=state
      SizeMinBytes=32M
    '';
  };
in
pkgs.runCommand "tiny-guest.qcow2"
  {
    nativeBuildInputs = [
      pkgs.dosfstools
      pkgs.e2fsprogs
      pkgs.fakeroot
      pkgs.mtools
      pkgs.qemu-utils
      pkgs.systemd
      pkgs.systemdUkify
    ];
  }
  ''
    ukify build --output /build/uki.efi --os-release ID=guest --cmdline 'console=ttyS0 quiet panic=1' \
      --linux ${kernel}/${kernel.target} --initrd ${initrd}/initrd \
      --stub ${pkgs.systemd}/lib/systemd/boot/efi/linux${efiArch}.efi.stub
    mkdir definitions
    ${lib.concatStrings (
      lib.mapAttrsToList (name: text: ''
        printf '[Partition]\n%s' ${lib.escapeShellArg text} > definitions/${name}.conf
      '') partitions
    )}
    fakeroot systemd-repart --offline=yes --empty=create --size=auto --definitions=definitions \
      --dry-run=no disk.raw
    qemu-img convert -O qcow2 disk.raw $out
  ''
