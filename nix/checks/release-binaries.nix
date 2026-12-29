# What only tests may do is not in the programs that people run.
{ pkgs, roost }:
pkgs.runCommand "roost-release-binaries"
  {
    # It knows both words, or the search would find nothing whatever it looked at.
    forTests = roost.testPackages.roost-failpoints;
    programs = [
      roost.testPackages.roost
      roost.packages.roost-agent
      roost.testPackages.roost-node
    ];
  }
  ''
    for word in ROOST_FAILPOINTS ROOST_CLOCK_OFFSET_MS; do
      grep --recursive --quiet --binary-files=text "$word" "$forTests"
      code=0
      grep --recursive --files-with-matches --binary-files=text "$word" $programs || code=$?
      if [ "$code" -ne 1 ]; then
        echo "these programs were built for tests, or nobody can tell: they know $word" >&2
        exit 1
      fi
    done
    touch $out
  ''
