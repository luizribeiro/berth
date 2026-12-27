{
  pkgs,
  client,
  node,
}:
let
  names = [
    "berth"
    "berthtop"
    "berthd"
    "berth-archive"
  ]
  ++ (
    if pkgs.stdenv.hostPlatform.isDarwin then
      [
        "berth-vmm-proxy"
        "berth-vz"
      ]
    else
      [
        "berth-launch"
        "berth-privd"
        "berth-relay"
        "berth-vmctl"
      ]
  );
in
assert client.version == node.version;
pkgs.runCommand "berth-no-foreign-hosts" { inherit client node; } ''
  # The Linux wrapper hides the daemon. The Darwin helper lives in its own output.
  find -L "$client" "$node" -type f -path '*/bin/*' > files
  for name in ${pkgs.lib.escapeShellArgs names}; do
    grep -qE "/bin/$name$" files || { echo "$name is not here to be checked"; exit 1; }
  done
  "$client/bin/berthtop" --version | grep -Fx "berthtop ${client.version}"
  # The relay's own page links to https://iroh.computer/, which nothing ever opens.
  mapfile -t programs < files
  code=0
  LC_ALL=C grep --text --only-matching --with-filename --extended-regexp \
    -e '[a-z0-9.-]*(iroh\.link|iroh\.network|n0\.computer|pkarr\.org)[a-z0-9./-]*' \
    -e 'BERTH_(FAILPOINTS|CLOCK_OFFSET_MS|TEST_ARM64)' \
    "''${programs[@]}" || code=$?
  if [ "$code" -ne 1 ]; then
    echo "could not exclude public infrastructure and test-only controls from the programs" >&2
    exit 1
  fi
  # A root for the result must keep exactly the scanned binaries until the host probe finishes.
  printf '%s %s %s\n' "$client" "$node" "${node.version}" > "$out"
''
