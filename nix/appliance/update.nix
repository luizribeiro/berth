# An image of the appliance as `roost node update` takes it: roost_fleet_core::SystemBuild, and the
# parts that it describes in one file.
{ pkgs, image }:
let
  inherit (image.config.system.boot.loader) ukiFile;
in
pkgs.runCommand "roost-appliance-update-${image.config.system.image.version}"
  {
    nativeBuildInputs = [
      pkgs.cryptsetup
      pkgs.jq
      pkgs.mtools
      pkgs.python3
    ];
    env = {
      ARCH = pkgs.stdenv.hostPlatform.parsed.cpu.name;
      SOURCES = builtins.toJSON (import ./sources.nix image.config);
      VERSION = image.config.system.image.version;
    };
  }
  ''
    mkdir $out
    offset() {
      jq ".[] | select(.label == \"$1\") | .offset" ${image}/repart-output.json
    }
    mcopy -i ${image.file}@@$(offset roost-esp) ::/EFI/Linux/${ukiFile} kernel
    root_hash=$(jq --raw-output '.[] | select(.label == "store") | .roothash' \
      ${image}/repart-output.json)
    python3 ${./update.py} ${image.file} ${image}/repart-output.json kernel "$root_hash" $out

    # As the node will do it, so that a node never gets a system that cannot start.
    part() {
      dd if=$out/system.raw of=$1 bs=4M iflag=skip_bytes,count_bytes skip=$2 count=$3 status=none
      truncate --size=$4 $1
    }
    read -r kernel_size tree_size store_size < <(
      jq --raw-output '"\(.kernelSize) \(.treeSize) \(.storeSize)"' $out/system.json)
    tree_at=$(((kernel_size + 4095) / 4096 * 4096))
    size() {
      jq ".[] | select(.label == \"$1\") | .raw_size" ${image}/repart-output.json
    }
    part tree $tree_at $tree_size $(size store-verity)
    part store $((tree_at + tree_size)) $store_size $(size store)
    veritysetup verify store tree "$root_hash"
  ''
