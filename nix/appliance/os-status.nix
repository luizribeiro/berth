# What berthd shows as `NodeStatus.os`. Only root may ask the kernel about dm-verity.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  state = config.berth.appliance.stateDirectory;
in
{
  systemd.services.berth-os-status = {
    description = "Describe the running system to berthd";
    before = [ "berthd.service" ];
    unitConfig = {
      RequiresMountsFor = state;
      # Whoever asks for a change waits for what this writes, however often that happens.
      StartLimitIntervalSec = 0;
    };
    after = [ "berth-root-read-only.service" ];
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      Type = "oneshot";
      ExecStart =
        lib.getExe (
          pkgs.writeShellApplication {
            name = "berth-os-status";
            runtimeInputs = [
              pkgs.coreutils
              pkgs.gnugrep
              pkgs.jq
              pkgs.lvm2.bin
              pkgs.util-linux
            ];
            text = ''
              if grep --quiet --no-messages --line-regexp usr /sys/block/dm-*/dm/name; then
                # <start> <length> verity <V or C>. C stays until the next start.
                read -r _ _ target verdict _ < <(dmsetup status usr) || true
                case ''${target:-}/''${verdict:-} in
                  verity/V) verity=ok ;;
                  verity/C) verity=corrupt ;;
                  *) verity=unknown ;;
                esac
              else
                verity=absent
              fi
              # Of the file system, because every mount looks read-only to this sandboxed unit.
              options=$(findmnt --noheadings --output FS-OPTIONS --target /)
              case ,$options, in
                *,ro,*) read_only=true ;;
                *) read_only=false ;;
              esac
              jq --null-input \
                --arg version "$1" \
                --arg boot "$(< /proc/sys/kernel/random/boot_id)" \
                --arg verity "$verity" \
                --argjson readOnly "$read_only" \
                --argjson trial "$([[ -e $RUNTIME_DIRECTORY/trial ]] && echo true || echo false)" \
                --rawfile other <(cat "$RUNTIME_DIRECTORY/other" 2> /dev/null || true) \
                --slurpfile last <(cat ${state}/last-change 2> /dev/null || true) \
                '{
                  imageVersion: $version, bootId: $boot, verity: $verity, rootReadOnly: $readOnly,
                  trial: $trial, otherVersion: ($other | rtrimstr("\n") | if . == "" then null end),
                  lastChange: $last[0]
                }' \
                > "$RUNTIME_DIRECTORY/status.json.new"
              mv "$RUNTIME_DIRECTORY/status.json.new" "$RUNTIME_DIRECTORY/status.json"
            '';
          }
        )
        + " ${lib.escapeShellArg config.system.image.version}";
      RuntimeDirectory = "berth-os";
      RuntimeDirectoryPreserve = true;
      CapabilityBoundingSet = [ "CAP_SYS_ADMIN" ];
      NoNewPrivileges = true;
      PrivateNetwork = true;
      ProtectHome = true;
      ProtectSystem = "strict";
    };
  };
  # Corruption is found when a block is read, which can be long after the start.
  systemd.timers.berth-os-status = {
    wantedBy = [ "timers.target" ];
    timerConfig = {
      OnActiveSec = "1min";
      OnUnitInactiveSec = "1min";
    };
  };
}
