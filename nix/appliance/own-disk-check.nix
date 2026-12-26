# Which partitions berth-own-disk takes for those of the node, on machines that are only files.
{ pkgs }:
let
  inherit (pkgs) lib;
  ownDisk = pkgs.writeShellApplication {
    name = "berth-own-disk";
    runtimeInputs = [ udevadm ];
    text = builtins.readFile ./own-disk.sh;
  };
  udevadm = pkgs.writeShellScriptBin "udevadm" ''
    [[ $* =~ --property=([A-Z_]+) ]]
    cat "''${!#}/''${BASH_REMATCH[1]}"
  '';
in
pkgs.runCommand "berth-own-disk-check" { } ''
  # <partition> <label> <id>
  part() {
    local at=$SYS/devices/''${1%%[0-9]*}/$1
    mkdir -p "$at" "$SYS/class/block"
    touch "$at/partition"
    echo "$2" > "$at/ID_PART_ENTRY_NAME"
    echo "$3" > "$at/ID_PART_ENTRY_UUID"
    ln -sfn "$at" "$SYS/class/block/$1"
  }

  # <disk> <version>: an image that was written to a disk, and started once
  appliance() {
    part "$1"1 berth-esp e
    part "$1"2 store-verity "tree-$2"
    part "$1"3 store "data-$2"
    part "$1"6 berth-var "random-$1"
  }

  # <partition with the hashes> <partition with the data>: where the running system comes from
  runs_from() {
    local at=$SYS/devices/dm-0
    mkdir -p "$at/dm" "$at/slaves"
    echo usr > "$at/dm/name"
    ln -s "$SYS/class/block/$1" "$SYS/class/block/$2" "$at/slaves"
    ln -s "$at" "$SYS/class/block/dm-0"
  }

  machine() {
    export SYS=$PWD/$1
    mkdir "$1"
  }

  # <partition for /var> <partition for /boot>
  takes() {
    ${lib.getExe ownDisk} > rules
    diff rules - <<< 'SUBSYSTEM=="block", KERNEL=="'"$1"'", SYMLINK+="disk/by-berth/var"
  SUBSYSTEM=="block", KERNEL=="'"$2"'", SYMLINK+="disk/by-berth/esp"'
  }

  refuses() {
    if ${lib.getExe ownDisk} > rules 2> said || [[ -s rules ]]; then
      echo "not refused: $1" >&2
      exit 1
    fi
    grep "$1" said
  }

  machine strangers
  appliance sda old
  part sdb1 berth-var stick
  part sdb2 berth-esp stick
  appliance vda new
  runs_from vda2 vda3
  takes vda6 vda1

  # Of another node, or a copy that somebody changed.
  appliance vdb new
  refuses "another disk has the same system"

  machine half-of-each
  appliance vda new
  part vdb2 store-verity other
  runs_from vdb2 vda3
  refuses "another disk has the same system"

  machine two-in-one
  appliance vda new
  runs_from vda2 vda3
  part vda7 berth-var more
  refuses "two partitions with the label berth-var"

  machine without-any
  part vda1 berth-esp e
  part vda2 store-verity tree
  part vda3 store data
  runs_from vda2 vda3
  refuses "no partition with the label berth-var"

  touch $out
''
