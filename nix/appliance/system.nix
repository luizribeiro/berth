# Updates of the system itself: into the slot that is free, on trial, and back if it does not work.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  state = config.berth.appliance.stateDirectory;
  inherit (config.berth.appliance) patience;
  request = "/var/lib/berth/daemon/system";
  # Set by systemd-boot for an entry whose attempts it counts.
  trial = "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
  system = lib.getExe (
    pkgs.writeShellApplication {
      name = "berth-system";
      runtimeInputs = [
        config.berth.appliance.package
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
        SOURCES = pkgs.writeText "berth-sources.json" (builtins.toJSON (import ./sources.nix config));
        STATE = state;
        STATUS = "/run/berth-os";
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
    device = "/dev/disk/by-berth/esp";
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

  systemd.paths.berth-system-change = {
    wantedBy = [ "multi-user.target" ];
    pathConfig.PathExists = "${request}/request";
  };
  systemd.services = {
    berth-system-change = {
      description = "Change the system of the appliance";
      unitConfig = {
        RequiresMountsFor = state;
        # It says whether the system is on trial.
        After = "berth-system-settle.service";
        # berthd shows what became of it, also if the script was killed.
        OnFailure = "berth-os-status.service";
      };
      serviceConfig = sandbox // {
        Type = "oneshot";
        ExecStart = "${system} change";
        # A request can be a pipe that nobody writes to.
        TimeoutStartSec = "30min";
        ReadWritePaths = [
          "/boot"
          "-/run/berth-os"
          state
          "-${request}"
        ];
      };
    };

    berth-system-settle = {
      description = "Find out what became of the last change of the system";
      unitConfig.RequiresMountsFor = state;
      wantedBy = [ "multi-user.target" ];
      before = [ "berth-os-status.service" ];
      serviceConfig = sandbox // {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${system} settle";
        RuntimeDirectory = "berth-os";
        RuntimeDirectoryPreserve = true;
        ReadWritePaths = [ state ];
      };
    };

    # systemd-boot stops counting only after this has succeeded.
    berth-system-well = {
      description = "Wait until a new system works";
      unitConfig = {
        ConditionPathExists = trial;
        FailureAction = "reboot";
        OnSuccess = "berth-os-status.service";
      };
      after = [
        "berthd.service"
        "berth-system-settle.service"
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
      # berth looks for contexts there.
      environment.HOME = "/var/empty";
    };

    berth-system-late = late // {
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${system} late";
      };
    };
  };
  # The limit above begins only when everything that berthd waits for has ended.
  systemd.timers.berth-system-late = late // {
    wantedBy = [ "sysinit.target" ];
    timerConfig.OnBootSec = patience;
  };
  # What the initrd starts ends with it.
  boot.initrd.systemd.timers.berth-system-late = late // {
    wantedBy = [ "initrd.target" ];
    timerConfig.OnBootSec = patience;
  };
  boot.initrd.systemd.services.berth-system-late = lib.recursiveUpdate late {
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
