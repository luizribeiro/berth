{ pkgs, programs }:
pkgs.runCommand "berth-no-foreign-hosts" { inherit programs; } ''
  # Wrapped programs are hidden files.
  find $programs -type f -path '*/bin/*' > files
  for name in berth berthd berth-relay; do
    grep -qE "/bin/\.?$name(-wrapped)?$" files || { echo "$name is not here to be checked"; exit 1; }
  done
  # The relay's own page links to https://iroh.computer/, which nothing ever opens.
  if xargs grep --text --only-matching --with-filename --extended-regexp \
    '[a-z0-9.-]*(iroh\.link|iroh\.network|n0\.computer|pkarr\.org)[a-z0-9./-]*' < files; then
    echo "a public relay, DNS server or pkarr server is in the programs above" >&2
    exit 1
  fi
  touch $out
''
