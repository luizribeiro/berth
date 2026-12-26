# Prints the udev rules that name the partitions of the node's own disk, /dev/disk/by-berth/var and
# /dev/disk/by-berth/esp. Labels are no help, because another disk can have the same ones. The node's
# own disk is the one that the system comes from, which dm-verity has checked.
blocks=$SYS/class/block

refuse() {
  # So that the kernel shows it on every console.
  echo "<3>The node does not start: $1" >&2
  exit 1
}

# <NAME or UUID> <partition>
field() {
  # Not from /sys, where the partitions that the first start has just made have neither.
  udevadm info --query=property --property="ID_PART_ENTRY_$1" --value "$blocks/$2"
}

# <NAME or UUID> <value>: the partitions that say so about themselves
partitions() {
  local at
  for at in "$blocks"/*; do
    if [[ -e $at/partition && $(field "$1" "${at##*/}") == "$2" ]]; then
      echo "${at##*/}"
    fi
  done
}

disk_of() {
  local at
  at=$(readlink --canonicalize "$blocks/$1")
  at=${at%/*}
  echo "${at##*/}"
}

# <label>: the partition of the node's own disk
labelled() {
  local part found=''
  for part in $(partitions NAME "$1"); do
    if [[ $(disk_of "$part") == "$disk" ]]; then
      [[ ! $found ]] || refuse "its disk has two partitions with the label $1"
      found=$part
    fi
  done
  [[ $found ]] || refuse "its disk has no partition with the label $1"
  echo "$found"
}

disk=''
for at in "$blocks"/dm-*; do
  [[ -e $at/dm/name && $(< "$at/dm/name") == usr ]] || continue
  # The hashes and the data. Every image of a version has the same ids for them, so with two such
  # disks either could be the one that the machine was started from.
  for part in "$at"/slaves/*; do
    part=${part##*/}
    same=$(partitions UUID "$(field UUID "$part")")
    if [[ $same != "$part" || ${disk:=$(disk_of "$part")} != "$(disk_of "$part")" ]]; then
      refuse "another disk has the same system, so detach that one"
    fi
  done
done
[[ $disk ]] || refuse "nobody can say which disk the system is on"

var=$(labelled berth-var)
esp=$(labelled berth-esp)
printf 'SUBSYSTEM=="block", KERNEL=="%s", SYMLINK+="disk/by-berth/%s"\n' "$var" var "$esp" esp
