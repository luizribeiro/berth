# Updates of the system itself: into the slot that is free, on trial, and back if it does not work.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  state = config.roost.appliance.stateDirectory;
  inherit (config.roost.appliance) patience;
  request = "/var/lib/roost/daemon/system";
  # Set by systemd-boot for an entry whose attempts it counts.
  trial = "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
  system = lib.getExe (
    pkgs.writeShellApplication {
      name = "roost-system";
      runtimeInputs = [
        config.roost.appliance.package
        config.services.roost.clientPackage
        config.systemd.package
        pkgs.coreutils
        pkgs.cryptsetup
        pkgs.findutils
        pkgs.gawk
        pkgs.gnugrep
        pkgs.jq
        pkgs.util-linux
      ];
      runtimeEnv = {
        KEYS = "${state}/seed/keys";
        NODE = "${state}/seed/node";
        REQUEST = request;
        RUNNING = config.system.image.version;
        SOURCES = pkgs.writeText "roost-sources.json" (builtins.toJSON (import ./sources.nix config));
        STATE = state;
        STATUS = "/run/roost-os";
        TRIAL = trial;
      };
      text = builtins.readFile ./system.sh;
    }
  );
  # Not after the basic system, which can be what a new system waits for.
  late = {
    description = "Give up a new system that is not ready in time";
    conflicts = [ "shutdown.target" ];
    before = [ "shutdown.target" ];
    unitConfig = {
      DefaultDependencies = false;
      ConditionPathExists = trial;
    };
  };
  sandbox = {
    NoNewPrivileges = true;
    PrivateNetwork = true;
    PrivateTmp = true;
    ProtectHome = true;
    ProtectSystem = "strict";
  };
in
{
  fileSystems."/boot" = {
    device = "/dev/disk/by-roost/esp";
    fsType = "vfat";
    options = [
      "nodev"
      "noexec"
      "nosuid"
      "umask=0077"
      # Mounted while something uses it, so that a crash seldom finds it half written.
      "noauto"
      "x-systemd.automount"
      "x-systemd.idle-timeout=10"
    ];
  };

  systemd.paths.roost-system-change = {
    wantedBy = [ "multi-user.target" ];
    pathConfig.PathExists = "${request}/request";
  };
  systemd.services = {
    roost-system-change = {
      description = "Change the system of the appliance";
      unitConfig = {
        RequiresMountsFor = state;
        # It says whether the system is on trial.
        After = "roost-system-settle.service";
        # roostd shows what became of it, also if the script was killed.
        OnFailure = "roost-os-status.service";
      };
      serviceConfig = sandbox // {
        Type = "oneshot";
        ExecStart = "${system} change";
        # A request can be a pipe that nobody writes to.
        TimeoutStartSec = "30min";
        ReadWritePaths = [
          "/boot"
          "-/run/roost-os"
          state
          "-${request}"
        ];
      };
    };

    roost-system-settle = {
      description = "Find out what became of the last change of the system";
      unitConfig.RequiresMountsFor = state;
      wantedBy = [ "multi-user.target" ];
      before = [ "roost-os-status.service" ];
      serviceConfig = sandbox // {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${system} settle";
        RuntimeDirectory = "roost-os";
        RuntimeDirectoryPreserve = true;
        ReadWritePaths = [ state ];
      };
    };

    # systemd-boot stops counting only after this has succeeded.
    roost-system-well = {
      description = "Wait until a new system works";
      unitConfig = {
        ConditionPathExists = trial;
        FailureAction = "reboot";
        OnSuccess = "roost-os-status.service";
      };
      after = [
        "roostd.service"
        "roost-system-settle.service"
      ];
      requiredBy = [ "boot-complete.target" ];
      before = [ "boot-complete.target" ];
      serviceConfig = sandbox // {
        Type = "oneshot";
        CapabilityBoundingSet = "";
        ExecStart = "${system} well";
        ExecStartPost = "+${system} finish";
        TimeoutStartSec = "5min";
      };
      # roost looks for contexts there.
      environment.HOME = "/var/empty";
    };

    roost-system-late = late // {
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${system} late";
      };
    };
  };
  # The limit above begins only when everything that roostd waits for has ended.
  systemd.timers.roost-system-late = late // {
    wantedBy = [ "sysinit.target" ];
    timerConfig.OnBootSec = patience;
  };
  # What the initrd starts ends with it.
  boot.initrd.systemd.timers.roost-system-late = late // {
    wantedBy = [ "initrd.target" ];
    timerConfig.OnBootSec = patience;
  };
  boot.initrd.systemd.services.roost-system-late = lib.recursiveUpdate late {
    unitConfig.SuccessAction = "reboot-force";
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "/bin/true";
    };
  };

  # Nobody could do anything in the emergency mode of the initrd. After a restart the boot loader may
  # start the other system.
  boot.initrd.systemd.services.emergency = {
    unitConfig = {
      SuccessAction = "reboot-force";
      FailureAction = "reboot-force";
    };
    serviceConfig.ExecStart = [
      ""
      "/bin/sleep 30"
    ];
  };
  boot.kernelParams = [ "panic=30" ];
  systemd.settings.Manager = {
    RuntimeWatchdogSec = "1min";
    RebootWatchdogSec = "10min";
  };
}
