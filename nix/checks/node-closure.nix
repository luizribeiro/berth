# A node brings along only what it runs.
{ pkgs, berth }:
let
  closure = pkgs.closureInfo { rootPaths = [ berth.packages.berth-node ]; };
  expected = [
    "berth-guest-agent-setup"
    "berth-node"
    "berth-qemu"
    "bundle.toml"
    "gcc-libgcc"
    "glibc"
    "libidn2"
    "libunistring"
    "ovmf-code.fd"
    "ovmf-vars.fd"
    "passt"
    "systemctl"
    "vhost-device-vsock"
    "vmm-proxy"
    "xgcc-libgcc"
  ];
  # NAR sizes count the zero padding on the two 64 MiB flash banks of the virt board.
  mebibytes = 170 + (if pkgs.stdenv.hostPlatform.isAarch64 then 124 else 0);
in
pkgs.runCommand "berth-node-closure" { } ''
  # Without hashes and versions.
  sed --regexp-extended 's|^${builtins.storeDir}/[^-]*-||; s/-[0-9][^-]*(-rc[.][0-9]+)?(-[0-9]+)?//' ${closure}/store-paths |
    LC_ALL=C sort > found
  if ! diff --unified ${pkgs.writeText "expected" (pkgs.lib.concatLines expected)} found; then
    echo 'a node needs other packages than expected' >&2
    exit 1
  fi
  size=$(cat ${closure}/total-nar-size)
  if ((size > ${toString mebibytes} << 20)); then
    echo "a node and what it needs have $size bytes, more than ${toString mebibytes} MiB:" >&2
    xargs du --summarize --bytes < ${closure}/store-paths >&2
    exit 1
  fi
  echo "$size" > $out
''
