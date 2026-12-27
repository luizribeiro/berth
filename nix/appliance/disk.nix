# The disk: a system partition that dm-verity checks against a hash in the kernel image, space for
# the next version of it, and everything else in /var.
{
  config,
  lib,
  modulesPath,
  pkgs,
  ...
}:
let
  inherit (config.image.repart.verityStore) partitionIds;
  inherit (pkgs.stdenv.hostPlatform) efiArch;

  # Both slots have the same size, so that either can hold any version.
  slot = {
    store = "2G";
    # At least 1/127 of the store partition.
    store-verity = "24M";
  };
  fixed = size: {
    SizeMinBytes = size;
    SizeMaxBytes = size;
  };
  types = lib.mapAttrs (
    name: _: config.image.repart.partitions.${partitionIds.${name}}.repartConfig.Type
  ) slot;

  state = config.berth.appliance.stateDirectory;

  ownDisk = pkgs.writeShellApplication {
    name = "berth-own-disk";
    text = builtins.readFile ./own-disk.sh;
  };
  # The rules stay for the system itself, which looks at all devices again.
  rules = "/run/udev/rules.d/90-berth-own-disk.rules";
in
{
  imports = [ "${modulesPath}/image/repart.nix" ];

  image.repart = {
    enable = true;
    verityStore.enable = true;
    mkfsOptions.erofs = [ "-zlz4hc" ];
    partitions = {
      ${partitionIds.esp} = {
        contents = {
          "/EFI/BOOT/BOOT${lib.toUpper efiArch}.EFI".source =
            "${config.systemd.package}/lib/systemd/boot/efi/systemd-boot${efiArch}.efi";
          "/loader/loader.conf".source = pkgs.writeText "loader.conf" ''
            timeout 0
            editor no
          '';
        };
        repartConfig = {
          Type = "esp";
          Format = "vfat";
          Label = "berth-esp";
        }
        // fixed "512M";
      };
      ${partitionIds.store-verity}.repartConfig = {
        Minimize = "off";
        # Otherwise repart hashes every 512 bytes, which takes eight times the space.
        VerityDataBlockSizeBytes = 4096;
        VerityHashBlockSizeBytes = 4096;
      }
      // fixed slot.store-verity;
      ${partitionIds.store}.repartConfig = {
        Minimize = "off";
      }
      // fixed slot.store;
    };
  };

  # What the first start adds. A definition takes the first partition of its type, so the slot that
  # is in use has to be here too.
  boot.initrd.systemd.repart.enable = true;
  systemd.repart.partitions = {
    "10-store-verity-a" = {
      Type = types.store-verity;
    }
    // fixed slot.store-verity;
    "20-store-a" = {
      Type = types.store;
    }
    // fixed slot.store;
    "30-store-verity-b" = {
      Type = types.store-verity;
      Label = "_empty";
    }
    // fixed slot.store-verity;
    "40-store-b" = {
      Type = types.store;
      Label = "_empty";
    }
    // fixed slot.store;
    "50-var" = {
      Type = "var";
      Label = "berth-var";
      Format = "ext4";
      SizeMinBytes = "1G";
    };
  };

  system.etc.overlay.mutable = false;
  fileSystems = {
    "/" = {
      fsType = "tmpfs";
      options = [
        "mode=0755"
        "size=64M"
      ];
    };
    "/var" = {
      device = "/dev/disk/by-berth/var";
      fsType = "ext4";
      options = [
        "nodev"
        "nosuid"
      ];
      neededForBoot = true;
    };
    # berth pins the programs of a VM with links in here.
    "/nix/var" = {
      device = "${state}/nix-var";
      fsType = "none";
      options = [ "bind" ];
      depends = [ "/var" ];
    };
  };

  # The root file system is in memory, so repart finds the disk by the system partition.
  boot.initrd.systemd.services.systemd-repart = {
    requires = [ "sysusr-usr.mount" ];
    after = [ "sysusr-usr.mount" ];
  };

  # If systemd loads its units while it mounts the image of /etc, it can take the loop device for one
  # that is not ready. It then gives up the mount, and with it the wait for /var.
  boot.initrd.systemd.services.initrd-parse-etc.before = [
    "run-nixos\\x2detc\\x2dmetadata.mount"
  ];

  # Whoever can plug in a disk must not become the owner of the node with a /var of his own.
  boot.initrd.systemd.storePaths = [ ownDisk ];
  boot.initrd.systemd.services.berth-own-disk = {
    description = "Find the disk of this node";
    unitConfig = {
      DefaultDependencies = false;
      # systemd asks for it once more when the root directory changes.
      ConditionPathExists = "!${rules}";
    };
    # Nothing here stays active, because /var is unmounted when what it requires stops.
    wants = [ "systemd-repart.service" ];
    after = [ "systemd-repart.service" ];
    requiredBy = [ "sysroot-var.mount" ];
    before = [ "sysroot-var.mount" ];
    environment.SYS = "/sys";
    serviceConfig = {
      Type = "oneshot";
      StandardError = "kmsg";
    };
    script = ''
      udevadm settle
      mkdir -p ${dirOf rules}
      ${lib.getExe ownDisk} > ${rules}.new
      mv ${rules}.new ${rules}
      udevadm control --reload
      # The /etc metadata mount creates a loop device while the disk is being found.
      udevadm trigger --subsystem-match=block --attr-match=partition
      udevadm wait --timeout=120 /dev/disk/by-berth/var /dev/disk/by-berth/esp
    '';
  };

  boot.initrd.systemd.services.berth-machine-id = {
    description = "Keep the machine id in /var";
    unitConfig = {
      DefaultDependencies = false;
      RequiresMountsFor = [
        "/sysroot/etc"
        "/sysroot/var"
      ];
    };
    requiredBy = [ "initrd-fs.target" ];
    before = [ "initrd-fs.target" ];
    serviceConfig.Type = "oneshot";
    script = ''
      id=/sysroot${state}/machine-id
      mkdir -p "''${id%/*}"
      if ! [ -s "$id" ]; then
        # Not "uninitialized", because then systemd wants to change /etc.
        tr -d - < /proc/sys/kernel/random/uuid > "$id.new"
        chmod 0444 "$id.new"
        sync "$id.new"
        mv "$id.new" "$id"
      fi
      mount --bind "$id" /sysroot/etc/machine-id
    '';
  };

  # Only the start of the system writes to the root directory, to create mount points and links.
  systemd.services.berth-root-read-only = {
    description = "Make the root directory read-only";
    unitConfig.DefaultDependencies = false;
    after = [
      "local-fs.target"
      "systemd-tmpfiles-setup.service"
      "userborn.service"
    ];
    before = [
      "sysinit.target"
      "shutdown.target"
    ];
    conflicts = [ "shutdown.target" ];
    wantedBy = [ "sysinit.target" ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      ExecStart = "${lib.getExe' pkgs.util-linux "mount"} -o remount,ro /";
    };
  };
}
